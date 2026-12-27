//! The tuiui daemon: owns the [`SessionCore`] (windows + PTYs) and serves frames
//! to one attached client at a time over a Unix socket. Apps keep running while
//! detached, so reattaching restores the live session.
//!
//! A second `tuiui attach` would queue behind the attached client forever, so
//! the CLI first asks the control socket (`ClientMsg::AttachStatus`) whether a
//! client is attached: plain `attach` then refuses with a hint, and
//! `attach --takeover` sends `ClientMsg::DetachClient` (the attached client
//! gets a normal detach) and connects once the daemon is free.

use crate::apphost::wake::{Waiter, Wakers};
use crate::apphost::AppHost;
use crate::compositor::Compositor;
use crate::config::Config;
use crate::protocol::{daemon_ctl_path, server_argv, socket_dir, socket_path, FrameMsg};
use crate::rebind::RebindListener;
use crate::session::{ClientMsg, NextServer, Replaced, SessionCore};
use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Out-of-band control messages (`tuiui launch/tile/theme/msg`) queued by the
/// control-socket thread and drained into the session by the render loop.
type CtlQueue = Arc<Mutex<Vec<ClientMsg>>>;

/// Shared out-of-band control state, set by the control-socket thread and polled
/// by the render loop: 0 = none, 1 = shutdown, 2 = reload.
const CTL_NONE: u8 = 0;
const CTL_SHUTDOWN: u8 = 1;
const CTL_RELOAD: u8 = 2;

