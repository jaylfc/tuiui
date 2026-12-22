//! The tuiui daemon: owns the [`SessionCore`] (windows + PTYs) and serves frames
//! to one attached client at a time over a Unix socket. Apps keep running while
//! detached, so reattaching restores the live session.
//!
//! A second `tuiui attach` would queue behind the attached client forever, so
//! the CLI first asks the control socket (`ClientMsg::AttachStatus`) whether a
//! client is attached: plain `attach` then refuses with a hint, and
//! `attach --takeover` sends `ClientMsg::DetachClient` (the attached client
//! gets a normal detach) and connects once the daemon is free.

use crate::apphost::AppHost;
use crate::compositor::Compositor;
use crate::config::Config;
use crate::protocol::{daemon_ctl_path, server_argv, socket_dir, socket_path, FrameMsg};
use crate::rebind::RebindListener;
use crate::session::{ClientMsg, SessionCore};
use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

/// Out-of-band control messages (`tuiui launch/tile/theme/msg`) queued by the
/// control-socket thread and drained into the session by the render loop.
type CtlQueue = Arc<std::sync::Mutex<Vec<ClientMsg>>>;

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
    let ctl_queue: CtlQueue = Arc::new(std::sync::Mutex::new(Vec::new()));
    // Whether a desktop client is attached right now (answered on the control
    // socket so a second `tuiui attach` can refuse / take over instead of hanging).
    let attached = Arc::new(AtomicBool::new(false));
    let ctl_listener = RebindListener::bind(&ctl_path, "daemon control").ok();
    if let Some(ctl_listener) = ctl_listener.clone() {
        ctl_listener.watch();
        let ctl_flag = Arc::clone(&ctl);
        let queue = Arc::clone(&ctl_queue);
        let attached = Arc::clone(&attached);
        std::thread::spawn(move || serve_control(&ctl_listener, ctl_flag, queue, attached));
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
    let (apphost, replaced_at_startup) = ensure_apphost()?;
    let mut core = SessionCore::with_apphost(w, h, cfg.clone(), Box::new(apphost));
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
    // session so the menubar tray reflects live host state. Keep `_poller` bound
    // for the daemon's lifetime so its thread is not detached/dropped.
    let _poller = crate::poller::SystemPoller::start();
    core.attach_tray_state(_poller.state());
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

    // While unattached, the loop blocks in `accept()`; a control message can't be
    // seen until a client connects. So `tuiui kill`/`reload` ALSO poke the main
    // socket (a no-op connection) to wake this accept — see `main.rs`. Either way
    // we re-check the control flag on each wake.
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
        let stream = match listener.accept_tick(|| true, || {
            // The 300 ms tick is for pending `--answer` rules ONLY (tsk-4v3kbc
            // review B). The seat watch (tsk-cednkh) keeps its 1 s tick. The
            // deferred apphost replace (tsk-b7wpsh review item 3) keeps a 1 s
            // tick while a replace is pending, so an unattended daemon still
            // replaces an idle old-build server at the first idle moment. With
            // none of these wanting one, `None` polls 1 s and continues without
            // a Tick, exactly the old `accept()` behaviour: an idle daemon with
            // no seats, no answers and no pending replace stays untouched
            // (tuiui-dev 13139, and idle_guard_tests stays green).
            if core.has_pending_answers() {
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
                core.pump_respawns();
                core.pump_auto_answers();
                core.step_seat_watch();
                // tsk-b7wpsh review item 3: the deferred replace also runs
                // unattended. `apphost_replace_pending` gates the tick, so this
                // only does work when another-build server is up; the pump is a
                // no-op otherwise (and after a successful swap the host reports
                // the current build, so the pending state clears).
                if pump_apphost_replace(&mut core) {
                    core.restore_windows_from_host();
                    core.check_apphost_compat();
                }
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
            crate::rebind::AcceptOutcome::Stop => break,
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
            serve_client(&mut core, &mut comp, stream, &ctl, &ctl_queue);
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
    } else {
        crate::dbg_log("daemon: reload — exiting to restart, apphost preserved");
    }
    // On reload we just drop `core` (its RemoteAppHost disconnects); the apphost
    // keeps running so the next frontend can restore the apps.
    Ok(())
}

/// Ensure the apphost process is running and return a connected handle. Spawns
/// `tuiui --apphost` (detached) if its socket is absent, then connects.
/// Connect to the app server, replacing an idle old-build one (tsk-b7wpsh).
/// Returns the app server handle and whether a replacement was performed this
/// startup, so the caller can record the give-up flag (review 13436 item B:
/// also when the first replacement happened in `ensure_apphost()`).
fn ensure_apphost() -> std::io::Result<(crate::apphost::RemoteAppHost, bool)> {
    use crate::protocol::apphost_socket_path;
    let path = apphost_socket_path();
    if UnixStream::connect(&path).is_err() {
        // Prefer the installed per-user service so the *supervised* apphost owns
        // the apps. On macOS that one runs in the GUI login session, which is why
        // Keychain-backed logins (e.g. the Claude Code CLI) work inside it — a
        // detached on-demand apphost we spawn here would not. Only spawn our own
        // when no service is installed, or as a fallback if the service didn't
        // bring its socket up in time.
        // The service only serves the default instance, so any other instance
        // must never start it.
        let used_service = crate::protocol::is_default_instance() && crate::service::ensure_started();
        if !used_service {
            spawn_detached_apphost()?;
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
            let retried = crate::service::ensure_started();
            if !retried || !wait_for_socket(&path) {
                spawn_detached_apphost()?;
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
        // tsk-b7wpsh review 13436 item A: the answer decides what happens next.
        // `Some(true)` (it exited) and `None` (a timeout or a lost reply, which
        // may mean the server exited without answering) both go on to the
        // bring-up; `Some(false)` (busy or refused) keeps the server. Before
        // item A a `None` answer fell through to `Ok(remote)` and returned the
        // dead handle, so apps could not start until a reload. Probe the socket
        // on `None`: if it no longer accepts, the server has exited.
        let answer = remote.request_replace_if_idle(Duration::from_secs(2));
        let exited = match answer {
            Some(true) => true,
            Some(false) => false,
            None => {
                // tsk-b7wpsh review 13573 item 2: decide with OUR OWN connection
                // liveness, not just the path. If our reader loop already saw the
                // server close the connection, the old server is gone (or a new
                // server took this path) and we must reconnect/bring up:
                // `socket_accepts` alone cannot tell, because it probes the path,
                // which a late or supervisor-started server may already have taken.
                if !remote.connection_alive() {
                    crate::dbg_log(
                        "daemon: apphost startup replace: no answer and our connection is closed; \
                         treating the old server as gone and reconnecting / bringing up the current build",
                    );
                    true
                } else if socket_accepts(&path) {
                    false
                } else {
                    crate::dbg_log(
                        "daemon: apphost startup replace: no answer and the socket is gone; \
                         treating the old server as exited and bringing up the current build",
                    );
                    true
                }
            }
        };
        if exited {
            crate::dbg_log("daemon: app server of another build exited while idle; bringing up the current build");
            // The old app server is exiting: wait for its socket to drop so the
            // replacement cannot bind over a live listener, then bring up the
            // current build (service-aware, never leaving two).
            wait_for_socket_gone(&path);
            return connect_after_replacement(&path).map(|r| (r, true));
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

/// Bring up the current build after an idle old-build app server exited, and
/// return a handle to it. Service-aware (tsk-b7wpsh item 5): when a per-user
/// service is installed it owns the app server, so kickstart it through the
/// service instead of spawning a second one, and never spawn when the service
/// already brought a socket up. Only a non-default instance, or a service that
/// did not come up, falls back to a detached spawn.
fn connect_after_replacement(path: &std::path::Path) -> std::io::Result<crate::apphost::RemoteAppHost> {
    let used_service = crate::protocol::is_default_instance() && crate::service::ensure_started();
    if !used_service {
        spawn_detached_apphost()?;
    }
    if !wait_for_socket(path) && used_service {
        spawn_detached_apphost()?;
        wait_for_socket(path);
    }
    crate::apphost::RemoteAppHost::connect(path)
}

/// tsk-b7wpsh item 4: the DEFERRED replace. `ensure_apphost` replaces an idle
/// old-build app server at startup; this covers the case where it was BUSY then
/// (a running app blocked the replace, Settings shows it is on the older
/// version). At the first moment it owns no running app, ask it to exit and
/// bring up the current build, so the end user never has to run `tuiui kill` by
/// hand. Nothing is ever closed: the idle check here is only the daemon's gate;
/// the app server re-decides atomically under its host lock when it gets the
/// request, so an app launched in between is still never closed. Returns true
/// when it replaced the server (the caller re-runs the post-connect steps).
fn pump_apphost_replace(core: &mut SessionCore) -> bool {
    // tsk-b7wpsh review 13573 item 1: the pump acts only while a replace is
    // pending. This is the SAME gate the unattended tick uses, so it also
    // closes the attached loop: after a replacement that leaves the server on
    // another build, `set_apphost` marks the replacement done and the predicate
    // goes false, so neither the tick NOR `serve_client`'s per-pass pump asks
    // again. Before this, only the tick read the flag; the attached pump ran
    // every pass and re-asked about every backoff window (the loop survived
    // whenever a desktop was attached).
    if !core.apphost_replace_pending() {
        return false;
    }
    // tsk-b7wpsh review 13573 item 2: while a bring-up is owed (the old server
    // exited but the current build is not swapped in yet), skip the request and
    // go straight to adoption. If the socket accepts, a server is already there
    // (the supervisor started one, or a late server appeared): connect to it
    // instead of spawning a duplicate. Otherwise bring it up, then connect.
    if core.bring_up_owed() {
        return pump_owed_bringup(core);
    }
    // tsk-b7wpsh review item 7: while a request is in flight (or a replacement
    // failed), do not hammer the host every tick — each unanswered `ReplaceIfIdle`
    // blocks the render loop for its 2 s timeout. Ask again only after the
    // backoff has elapsed.
    if !core.replace_backoff_elapsed() {
        return false;
    }
    // Phase 1a: decide whether to ask, WITHOUT touching the request path yet.
    // Scoped so the apphost borrow ends before the backoff marker is set.
    let should_ask = {
        let host = core.apphost_mut();
        // Another build? A host that reports no build (in-process, or an app
        // server too old to say) is not "another build" the daemon can replace.
        match host.build_version() {
            // Same build as the daemon: nothing to replace.
            Some(b) if b == crate::VERSION => false,
            // Another build: only a server that declares protocol v11+ knows
            // `ReplaceIfIdle`. Fixed floor (tsk-b7wpsh review item 2):
            // `REPLACE_IF_IDLE_PROTO`, not `PROTO_VERSION`, so a future bump
            // cannot make every current server read as "too old" and skip the
            // replace. Busy right now (a running app): close nothing, retry at
            // the next tick; an exited-but-listed app is not running.
            Some(_) => {
                host.proto_version() >= crate::apphost::proto::REPLACE_IF_IDLE_PROTO
                    && !host.list().iter().any(|id| host.is_alive(*id))
            }
            // No build reported: not replaceable.
            None => false,
        }
    };
    if !should_ask {
        return false;
    }
    // Phase 1b: reap finished seats, then ask. tsk-b7wpsh review 13436 item C:
    // reap finished seats before the request, so an app that exited between
    // `step_seat_watch()` / `reap_dead()` and here is handled (and restarted)
    // once; `set_apphost` closes the exit window without `handle_seat_exit`, so
    // a lost reap would strand the seat.
    core.reap_dead();
    // tsk-b7wpsh review 13573 item 1: do NOT mark the attempt here. The
    // replacement is only "done" once a new server is actually swapped in
    // (`set_apphost` records that) or a startup replace returned true; marking
    // before the request would stop a busy answer, a timeout on a live server,
    // or a failed bring-up from ever being retried. Leaving it unset keeps the
    // pending predicate true so the pump retries after the backoff.
    core.note_replace_request();
    let answer = core.apphost_mut().request_replace_if_idle(Duration::from_secs(2));
    let path = crate::protocol::apphost_socket_path();
    let exited = match answer {
        // It exited and asked us to bring up the replacement.
        Some(true) => true,
        // Busy or refused: the server is alive, keep it and retry after the
        // backoff.
        Some(false) => false,
        // No answer (timeout or a lost reply). tsk-b7wpsh review 13573 item 2:
        // decide with OUR OWN connection liveness, not just the path. If our
        // reader loop already saw the server close the connection, the old
        // server is gone (or was replaced by a late server on this path) and we
        // must reconnect/bring up: `socket_accepts` alone cannot tell, because
        // it probes the path, which a late server may already have taken. If our
        // connection is still open, the path accepting means a live server is
        // still there; keep it and retry.
        None => {
            if !core.apphost_connection_alive() {
                crate::dbg_log(
                    "daemon: deferred apphost replace: no answer and our connection is closed; \
                     treating the old server as gone and reconnecting / bringing up the current build",
                );
                true
            } else if socket_accepts(&path) {
                false
            } else {
                crate::dbg_log(
                    "daemon: deferred apphost replace: no answer and the socket is gone; \
                     treating the old server as exited and bringing up the current build",
                );
                true
            }
        }
    };
    if !exited {
        // Not replaced: busy, refused, or a live server that did not exit. Keep
        // the backoff marker so the pump waits before asking again; the tick
        // stays alive while another-build server is up (item 3), so the retry
        // lands.
        return false;
    }
    // Phase 2: it is exiting. Wait for its socket to drop so the replacement
    // cannot bind over a live listener, then bring up the current build (service
    // aware, never leaving two).
    wait_for_socket_gone(&path);
    let replacement = match connect_after_replacement(&path) {
        Ok(r) => r,
        Err(e) => {
            // tsk-b7wpsh review 13573 item 2: the old server has exited, so the
            // bring-up is owed. Mark it owed so later passes skip the request and
            // adopt a server that appears on the socket (instead of re-asking the
            // dead handle and stranding on it). Keep `replace_state` so the tick
            // stays alive, and the backoff spaces the retries out.
            core.note_bring_up_owed();
            // The failed bring-up took longer than the backoff; start it now.
            core.note_replace_request();
            crate::dbg_log(&format!("daemon: deferred apphost replace: replacement failed: {e}; a bring-up is owed, retrying"));
            return false;
        }
    };
    core.set_apphost(Box::new(replacement));
    core.clear_bring_up_owed();
    core.clear_replace_state();
    // tsk-b7wpsh review 13573 item 3: the new server may STILL be another build
    // (the service runs a different binary). Log accordingly: "replaced with the
    // current build" only when the new server reports the current build; otherwise
    // log the kept other build once (as asked in 13436), so the log does not claim
    // a replacement that did not happen.
    let new_build = core.apphost_build_version();
    match new_build.as_deref() {
        Some(b) if b == crate::VERSION => {
            crate::dbg_log("daemon: deferred apphost replace: idle old-build server replaced with the current build");
        }
        Some(b) => {
            crate::dbg_log(&format!(
                "daemon: deferred apphost replace: kept the other build ({b}); Settings shows it is on the older version"
            ));
        }
        None => {
            crate::dbg_log("daemon: deferred apphost replace: the new server reports no build (old apphost); kept it");
        }
    }
    true
}

/// The old app server exited and the first bring-up failed. Retry without
/// holding up the desktop: at most once per backoff, and never wait for a
/// socket here. If one accepts, a server is there (whoever started it), so
/// adopt it. Otherwise start one and look again after the next backoff.
fn pump_owed_bringup(core: &mut SessionCore) -> bool {
    if !core.replace_backoff_elapsed() {
        return false;
    }
    core.note_replace_request();
    let path = crate::protocol::apphost_socket_path();
    if !socket_accepts(&path) {
        // The service first, so its app server owns the apps; every second try
        // directly, in case the service brings nothing up.
        let by_service = core.next_bring_up_try().is_multiple_of(2)
            && crate::protocol::is_default_instance()
            && crate::service::ensure_started();
        if !by_service {
            if let Err(e) = spawn_detached_apphost() {
                crate::dbg_log(&format!("daemon: owed bring-up: cannot start an app server: {e}"));
            }
        }
        return false;
    }
    let replacement = match crate::apphost::RemoteAppHost::connect(&path) {
        Ok(r) => r,
        Err(e) => {
            crate::dbg_log(&format!("daemon: owed bring-up failed: {e}; retrying after the backoff"));
            return false;
        }
    };
    core.set_apphost(Box::new(replacement));
    core.clear_bring_up_owed();
    core.clear_replace_state();
    // tsk-b7wpsh review 13573 item 3: the adopted server may STILL be another
    // build. Log accordingly so the log does not claim a current-build adoption
    // that did not happen.
    let new_build = core.apphost_build_version();
    match new_build.as_deref() {
        Some(b) if b == crate::VERSION => {
            crate::dbg_log(
                "daemon: owed bring-up adopted a current-build apphost; replace state cleared",
            );
        }
        Some(b) => {
            crate::dbg_log(&format!(
                "daemon: owed bring-up kept the other build ({b}); Settings shows it is on the older version"
            ));
        }
        None => {
            crate::dbg_log(
                "daemon: owed bring-up kept a server that reports no build (old apphost)",
            );
        }
    }
    true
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
fn spawn_detached_apphost() -> std::io::Result<()> {
    let exe = crate::own_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(server_argv("--apphost", &socket_dir()))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()?;
    Ok(())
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

/// Serve one attached client until it detaches (socket closes) or asks to detach.
fn serve_client(
    core: &mut SessionCore,
    comp: &mut Compositor,
    stream: UnixStream,
    ctl: &Arc<AtomicU8>,
    ctl_queue: &CtlQueue,
) {
    let Ok(reader_stream) = stream.try_clone() else { return };
    let mut writer = stream;

    // Read client messages on a thread; the main loop drains them and ticks.
    let (tx, rx) = mpsc::channel::<ClientMsg>();
    std::thread::spawn(move || {
        let mut r = BufReader::new(reader_stream);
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
                    }
                }
            }
        }
    });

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

    loop {
        // Apply all pending input.
        loop {
            match rx.try_recv() {
                Ok(ClientMsg::Resize { w, h }) => {
                    comp.resize(w, h);
                    core.apply(ClientMsg::Resize { w, h });
                    clear_pending = true;
                    // The client's wipe frees transmitted image data; re-send it.
                    sent_image_ids.clear();
                }
                Ok(msg) => core.apply(msg),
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

        // The seat restart watch runs before `reap_dead`, so a seat's exit is
        // handled once and the relaunch happens even if the dead window is
        // reaped this same tick (tsk-cednkh, rule 2).
        core.step_seat_watch();
        core.reap_dead();
        // tsk-b7wpsh item 4: deferred replace. If the app server is on another
        // build and is now idle (it was busy when the daemon connected), replace
        // it with the current build at this first idle moment; nothing is closed.
        if pump_apphost_replace(core) {
            core.restore_windows_from_host();
            core.check_apphost_compat();
        }
        core.pump_app_events();
        core.sync_app_titles();
        core.refresh_app_graphics();
        core.sync_app_meta();
        core.pump_thumbnails();
        core.refresh_activity();
        core.poll_desktop_dir();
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
        let mut buf = serde_json::to_vec(&FrameMsg {
            changes,
            cursor: frame.cursor,
            flags,
            images: frame.images.clone(),
            image_data,
            clear: clear_pending,
            switch_to: core.switch_spec(),
            clipboard: core.take_clipboard(),
        })
            .unwrap_or_default();
        buf.push(b'\n');
        if writer.write_all(&buf).is_err() {
            return; // client gone
        }
        comp.commit();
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
        std::thread::sleep(Duration::from_millis(16));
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
            core.apply(ClientMsg::Shutdown);
            true
        }
        CTL_RELOAD => {
            core.apply(ClientMsg::Reload);
            true
        }
        _ => false,
    }
}

/// Accept control connections for the daemon's lifetime, flipping the shared flag
/// on `Shutdown` / `Reload`. Each connection is one short-lived message from the
/// `tuiui kill` / `tuiui reload` CLI.
fn serve_control(listener: &RebindListener, ctl: Arc<AtomicU8>, queue: CtlQueue, attached: Arc<AtomicBool>) {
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
                Ok(ClientMsg::Shutdown) => ctl.store(CTL_SHUTDOWN, Ordering::SeqCst),
                Ok(ClientMsg::Reload) => ctl.store(CTL_RELOAD, Ordering::SeqCst),
                // Any other message (e.g. `tuiui launch/tile/theme/msg` from the
                // CLI or the desktop assistant) queues for the render loop.
                Ok(msg) => {
                    crate::dbg_log(&format!("ctl: queued {msg:?}"));
                    queue.lock().unwrap_or_else(|e| e.into_inner()).push(msg);
                }
                Err(_) => {}
            }
        }
    }
}