/// Run the daemon event loop until `tuiui kill` (or a fatal socket error).
pub fn run() -> std::io::Result<()> {
    crate::dbg_init();
    // Confine the socket to a per-user 0700 directory so other local users
    // cannot connect to (and thus drive/observe) the session. Creating the
    // restrictive directory first avoids any window where the socket is exposed.
    let dir = socket_dir();
    if let Err(e) = crate::protocol::ensure_private_dir(&dir) {
        crate::dbg_log(&format!("daemon: refusing socket dir: {e}"));
        return Err(e);
    }

    let path = socket_path();
    let listener = RebindListener::bind(&path, "daemon")?;
    listener.watch();

    // Out-of-band control socket so `tuiui kill` / `tuiui reload` are honored even
    // while a client is attached (the client socket is served serially, so a
    // control message there would queue behind the attached client forever). A
    // listener thread reads Shutdown/Reload and flips this shared flag, which the
    // render loop polls each tick.
    let ctl_path = daemon_ctl_path();
    let ctl = Arc::new(AtomicU8::new(CTL_NONE));
    let ctl_queue: CtlQueue = Arc::new(Mutex::new(Vec::new()));
    // Whether a desktop client is attached right now (answered on the control
    // socket so a second `tuiui attach` can refuse / take over instead of hanging).
    let attached = Arc::new(AtomicBool::new(false));
    // Wakes the loop of an attached desktop when something happens.
    let wakers = Wakers::default();
    // The launch-result records the session writes and the control thread
    // answers `LaunchResult` from. One shared, locked list of the last 64.
    let launch_records = Arc::new(crate::session::LaunchRecords::new());
    let ctl_listener = RebindListener::bind(&ctl_path, "daemon control").ok();
    if let Some(ctl_listener) = ctl_listener.clone() {
        ctl_listener.watch();
        let ctl_flag = Arc::clone(&ctl);
        let queue = Arc::clone(&ctl_queue);
        let attached = Arc::clone(&attached);
        let wakers = wakers.clone();
        let ctl_records = Arc::clone(&launch_records);
        std::thread::spawn(move || serve_control(&ctl_listener, ctl_flag, queue, attached, wakers, ctl_records));
    }

    // An update may have changed what `service install` writes. The service only
    // serves the default instance; `systemctl` must not hold up the desktop.
    if crate::protocol::is_default_instance() {
        std::thread::spawn(crate::service::refresh_installed);
    }

    let cfg = Config::load();
    crate::theme::set(&cfg.theme);
    // Provisional until the first client reports its size. `tuiui start --size`
    // hands its override down in TUIUI_HEADLESS_SIZE; otherwise the config key.
    let (w, h) = match std::env::var("TUIUI_HEADLESS_SIZE") {
        Ok(v) => match crate::config::parse_size(&v) {
            Some(s) => s,
            None => {
                let fallback = cfg.headless_size();
                crate::dbg_log(&format!(
                    "daemon: TUIUI_HEADLESS_SIZE={v:?} is not COLSxROWS; using {fallback:?} instead"
                ));
                fallback
            }
        },
        Err(_) => cfg.headless_size(),
    };
    crate::dbg_log(&format!("daemon: provisional desktop {w}x{h}"));
    let started = start_apphost(&ctl);
    if !matches!(started, Ok(Some(_))) {
        listener.close();
        if let Some(ctl_listener) = &ctl_listener {
            ctl_listener.close();
        }
    }
    let Some((apphost, replaced_at_startup)) = started? else { return Ok(()) };
    crate::comeback::runs_again(&dir);
    let mut core = SessionCore::with_apphost(w, h, cfg.clone(), Box::new(apphost));
    core.set_launch_records(std::sync::Arc::clone(&launch_records));
    core.wake_on_change(wakers.clone());
    // tsk-b7wpsh review 13436 item B: the first replacement can also happen in
    // `ensure_apphost()` above. Record it so a replacement that STILL reports
    // another build does not start the replace loop.
    if replaced_at_startup {
        core.note_replace_attempted();
    }
    // Reload the seat watch so a daemon restart does not lose the exit
    // counts, the give-up flag, or a pending restart (tsk-cednkh round-2
    // item 2). Only the daemon does this; in-process cores stay empty.
    core.load_seat_watch(&dir);
    // Start the background system poller and feed its shared snapshot to the
    // session so the menubar tray reflects live host state. It rests until a
    // client attaches.
    let poller = crate::poller::SystemPoller::start(wakers.clone());
    core.attach_tray_state(poller.state());
    // Rebuild windows for any apps the apphost already owns (reload / crash
    // recovery). Only auto-launch the configured apps on a truly fresh start.
    // Auto-launch the configured apps ONLY on a genuinely fresh apphost. If the
    // apphost already owns apps (reload / crash recovery), restore their windows
    // instead — never re-launch, or we'd spawn duplicates of apps that are still
    // alive (e.g. when a window's restore meta is missing).
    if core.host_app_count() == 0 {
        for app in &cfg.apps {
            core.apply(ClientMsg::Launch {
                name: app.name.clone(),
                command: app.command.clone(),
                args: app.args.clone(),
                cwd: None,
                maximized: false,
                answers: vec![],
                answer_timeout: 0,
                token: None,
            });
        }
    } else {
        let restored = core.restore_windows_from_host();
        crate::dbg_log(&format!("frontend: restored {restored} app window(s) from apphost"));
        // Wait briefly for the apphost to stream each restored app's first frame
        // so the first paint shows real content instead of a blank window flash.
        for _ in 0..30 {
            if core.app_windows_ready() {
                break;
            }
            std::thread::sleep(Duration::from_millis(16));
        }
    }
    // Safety check: if the running apphost is older than this binary can
    // safely talk to AND owns live apps, raise the "restart app server"
    // dialog so the user can save work first (instead of silent breakage).
    core.check_apphost_compat();
    // Honour a one-shot UI reopen hint (e.g. reopen Settings → Updates after an
    // in-app update reloaded the frontend).
    core.reopen_ui_from_hint();
    let mut comp = Compositor::new(w, h);

    // While unattached, the loop waits in `accept()`. `tuiui kill`/`reload` poke
    // the main socket (a no-op connection) to wake it at once, see `main.rs`. A
    // poke can be lost, so each poll tick (1 s) looks for a control message too.
    //
    // While `--answer` rules are pending the loop also wakes on each accept
    // tick (no client needed) and steps them, so an unattended launch gets
    // answered; with no rules pending nothing changes. The same holds for the
    // seat restart watch (tsk-cednkh): while an enabled seat has an app whose
    // exit is not handled, or a restart is waiting for its time, the loop wakes
    // and steps the watch, so a seat comes back after a crash even with no
    // client attached.
    let mut reloading = false;
    loop {
        let no_ctl = || {
            ctl.load(Ordering::SeqCst) == CTL_NONE
                && ctl_queue.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
        };
        let stream = match listener.accept_tick(no_ctl, || {
            // The 300 ms tick is for pending `--answer` rules (tsk-4v3kbc review
            // B) and for the seconds a replacement job runs. The seat watch (tsk-cednkh) keeps its 1 s tick. The
            // deferred apphost replace (tsk-b7wpsh review item 3) keeps a 1 s
            // tick while a replace is pending, so an unattended daemon still
            // replaces an idle old-build server at the first idle moment. With
            // none of these wanting one, `None` polls 1 s and continues without
            // a Tick, exactly the old `accept()` behaviour: an idle daemon with
            // no seats, no answers and no pending replace stays untouched
            // (tuiui-dev 13139, and idle_guard_tests stays green).
            if core.has_pending_answers() || core.replacement_running() {
                Some(crate::rebind::ACCEPT_TICK_PENDING_MS)
            } else if core.seat_watch_needs_tick() || core.apphost_replace_pending() {
                // The seat watch (tsk-cednkh) and the deferred apphost replace
                // (tsk-b7wpsh review item 3) both want a 1 s wake.
                Some(crate::rebind::ACCEPT_TICK_MS)
            } else {
                None
            }
        }) {
            crate::rebind::AcceptOutcome::Client(s) => s,
            crate::rebind::AcceptOutcome::Tick => {
                core.notice_lost_app_server();
                core.pump_respawns();
                core.pump_auto_answers();
                core.step_seat_watch();
                // tsk-b7wpsh review item 3: the deferred replace also runs
                // unattended. `apphost_replace_pending` gates the tick, so this
                // only does work when another-build server is up; the pump is a
                // no-op otherwise (and after a successful swap the host reports
                // the current build, so the pending state clears).
                step_replacement(&mut core);
                core.sync_app_meta();
                if core.shutdown_requested() {
                    break;
                }
                if core.reload_requested() {
                    reloading = true;
                    break;
                }
                continue;
            }
            // A control message without its poke; a late poke is served below
            // as a client that leaves at once.
            crate::rebind::AcceptOutcome::Stop => {
                apply_ctl(&ctl, &ctl_queue, &mut core);
                core.sync_app_meta();
                core.clear_quit();
                if core.shutdown_requested() {
                    break;
                }
                if core.reload_requested() {
                    reloading = true;
                    break;
                }
                continue;
            }
        };
        let ctl_handled = apply_ctl(&ctl, &ctl_queue, &mut core);
        // Headless launches (`tuiui launch` with no client) create windows here;
        // push their meta to the apphost now, since the per-frame sync only
        // runs while a client is attached. `tuiui ps --json` reads the name
        // from this meta.
        core.sync_app_meta();
        if ctl_handled {
            // A control message arrived while unattached; this stream is the wake
            // poke. Don't serve it as a client.
        } else if crate::peercred::check_or_log(&stream, "daemon") {
            // A detach queued while nobody was attached (a late takeover) must
            // not bounce the client that is attaching now.
            core.clear_quit();
            attached.store(true, Ordering::SeqCst);
            poller.set_attached(true);
            serve_client(&mut core, &mut comp, stream, &ctl, &ctl_queue, &wakers);
            poller.set_attached(false);
            attached.store(false, Ordering::SeqCst);
            // A CLI that saw us attached skipped its wake poke; apply anything
            // it queued now rather than waiting for the next connection.
            apply_ctl(&ctl, &ctl_queue, &mut core);
            core.sync_app_meta();
        }
        core.clear_quit();
        if core.shutdown_requested() {
            break;
        }
        if core.reload_requested() {
            reloading = true;
            break;
        }
    }
    listener.close();
    if let Some(ctl_listener) = &ctl_listener {
        ctl_listener.close();
    }
    if !reloading {
        core.shutdown(); // full stop: kills apps + tells the apphost to exit
        // An app server the running job still brings up must not outlive us.
        if let Some(Replaced::Up(mut host)) = core.wait_for_replacement(Duration::from_secs(12)) {
            host.shutdown_host();
        }
    } else {
        crate::dbg_log("daemon: reload — exiting to restart, apphost preserved");
    }
    // On reload we just drop `core` (its RemoteAppHost disconnects); the apphost
    // keeps running so the next frontend can restore the apps.
    Ok(())
}

/// The app servers that [`ensure_apphost`] started itself, and whether it has
/// to give up. Under one lock, so none can be started after giving up.
#[derive(Default)]
struct Starting {
    children: Vec<std::process::Child>,
    /// The per-user service was asked for one, which is not our child.
    service: bool,
    given_up: bool,
}

impl Starting {
    fn spawn(this: &Mutex<Starting>) -> std::io::Result<()> {
        let mut st = this.lock().unwrap_or_else(|e| e.into_inner());
        if st.given_up {
            return Err(std::io::Error::other("the start was given up"));
        }
        st.children.push(spawn_apphost()?);
        Ok(())
    }

    /// Ask the installed service for an app server; `false` if there is none.
    /// It serves the default instance only, so no other one may start it.
    fn by_service(this: &Mutex<Starting>) -> bool {
        let lock = || this.lock().unwrap_or_else(|e| e.into_inner());
        let before = {
            let mut st = lock();
            if st.given_up || !crate::protocol::is_default_instance() {
                return false;
            }
            // Before asking, and without the lock while it runs: it can take long.
            // Taken back below if there is no service, or every `kill` would wait
            // for one.
            std::mem::replace(&mut st.service, true)
        };
        let asked = crate::service::ensure_started();
        lock().service = before || asked;
        asked
    }
}

/// [`ensure_apphost`], given up when `tuiui kill` comes meanwhile (`None`).
/// Bringing the app server up can wait for many seconds, so it runs on its own
/// thread while this one looks at the control flag.
fn start_apphost(ctl: &AtomicU8) -> std::io::Result<Option<(crate::apphost::RemoteAppHost, bool)>> {
    let starting = Arc::new(Mutex::new(Starting::default()));
    let (tx, rx) = mpsc::channel();
    let shared = Arc::clone(&starting);
    std::thread::spawn(move || {
        let _ = tx.send(ensure_apphost(&shared));
    });
    let result = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Err(mpsc::RecvTimeoutError::Timeout) if ctl.load(Ordering::SeqCst) == CTL_SHUTDOWN => break None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(result) => break Some(result),
            Err(e) => break Some(Err(std::io::Error::other(e))),
        }
    };
    let lock = || starting.lock().unwrap_or_else(|e| e.into_inner());
    match result {
        Some(Ok(up)) => {
            lock().children.drain(..).for_each(reap);
            return Ok(Some(up));
        }
        // `kill` stops the app server too, so the start can also fail on that.
        Some(Err(e)) if ctl.load(Ordering::SeqCst) != CTL_SHUTDOWN => {
            crate::dbg_log(&format!("daemon: no app server: {e}"));
            return Err(e);
        }
        _ => {}
    }
    crate::dbg_log("daemon: told to shut down while starting");
    let service = {
        let mut st = lock();
        st.given_up = true;
        st.service
    };
    // `kill` reaches only an app server that listens already. One that is just
    // coming up is stopped here, or it would stay without a daemon. One of the
    // service is not our child, so it can only be waited for; the worker ends
    // on its own when none comes up.
    let grace = Duration::from_secs(if service { 15 } else { 1 });
    if let Ok(Ok((mut host, _))) = rx.recv_timeout(grace) {
        host.shutdown_host();
    } else {
        // Ours, and no app was launched in it yet.
        for child in &mut lock().children {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    Ok(None)
}

/// Ensure the apphost process is running and return a connected handle. Spawns
/// `tuiui --apphost` (detached) if its socket is absent, then connects.
/// Connect to the app server, replacing an idle old-build one (tsk-b7wpsh).
/// Returns the app server handle and whether a replacement was performed this
/// startup, so the caller can record the give-up flag (review 13436 item B:
/// also when the first replacement happened in `ensure_apphost()`).
fn ensure_apphost(starting: &Mutex<Starting>) -> std::io::Result<(crate::apphost::RemoteAppHost, bool)> {
    use crate::protocol::apphost_socket_path;
    let path = apphost_socket_path();
    if UnixStream::connect(&path).is_err() {
        // Prefer the installed per-user service so the *supervised* apphost owns
        // the apps. On macOS that one runs in the GUI login session, which is why
        // Keychain-backed logins (e.g. the Claude Code CLI) work inside it — a
        // detached on-demand apphost we spawn here would not. Only spawn our own
        // when no service is installed, or as a fallback if the service didn't
        // bring its socket up in time.
        let used_service = Starting::by_service(starting);
        if !used_service {
            Starting::spawn(starting)?;
        }
        if !wait_for_socket(&path) && used_service {
            // The service was installed but didn't start in time; fall back so the
            // daemon still gets a working apphost rather than failing to connect.
            // tsk-b7wpsh review item 8: ask the service to start AGAIN first. The
            // first `ensure_started()` can race the unit going active (a
            // `systemctl --user start` / `launchctl kickstart` on a unit that is
            // still activating is a no-op), and the detached fallback would lose
            // the login session on macOS (Keychain). Only spawn detached if the
            // service still brings nothing up after this second ask.
            let retried = Starting::by_service(starting);
            if !retried || !wait_for_socket(&path) {
                Starting::spawn(starting)?;
                wait_for_socket(&path);
            }
        }
    }
    let mut remote = crate::apphost::RemoteAppHost::connect(&path)?;
    // tsk-b7wpsh: after an update the app server can still run the OLD build,
    // because `reload` restarts only this daemon. If it reports another build
    // (its roster `build` differs from this binary's, or it predates the field
    // entirely) AND protocol v11+ (so it can answer the replace request), ask
    // it to exit IF it owns no running app; then bring up the current build.
    // The idle decision is made inside the app server in one atomic step under
    // its host lock, so an app launched at that exact moment is never closed.
    // An older server (proto < 11) never answers and is left alone; a busy
    // server answers `replaced: false` and stays up. A busy server (or no
    // answer) closes nothing; it keeps running and Settings reports it is still
    // on the older build.
    if apphost_is_other_build(&remote)
        && remote.proto_version() >= crate::apphost::proto::REPLACE_IF_IDLE_PROTO
    {
        let exited = remote.ask_replace_if_idle().is_some_and(|answer| old_server_exited(&answer, &path));
        if exited {
            crate::dbg_log("daemon: app server of another build exited while idle; bringing up the current build");
            wait_for_socket_gone(&path);
            return bring_up(&path, || Starting::by_service(starting), || Starting::spawn(starting)).map(|r| (r, true));
        }
    }
    Ok((remote, false))
}

/// Whether the connected app server runs a DIFFERENT build than this binary.
/// A roster that omits `build` (an app server older than tsk-b7wpsh) counts as
/// another build; `None` build with proto < 11 is handled by the caller before
/// it asks for a replace.
fn apphost_is_other_build(remote: &crate::apphost::RemoteAppHost) -> bool {
    remote.build_version().as_deref() != Some(crate::VERSION)
}

/// Wait for the old app server's answer to a replace request (up to 2 s), and
/// say whether it has exited. `answer` closes without a value when our own
/// connection to it has ended. Without any answer the socket decides: no longer
/// accepting means the server is gone and only its reply was lost.
fn old_server_exited(answer: &mpsc::Receiver<bool>, path: &std::path::Path) -> bool {
    match answer.recv_timeout(Duration::from_secs(2)) {
        Ok(exiting) => exiting,
        Err(e) => {
            let gone = e == mpsc::RecvTimeoutError::Disconnected || !socket_accepts(path);
            if gone {
                crate::dbg_log("daemon: apphost replace: no answer, but the old app server is gone");
            }
            gone
        }
    }
}

/// Bring up the current build after the old app server exited, and connect to
/// it. A server that is already on the socket, whoever started it, is used as
/// it is. The per-user service goes first, so its app server owns the apps;
/// without one, or if it brings nothing up, start one directly. This can wait
/// for many seconds: never call it from the render loop.
fn bring_up(
    path: &std::path::Path,
    by_service: impl Fn() -> bool,
    spawn: impl Fn() -> std::io::Result<()>,
) -> std::io::Result<crate::apphost::RemoteAppHost> {
    if !socket_accepts(path) && (!by_service() || !wait_for_socket(path)) {
        spawn()?;
        wait_for_socket(path);
    }
    crate::apphost::RemoteAppHost::connect(path)
}

/// tsk-b7wpsh item 4: one non-blocking step of the DEFERRED replace.
/// `ensure_apphost` replaces an idle old-build app server at startup; this
/// covers one that was BUSY then. At the first moment it owns no running app,
/// ask it to exit and bring up the current build, so nobody has to run
/// `tuiui kill` by hand. Nothing is ever closed: the app server decides again,
/// under its own lock, when the request arrives.
///
/// Asking, starting and connecting can each wait for seconds, so they run on
/// one worker thread at a time and the session picks up the result.
fn step_replacement(core: &mut SessionCore) {
    core.poll_replacement();
    if core.replacement_running() || !core.apphost_replace_pending() {
        return;
    }
    let path = crate::protocol::apphost_socket_path();
    if core.replacement_owed() {
        match core.next_server_due(|| socket_accepts(&path)) {
            NextServer::Wait => {}
            NextServer::Start => core.start_replacement(move || bring_up_job(&path)),
            NextServer::StartIfStopped(pid) => core.start_replacement(move || {
                come_back(&path, || crate::service::stopped_by_message(pid), || bring_up_job(&path))
            }),
            // It may be stopped on purpose before we get there: start none then.
            NextServer::Connect => core.start_replacement(move || {
                crate::apphost::RemoteAppHost::connect(&path).map_or_else(Replaced::Failed, |r| up(&path, r))
            }),
        }
        return;
    }
    if !core.replace_backoff_elapsed() {
        return;
    }
    let should_ask = {
        let host = core.apphost_mut();
        // Another build? A host that reports no build (in-process, or an app
        // server too old to say) is not one the daemon can replace. Only a
        // server that declares protocol v11+ knows `ReplaceIfIdle`: the floor
        // is fixed, not `PROTO_VERSION`. With a running app, close nothing.
        host.build_version().is_some_and(|b| b != crate::VERSION)
            && host.proto_version() >= crate::apphost::proto::REPLACE_IF_IDLE_PROTO
            && !host.list().iter().any(|id| host.is_alive(*id))
    };
    if !should_ask {
        return;
    }
    // Reap finished seats before asking, so an exit since the last pass is
    // handled once: `set_apphost` closes windows without `handle_seat_exit`.
    core.reap_dead();
    let Some(answer) = core.apphost_mut().ask_replace_if_idle() else { return };
    core.start_replacement(move || {
        if !old_server_exited(&answer, &path) {
            return Replaced::Kept;
        }
        wait_for_socket_gone(&path);
        bring_up_job(&path)
    });
}

fn bring_up_job(path: &std::path::Path) -> Replaced {
    let by_service = || crate::protocol::is_default_instance() && crate::service::ensure_started();
    // Collected at once: a dead one must not stay for as long as this waits.
    match bring_up(path, by_service, || spawn_apphost().map(reap)) {
        Ok(remote) => up(path, remote),
        Err(e) => Replaced::Failed(e),
    }
}

fn up(path: &std::path::Path, remote: crate::apphost::RemoteAppHost) -> Replaced {
    crate::comeback::runs_again(dir_of(path));
    Replaced::Up(Box::new(remote))
}

fn dir_of(sock: &std::path::Path) -> &std::path::Path {
    sock.parent().unwrap_or(std::path::Path::new("."))
}

/// Bring back an app server that the service ran, if a stop message ended it:
/// one from before stops needed a confirmed note ends on any. Not too often, or
/// whatever sends the message keeps it going round for ever.
fn come_back(path: &std::path::Path, stopped_by_message: impl FnOnce() -> bool, bring_up: impl FnOnce() -> Replaced) -> Replaced {
    if !stopped_by_message() {
        return Replaced::Off(None);
    }
    if !crate::comeback::once_more(dir_of(path)) {
        crate::dbg_log(&format!("daemon: {}", crate::comeback::STAYS_OFF));
        return Replaced::Off(Some(crate::comeback::STAYS_OFF));
    }
    crate::dbg_log("daemon: the app server was stopped without a confirmation; bringing it back");
    bring_up()
}

/// Poll until the apphost socket is GONE (the old app server exited and removed
/// it), for up to ~5s. Returns whether it went away. Used before spawning the
/// replacement so the new listener cannot bind over a live one.
fn wait_for_socket_gone(path: &std::path::Path) -> bool {
    for _ in 0..100 {
        if UnixStream::connect(path).is_err() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Spawn `tuiui --apphost` detached into its own process group, tagged with
/// this instance's socket dir so its processes are distinguishable in `ps`.
/// Hand the child to [`reap`] when it is to stay.
fn spawn_apphost() -> std::io::Result<std::process::Child> {
    let exe = crate::own_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(server_argv("--apphost", &socket_dir()))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
}

/// Collect the child when it ends, or it stays in the process table as a zombie.
fn reap(mut child: std::process::Child) {
    std::thread::spawn(move || child.wait());
}

/// Poll the apphost socket for up to ~5s. Returns whether it came up.
fn wait_for_socket(path: &std::path::Path) -> bool {
    for _ in 0..100 {
        if UnixStream::connect(path).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// tsk-b7wpsh review 13436 item A: whether the apphost socket still accepts a
/// connection. The server.rs comment "the daemon also probes the socket, so a
/// lost reply cannot strand it" describes this probe; before item A it did not
/// exist. Used after a `ReplaceIfIdle` answer that is not `Some(false)` (a
/// timeout or a lost reply): if the socket no longer accepts, the server has
/// exited and the caller must go on to the bring-up instead of stranding on a
/// dead handle. A connection that is accepted and immediately dropped is a live
/// server, so it returns true.
fn socket_accepts(path: &std::path::Path) -> bool {
    UnixStream::connect(path).is_ok()
}

/// Shortest time between two frames that were sent.
const TICK: Duration = Duration::from_millis(16);

/// The rest after a look that found nothing to send, if the person did something
/// just before: the answer of an app often follows a key by a few milliseconds.
const TICK_NO_NEWS: Duration = Duration::from_millis(4);

/// How long to rest after each look. The short rest comes at most once per [`TICK`]
/// and only after input of the attached client, or apps that change where nobody
/// sees it would make the loop look more often than it draws.
#[derive(Default)]
struct Rest {
    /// The client sent something since the last look that drew.
    input: bool,
    last_short: Option<Instant>,
}

impl Rest {
    fn after_look(&mut self, sent: bool, now: Instant) -> Duration {
        let input = std::mem::take(&mut self.input);
        if sent || !input || self.last_short.is_some_and(|t| now - t < TICK) {
            return TICK;
        }
        self.last_short = Some(now);
        TICK_NO_NEWS
    }
}

/// Without any event the loop looks this often, for what only time brings: a
/// seat's restart, a new file on the desktop, the next app server.
const LOOK_AT_LEAST: Duration = Duration::from_millis(250);

/// An attached desktop is drawn at least this often, for the few things that
/// only time changes: a notice that ends, the ages in the activity monitor.
const REDRAW_AT_LEAST: Duration = Duration::from_secs(1);

/// Pass on what the client sends, and wake the loop for each message and for the end.
fn read_client(stream: UnixStream, tx: mpsc::Sender<ClientMsg>, waiter: &Waiter) {
    let mut r = BufReader::new(stream);
    let mut line: Vec<u8> = Vec::new();
    loop {
        line.clear();
        match crate::protocol::read_line_capped(&mut r, &mut line, crate::protocol::MAX_CLIENT_LINE) {
            Ok(0) => break, // EOF == detached
            Err(e) => {
                if e.kind() == std::io::ErrorKind::InvalidData {
                    crate::dbg_log(&format!(
                        "daemon: client sent a line over the {} byte limit; closing that connection",
                        crate::protocol::MAX_CLIENT_LINE
                    ));
                }
                break;
            }
            Ok(_) => {
                if let Ok(msg) = serde_json::from_slice::<ClientMsg>(line.trim_ascii()) {
                    if tx.send(msg).is_err() {
                        break;
                    }
                    waiter.set(0);
                }
            }
        }
    }
    // First the end of the channel, then the wake, or the loop finds it empty.
    drop(tx);
    waiter.set(0);
}

/// Serve one attached client until it detaches (socket closes) or asks to detach.
fn serve_client(
    core: &mut SessionCore,
    comp: &mut Compositor,
    stream: UnixStream,
    ctl: &Arc<AtomicU8>,
    ctl_queue: &CtlQueue,
    wakers: &Wakers,
) {
    let Ok(reader_stream) = stream.try_clone() else { return };
    let mut writer = stream;
    let waiter = wakers.register();

    // Read client messages on a thread; the main loop drains them and ticks.
    let (tx, rx) = mpsc::channel::<ClientMsg>();
    let wake = Arc::clone(&waiter);
    std::thread::spawn(move || read_client(reader_stream, tx, &wake));

    // Force a full repaint for the freshly attached client.
    comp.resize(comp.width(), comp.height());
    // Image ids whose bytes this client has already received (reset per attach,
    // mirroring the full cell-repaint above).
    let mut sent_image_ids: std::collections::HashSet<u64> = std::collections::HashSet::new();
    // Ask the client to wipe the terminal (cells + images) before the next
    // frame. Set on attach and on every resize: the emulator may have reflowed
    // cells and kept image placements the incremental diff/delete stream no
    // longer knows about, so only a full re-baseline is trustworthy.
    let mut clear_pending = true;
    let mut drawn: Option<Instant> = None;
    // No look at the apps and no frame before this moment.
    let mut rest_until = Instant::now();
    let mut rest = Rest::default();
    let mut sent: Option<(Option<crate::geometry::Point>, crate::protocol::Flags, Vec<crate::protocol::ImagePlacement>)> = None;

    loop {
        // Before looking: what comes during the look sets it again.
        waiter.clear();
        // Apply all pending input, also while the loop rests between two frames.
        loop {
            match rx.try_recv() {
                Ok(ClientMsg::Resize { w, h }) => {
                    comp.resize(w, h);
                    core.apply(ClientMsg::Resize { w, h });
                    clear_pending = true;
                    // The client's wipe frees transmitted image data; re-send it.
                    sent_image_ids.clear();
                }
                Ok(msg) => {
                    rest.input = true;
                    core.apply(msg);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return, // client gone
            }
        }
        // Out-of-band `tuiui kill` / `tuiui reload` (control socket) — honored even
        // though this client is attached.
        apply_ctl(ctl, ctl_queue, core);
        if core.shutdown_requested() {
            return;
        }

        if Instant::now() < rest_until {
            waiter.wait_until(rest_until);
            continue;
        }

        // Before the pumps: an app event that lands while they run must still
        // count as new on the next tick.
        let sources = core.sources_changed();

        core.notice_lost_app_server();
        // The seat restart watch runs before `reap_dead`, so a seat's exit is
        // handled once and the relaunch happens even if the dead window is
        // reaped this same tick (tsk-cednkh, rule 2).
        core.step_seat_watch();
        core.reap_dead();
        // tsk-b7wpsh item 4: deferred replace. If the app server is on another
        // build and is now idle (it was busy when the daemon connected), replace
        // it with the current build at this first idle moment; nothing is closed.
        step_replacement(core);
        core.pump_app_events();
        core.sync_app_titles();
        core.refresh_app_graphics();
        core.sync_app_meta();
        core.pump_thumbnails();
        core.refresh_activity();
        core.poll_desktop_dir();
        let leaving = core.quit_requested() || core.reload_requested();
        let due = drawn.is_none_or(|t| t.elapsed() >= REDRAW_AT_LEAST);
        // `|`, not `||`: the change must be taken either way.
        if !(core.take_changed() | sources | clear_pending | leaving | due) {
            waiter.wait_until(Instant::now() + LOOK_AT_LEAST);
            continue;
        }
        drawn = Some(Instant::now());
        let frame = core.build_frame();
        comp.composite(&frame.layers, frame.cursor);
        let changes = comp.diff();
        let flags = core.frame_flags();
        // Send PNG bytes once per image id (base64); later frames carry only the
        // small placement list.
        let mut image_data = Vec::new();
        for p in &frame.images {
            if p.visible && sent_image_ids.insert(p.id) {
                if let Some(png) = core.image_png(p.id) {
                    image_data.push(crate::protocol::ImageBlob {
                        id: p.id,
                        png_base64: crate::kitty::b64(&png),
                    });
                }
            }
        }
        let clipboard = core.take_clipboard();
        let switch_to = core.switch_spec();
        let now = (frame.cursor, flags, frame.images);
        let news = clear_pending
            || !changes.is_empty()
            || !image_data.is_empty()
            || clipboard.is_some()
            || switch_to.is_some()
            || sent.as_ref() != Some(&now);
        if news {
            let mut buf = serde_json::to_vec(&FrameMsg {
                changes,
                cursor: now.0,
                flags: now.1.clone(),
                images: now.2.clone(),
                image_data,
                clear: clear_pending,
                switch_to,
                clipboard,
            })
                .unwrap_or_default();
            buf.push(b'\n');
            if writer.write_all(&buf).is_err() {
                return; // client gone
            }
            comp.commit();
            sent = Some(now);
        }
        clear_pending = false;

        if core.quit_requested() {
            if let Some(spec) = core.switch_spec() {
                crate::dbg_log(&format!("daemon: switch frame delivered (→ {} {})", spec.name, spec.host));
            }
            return; // detach (flag already delivered)
        }
        if core.reload_requested() {
            return; // reload flag delivered; daemon will restart, apphost untouched
        }
        let now = Instant::now();
        rest_until = now + rest.after_look(news, now);
    }
}

/// If a control message has arrived, apply it to `core` (setting its
/// shutdown/reload flag, which the loops already act on) and return `true`.
fn apply_ctl(ctl: &Arc<AtomicU8>, queue: &CtlQueue, core: &mut SessionCore) -> bool {
    // Drain under the lock into a local batch, then release it before applying:
    // `core.apply` can be slow (spawns, theme reload), and holding the lock
    // across it would block the control thread's push. `into_inner` recovers a
    // poisoned lock so one panic can't wedge the control path forever.
    let batch: Vec<ClientMsg> = {
        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
        q.drain(..).collect()
    };
    for msg in batch {
        core.apply(msg);
    }
    match ctl.swap(CTL_NONE, Ordering::SeqCst) {
        CTL_SHUTDOWN => {
            core.stop_confirmed();
            true
        }
        CTL_RELOAD => {
            core.apply(ClientMsg::Reload);
            true
        }
        _ => false,
    }
}

/// JSON-encode a string for a one-line answer (escaped, quoted).
fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// Accept control connections for the daemon's lifetime, flipping the shared flag
/// on `Shutdown` / `Reload`. Each connection is one short-lived message from the
/// `tuiui kill` / `tuiui reload` CLI.
fn serve_control(
    listener: &RebindListener,
    ctl: Arc<AtomicU8>,
    queue: CtlQueue,
    attached: Arc<AtomicBool>,
    wakers: Wakers,
    launch_records: Arc<crate::session::LaunchRecords>,
) {
    while let Some(stream) = listener.accept(|| true) {
        if !crate::peercred::check_or_log(&stream, "daemon control") {
            continue;
        }
        let mut r = BufReader::new(stream);
        let mut line: Vec<u8> = Vec::new();
        let read = crate::protocol::read_line_capped(&mut r, &mut line, crate::protocol::MAX_CLIENT_LINE);
        if let Err(e) = &read {
            if e.kind() == std::io::ErrorKind::InvalidData {
                crate::dbg_log(&format!(
                    "daemon: control peer sent a line over the {} byte limit; closing that connection",
                    crate::protocol::MAX_CLIENT_LINE
                ));
            }
        }
        if read.is_ok() {
            match serde_json::from_slice::<ClientMsg>(line.trim_ascii()) {
                Ok(ClientMsg::AttachStatus) => {
                    let reply = format!("{{\"attached\":{}}}\n", attached.load(Ordering::SeqCst));
                    let _ = r.get_mut().write_all(reply.as_bytes());
                }
                Ok(ClientMsg::Shutdown) if crate::stopnote::allows_me(listener.path().parent().unwrap_or(std::path::Path::new("."))) => {
                    ctl.store(CTL_SHUTDOWN, Ordering::SeqCst)
                }
                // Here, before anything acts on the flag: also the start does.
                Ok(ClientMsg::Shutdown) => {
                    let said = crate::stopnote::refused(r.get_ref());
                    crate::dbg_log(&format!("daemon: {said}"));
                    queue.lock().unwrap_or_else(|e| e.into_inner()).push(ClientMsg::StopRefused(said));
                }
                Ok(ClientMsg::Reload) => ctl.store(CTL_RELOAD, Ordering::SeqCst),
                // Answer a `tuiui launch` token question from the shared records
                // the session wrote: the app/pid, the spawn error, or `waiting`
                // while it still works for an app server. One JSON line, and the
                // connection is closed after it so the caller sees the answer.
                Ok(ClientMsg::LaunchResult { token }) => {
                    let reply = match launch_records.lookup(&token) {
                        None => format!("{{\"token\":{},\"waiting\":true}}\n", json_string(&token)),
                        Some(r) => match &r.error {
                            Some(e) => format!("{{\"token\":{},\"error\":{}}}\n", json_string(&r.token), json_string(e)),
                            None => match r.app {
                                Some(app) => format!(
                                    "{{\"token\":{},\"app\":{},\"pid\":{}}}\n",
                                    json_string(&r.token),
                                    app,
                                    r.pid.map(|p| p.to_string()).unwrap_or_else(|| "null".into())
                                ),
                                None => format!("{{\"token\":{},\"waiting\":true}}\n", json_string(&r.token)),
                            },
                        },
                    };
                    let _ = r.get_mut().write_all(reply.as_bytes());
                }
                // Any other message (e.g. `tuiui launch/tile/theme/msg` from the
                // CLI or the desktop assistant) queues for the render loop.
                Ok(msg) => {
                    crate::dbg_log(&format!("ctl: queued {}", msg.log_form()));
                    queue.lock().unwrap_or_else(|e| e.into_inner()).push(msg);
                }
                Err(_) => {}
            }
            wakers.wake_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What sends the stop may send it again to the next one (the resumed session
    /// that repeats its command).
    #[test]
    fn an_app_server_comes_back_three_times_and_only_after_a_stop_message() {
        let dir = std::env::temp_dir().join(format!("tuiui-comeback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("apphost.sock");
        let started = std::cell::Cell::new(0);
        let back = |stopped: bool| {
            come_back(&sock, || stopped, || {
                started.set(started.get() + 1);
                Replaced::Kept
            })
        };
        assert!(matches!(back(false), Replaced::Off(None)) && started.get() == 0, "it ended another way");
        for n in 1..=3 {
            assert!(matches!(back(true), Replaced::Kept) && started.get() == n);
        }
        assert!(matches!(back(true), Replaced::Off(Some(_))) && started.get() == 3, "the fourth");
        assert!(crate::comeback::stays_off(&dir));
        assert!(matches!(back(false), Replaced::Off(None)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Hidden apps that write without end must not cost more than shown ones.
    #[test]
    fn the_short_rest_needs_input_and_comes_once_per_frame() {
        let (mut rest, start) = (Rest::default(), Instant::now());
        // What the loop does: input or none, then a look that sent a frame or not.
        let mut look = |input: bool, sent: bool, at: Duration| {
            rest.input |= input;
            rest.after_look(sent, start + at)
        };
        let ms = Duration::from_millis;
        assert_eq!(look(false, false, ms(0)), TICK, "nobody did anything");
        assert_eq!(look(true, false, ms(100)), TICK_NO_NEWS, "the answer may come at once");
        assert_eq!(look(false, false, ms(200)), TICK, "one input, one short rest");
        assert_eq!(look(true, true, ms(300)), TICK, "a frame was sent");
        assert_eq!(look(false, false, ms(400)), TICK, "that input is used up too");
        assert_eq!(look(true, false, ms(500)), TICK_NO_NEWS);
        assert_eq!(look(true, false, ms(504)), TICK, "once per frame");
        assert_eq!(look(true, false, ms(516)), TICK_NO_NEWS, "the next frame");
    }

    /// Wait for the wake itself, not for a moment, so a slow machine cannot fail it.
    fn woken(waiter: &crate::apphost::wake::Waiter) -> bool {
        waiter.wait_until(std::time::Instant::now() + std::time::Duration::from_secs(10));
        waiter.is_set()
    }

    #[test]
    fn a_message_of_the_client_and_its_end_wake_the_loop() {
        let (mut client, daemon) = UnixStream::pair().unwrap();
        let waiter = Wakers::default().register();
        waiter.clear();
        let (tx, rx) = mpsc::channel();
        let wake = Arc::clone(&waiter);
        std::thread::spawn(move || read_client(daemon, tx, &wake));

        let mut line = serde_json::to_vec(&ClientMsg::Key(b"a".to_vec())).unwrap();
        line.push(b'\n');
        client.write_all(&line).unwrap();
        assert!(woken(&waiter), "a message");
        assert!(rx.try_recv().is_ok(), "woken before the message was there");

        waiter.clear();
        drop(client);
        assert!(woken(&waiter), "the end");
        assert_eq!(rx.try_recv().err(), Some(mpsc::TryRecvError::Disconnected), "woken before the end was there");
    }

    /// The `tuiui` command does not poke the loop while a client is attached.
    #[test]
    fn a_control_message_wakes_the_loop() {
        let dir = std::env::temp_dir().join(format!("tuiui-ctl-wake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.sock");
        let listener = RebindListener::bind(&path, "test").unwrap();
        let (ctl, queue, wakers) = (Arc::new(AtomicU8::new(CTL_NONE)), CtlQueue::default(), Wakers::default());
        let waiter = wakers.register();
        {
            let (listener, ctl, queue) = (listener.clone(), ctl.clone(), queue.clone());
            let records = std::sync::Arc::new(crate::session::LaunchRecords::new());
            std::thread::spawn(move || serve_control(&listener, ctl, queue, Default::default(), wakers, records));
        }
        let send = |msg: &ClientMsg| {
            let mut line = serde_json::to_vec(msg).unwrap();
            line.push(b'\n');
            UnixStream::connect(&path).unwrap().write_all(&line).unwrap();
        };
        waiter.clear();
        send(&ClientMsg::OpenSettings);
        assert!(woken(&waiter), "a queued message");
        assert_eq!(queue.lock().unwrap().len(), 1, "woken before the message was there");
        waiter.clear();
        send(&ClientMsg::Reload);
        assert!(woken(&waiter), "a reload");
        assert_eq!(ctl.load(Ordering::SeqCst), CTL_RELOAD, "woken before the flag was there");
        listener.close();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
