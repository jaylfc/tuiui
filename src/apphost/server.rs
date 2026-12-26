//! The apphost process: owns the live apps behind a socket, pushing per-app
//! frames and accepting commands from its frontends. Started as `tuiui --apphost`
//! (normally spawned automatically by the frontend daemon). The apps it owns
//! survive a frontend restart because this process keeps running.
//!
//! Since protocol v3 it serves **several frontends at once** — the desktop
//! daemon plus any number of short-lived `tuiui ps` / `tuiui kill-app`
//! connections and `tuiui view` viewers — each on its own thread with its own
//! change state, all sharing one [`LocalAppHost`] behind a mutex. Before v3 a
//! second connection queued behind the attached daemon forever (so `tuiui ps`
//! hung while a desktop was attached).

use crate::apphost::proto::{recv_capped, send, AppListEntry, HostEvt, HostReq, ImgBlob, InputOutcome, RosterEntry, MAX_READ_LINES};
use crate::apphost::rows::Rows;
use crate::apphost::{AppHost, AppId, LocalAppHost};
use crate::protocol::{apphost_socket_path, socket_dir};
use crate::rebind::RebindListener;
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read};
use std::os::fd::IntoRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The least time from one look at the apps to the next. An app that floods its
/// screen is shown about 60 times a second.
pub(crate) const PACE: Duration = Duration::from_millis(16);

/// How long the apps must have been silent before a look: an app often draws its
/// screen in several writes, and a look between them would show a torn picture.
#[derive(Clone, Copy)]
pub(crate) struct Settle {
    /// After little output, such as the echo of a key.
    pub little: Duration,
    /// After more than [`MUCH`] bytes: a screen being drawn. An editor takes
    /// several milliseconds between two parts of a large one.
    pub much: Duration,
    /// The longest wait after the first change, for an app that never pauses.
    pub most: Duration,
}

pub(crate) const SETTLE: Settle = Settle { little: Duration::from_millis(2), much: Duration::from_millis(8), most: PACE };
const MUCH: usize = 1024;

impl Settle {
    /// When to look after changes from `first` to `last` with `output` bytes.
    fn look_at(self, first: Instant, last: Instant, output: usize, last_look: Option<Instant>) -> Instant {
        let silence = if output > MUCH { self.much } else { self.little };
        let quiet = (last + silence).min(first + self.most);
        last_look.map_or(quiet, |at| quiet.max(at + PACE))
    }
}

/// The app table every frontend connection shares.
pub type SharedHost = Arc<Mutex<LocalAppHost>>;

/// Lock the shared host, recovering a poisoned lock (one panicking connection
/// thread must not wedge every other frontend — or the apps — forever).
fn lock(local: &Mutex<LocalAppHost>) -> MutexGuard<'_, LocalAppHost> {
    local.lock().unwrap_or_else(|e| e.into_inner())
}

/// Request tsk-b7wpsh: the daemon asks an app server of another build to exit
/// when it owns no running app. The caller (`serve_frontend`) writes the reply
/// on the requesting connection; when `replaced` is true the app server sets
/// the shared shutdown flag so `run()` exits and the daemon brings up the
/// replacement. This is the ONE place the idle decision is made, and it runs
/// under the same host lock every `Spawn` takes, so an app launched at that
/// exact moment is never closed: a `Spawn` that lands before the check makes
/// `any_alive` true (the replace is refused); a `Spawn` after the appserver
/// exited reaches the replacement appserver.
fn replace_if_idle(local: &Mutex<LocalAppHost>, shutdown: &AtomicBool, req_id: u64) -> HostEvt {
    // Hold the lock across the check AND the shutdown-flag write, so the flag
    // is set before the lock is released and a concurrent `Spawn` cannot slip
    // in between the check and the exit.
    let mut host = lock(local);
    if host.any_alive() {
        // Still owns a running app: stay up. (An exited-but-listed app does
        // not count as running; the daemon reaps those windows anyway.)
        return HostEvt::ReplaceResult {
            req_id,
            replaced: false,
            reason: Some("running app".into()),
        };
    }
    crate::dbg_log(&format!("apphost: ReplaceIfIdle {req_id}: idle, exiting for the replacement"));
    shutdown.store(true, Ordering::SeqCst);
    host.wakers().wake_all();
    HostEvt::ReplaceResult { req_id, replaced: true, reason: None }
}

/// Write end of a socket pair. The SIGUSR1 handler writes one byte here.
/// -1 until this process is the one that goes on to serve.
static USR1_FD: AtomicI32 = AtomicI32::new(-1);

/// Note SIGUSR1. A handler may only call async-signal-safe functions, so it
/// does not log: `dbg_log` allocates and locks. One byte wakes `apphost-usr1`,
/// which writes the line. errno is restored so the interrupted call keeps its
/// own error.
extern "C" fn on_sigusr1(_: libc::c_int) {
    let fd = USR1_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    // SAFETY: the write end stays open and nonblocking for the life of this
    // process. One byte, then errno is put back.
    unsafe {
        let slot = errno_slot();
        let saved = if slot.is_null() { 0 } else { *slot };
        let byte = [1u8];
        libc::write(fd, byte.as_ptr().cast::<libc::c_void>(), 1);
        if !slot.is_null() {
            *slot = saved;
        }
    }
}

/// Null on a system whose errno cell we do not know: it is not restored there.
fn errno_slot() -> *mut libc::c_int {
    // SAFETY: the C errno cell for this thread.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::__errno_location()
    }
    #[cfg(target_os = "macos")]
    unsafe {
        libc::__error()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    std::ptr::null_mut()
}

/// One log line per read, so a flood of signals is a few lines. Blocks in
/// `read`: an idle app server spends nothing on this.
fn log_sigusr1(mut reader: UnixStream) {
    let mut buf = [0u8; 64];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return,
            Ok(_) => crate::dbg_log("apphost: SIGUSR1 received, ignored"),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
}

/// Catch SIGUSR1 and note it. Only the process that goes on to serve, and
/// before the listener is bound.
///
/// Not `SIG_IGN`, and the signal is not blocked: an app would inherit either,
/// and a program that uses SIGUSR1 itself would stop working. A handler is
/// put back to the default by exec, on its own.
fn catch_sigusr1() {
    if let Ok((reader, writer)) = UnixStream::pair() {
        if writer.set_nonblocking(true).is_ok() {
            // The handler has only the number. The write end stays open for
            // the life of the process; closing it would end the reader.
            USR1_FD.store(writer.into_raw_fd(), Ordering::Relaxed);
            if let Err(e) = std::thread::Builder::new().name("apphost-usr1".into()).spawn(move || log_sigusr1(reader)) {
                crate::dbg_log(&format!("apphost: SIGUSR1 will not be noted: {e}"));
            }
        } else {
            crate::dbg_log("apphost: SIGUSR1 will not be noted: the write end could not be set nonblocking");
        }
    } else {
        crate::dbg_log("apphost: SIGUSR1 will not be noted: no socket pair");
    }
    // SAFETY: a zeroed `sigaction` is the empty mask and the default handler,
    // then replaced below. The handler writes one byte and restores errno.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_sigusr1 as *const () as libc::sighandler_t;
    // `SA_RESTART` so a blocking read is tried again. Not `signal()`, which is
    // not reliable here. `poll` and a read with a time limit still return
    // `Interrupted`; those callers try again and do not close the connection.
    action.sa_flags = libc::SA_RESTART;
    let installed = unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut())
    };
    if installed != 0 {
        crate::dbg_log(&format!("apphost: could not catch SIGUSR1: {}", std::io::Error::last_os_error()));
    }
}

/// Run the apphost event loop until a frontend sends `Shutdown`.
pub fn run() -> std::io::Result<()> {
    let path = apphost_socket_path();
    // If another apphost is already listening (e.g. the service started it, or the
    // daemon spawned it), exit cleanly rather than rebinding the socket. Combined
    // with "restart on failure only", a redundant service start won't loop.
    let another_runs = || {
        let runs = UnixStream::connect(&path).is_ok();
        if runs {
            crate::dbg_log("apphost: another instance already running; exiting");
        }
        runs
    };
    if another_runs() {
        return Ok(());
    }
    let dir = socket_dir();
    if let Err(e) = crate::protocol::ensure_private_dir(&dir) {
        crate::dbg_log(&format!("apphost: refusing socket dir: {e}"));
        return Err(e);
    }
    // Ask again: without permission on the directory the first try cannot see a
    // live server, and binding would take its socket (and hide its apps).
    if another_runs() {
        return Ok(());
    }
    catch_sigusr1();
    let listener = RebindListener::bind(&path, "apphost")?;
    listener.watch();
    crate::dbg_log("apphost: listening");

    let local: SharedHost = Arc::new(Mutex::new(LocalAppHost::new()));
    serve(&listener, &local);

    // Full shutdown: kill every app, then remove the socket.
    {
        let mut host = lock(&local);
        for id in host.list() {
            host.kill(id);
        }
    }
    listener.close();
    crate::dbg_log("apphost: shut down");
    Ok(())
}

/// Accept frontends on `listener` until one sends `Shutdown`, serving each on
/// its own thread. Returns once shut down; the caller kills the apps.
pub fn serve(listener: &RebindListener, local: &SharedHost) {
    let shutdown = Arc::new(AtomicBool::new(false));
    while let Some(stream) = listener.accept(|| !shutdown.load(Ordering::SeqCst)) {
        if shutdown.load(Ordering::SeqCst) {
            break; // woken by the thread that saw Shutdown
        }
        if !crate::peercred::check_or_log(&stream, "apphost") {
            continue;
        }
        let local = Arc::clone(local);
        let flag = Arc::clone(&shutdown);
        let wake_path = listener.path().to_path_buf();
        std::thread::spawn(move || {
            let dir = wake_path.parent().unwrap_or(std::path::Path::new("."));
            let only_asked = serve_frontend(&local, stream, &flag, dir);
            if flag.load(Ordering::SeqCst) {
                // Unblock the accept loop so it sees the flag and exits.
                let _ = UnixStream::connect(&wake_path);
            } else if !only_asked {
                crate::dbg_log("apphost: frontend detached; apps stay alive");
            }
        });
    }
}

/// Per-connection change tracking. Fresh for every connection, so a frontend
/// always gets full grids on (re)connect.
#[derive(Default)]
struct ConnState {
    /// The app's change stamp at the last look; the same one again means that
    /// nothing below can differ, so the screen is not even copied.
    last_stamp: HashMap<AppId, u64>,
    last_grid: HashMap<AppId, crate::buffer::CellBuffer>,
    /// Pictures sent as rows, for each app; `None` until it asked for them.
    rows_sent: Option<HashMap<AppId, u64>>,
    last_placements: HashMap<AppId, Vec<crate::kittygfx::Placement>>,
    last_mouse: HashMap<AppId, crate::mouse::AppMouse>,
    last_paste: HashMap<AppId, bool>,
    last_offset: HashMap<AppId, u32>,
    last_title: HashMap<AppId, Option<String>>,
    last_cursor: HashMap<AppId, Option<(u16, u16)>>,
    sent_images: HashMap<AppId, HashSet<u32>>,
    /// Bell total / clipboard sequence already forwarded on THIS connection.
    bells_seen: HashMap<AppId, u64>,
    clip_seen: HashMap<AppId, u64>,
    /// Respawn count already forwarded on THIS connection (tsk-cwqmjh item 1).
    /// When the host's respawn total for an app rises above this, the connection
    /// is told with a `Respawned { req_id: 0, .. }` broadcast BEFORE the app's
    /// next frame, so a frontend that did not ask for the respawn still learns
    /// the run changed. Seeded at the roster total, so a late connection does
    /// not get a stale `Respawned` for a run it already joined.
    respawn_seen: HashMap<AppId, u64>,
    /// Apps this connection has been streaming (so it can be told `Gone` even
    /// when another connection's thread reaped the app first).
    known: HashSet<AppId>,
    /// Apps that did not get text this connection sent, with the respawn count
    /// at that time (a new program never saw the text). See [`input`].
    text_lost: HashMap<AppId, u64>,
    /// `Some` once the frontend sent `Watch`: only these apps get frames, and
    /// the connection is a viewer (never takes bells / clipboard stores).
    watch: Option<HashSet<u64>>,
}

impl ConnState {
    fn forget(&mut self, id: AppId) {
        self.last_stamp.remove(&id);
        self.last_grid.remove(&id);
        self.last_placements.remove(&id);
        self.last_mouse.remove(&id);
        self.last_paste.remove(&id);
        self.last_offset.remove(&id);
        self.last_title.remove(&id);
        self.last_cursor.remove(&id);
        self.sent_images.remove(&id);
        self.bells_seen.remove(&id);
        self.clip_seen.remove(&id);
        self.respawn_seen.remove(&id);
        self.known.remove(&id);
        self.text_lost.remove(&id);
        if let Some(sent) = &mut self.rows_sent {
            sent.remove(&id);
        }
    }

    /// The next picture of this app is a full one. Bells, clipboard stores and
    /// respawns stay told, or they would all come a second time.
    fn picture_again(&mut self, id: AppId) {
        self.last_stamp.remove(&id);
        self.last_grid.remove(&id);
    }

    fn watches(&self, id: AppId) -> bool {
        self.watch.as_ref().map(|w| w.contains(&id.0)).unwrap_or(true)
    }
}

/// Serve a single connected frontend until it disconnects or any frontend
/// requests `Shutdown` (which sets `shutdown`). Returns whether it was a
/// command that asked for no app's screen, such as `tuiui ps`: `ps --watch`
/// connects every second, too often for a line in the log each time.
///
/// `dir` is where the note about a confirmed stop is ([`crate::stopnote`]).
fn serve_frontend(local: &Mutex<LocalAppHost>, stream: UnixStream, shutdown: &AtomicBool, dir: &std::path::Path) -> bool {
    let Ok(reader_stream) = stream.try_clone() else { return false };
    let mut writer = stream;

    // Registered before the roster is made, so that no change falls between.
    let (waiter, look_anyway, settle) = {
        let host = lock(local);
        (host.wakers().register(), host.look_anyway, host.settle)
    };

    // Frontend → channel on a reader thread.
    let (tx, rx) = mpsc::channel::<HostReq>();
    let me = std::thread::current();
    std::thread::spawn(move || {
        let mut r = BufReader::new(reader_stream);
        loop {
            match recv_capped::<HostReq, _>(&mut r, crate::protocol::MAX_HOST_LINE) {
                Ok(Some(req)) => {
                    if tx.send(req).is_err() {
                        break;
                    }
                    me.unpark();
                }
                // `SA_RESTART` does not cover `poll` or a read with a time limit.
                // A signal then ends the read with `Interrupted`. Try again: that
                // is not the desktop hanging up.
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(None) | Err(_) => break,
            }
        }
        // Hang up first, so that the woken thread sees it.
        drop(tx);
        me.unpark();
    });

    let mut st = ConnState::default();
    // Roster so the frontend can rebuild its windows. Bells/clipboard stores
    // that predate this connection were already delivered (or are stale), so
    // start this connection's counters at the current totals.
    let roster = {
        let host = lock(local);
        let apps = host
            .list()
            .into_iter()
            .map(|id| {
                st.bells_seen.insert(id, host.bell_total(id));
                st.clip_seen.insert(id, host.clipboard_latest(id).0);
                // Seed the respawn watermark at the CURRENT total (tsk-cwqmjh
                // item 1): this connection joined a run that may already have
                // respawned, so it must not get a stale `Respawned` for a run it
                // is already part of. Only a LATER rise is broadcast.
                st.respawn_seen.insert(id, host.respawn_total(id));
                RosterEntry { app: id.0, meta: host.meta(id).unwrap_or_default(), pid: host.pid(id) }
            })
            .collect();
        HostEvt::Roster { apps, proto: crate::apphost::proto::PROTO_VERSION, build: Some(crate::VERSION.to_string()) }
    };
    // Best-effort: a short-lived connection (e.g. `tuiui kill` sending Shutdown)
    // may close before we finish writing the roster. Don't abandon the
    // connection on that — we still want to read any pending command (Shutdown).
    let _ = send(&mut writer, &roster);
    // Once a write fails the peer has closed (a CLI that sent its request and
    // exited). Keep APPLYING what it already sent, such as an `Input` queued
    // behind frames we were streaming, and stop writing.
    let mut peer_gone = false;
    // When to look at the apps: after a change, and without one at `fallback`.
    let mut first_change: Option<Instant> = None;
    let mut fallback = Instant::now() + look_anyway;
    let mut last_look: Option<Instant> = None;

    loop {
        if shutdown.load(Ordering::SeqCst) {
            if let Some(watch) = &st.watch {
                let mut host = lock(local);
                for app in watch {
                    host.remove_viewer(AppId(*app));
                }
            }
            return false;
        }
        // Drain commands. Each one holds the host lock only while it runs;
        // replies are written after the lock is released, so a slow peer can
        // only ever stall its own thread.
        loop {
            let req = match rx.try_recv() {
                Ok(req) => req,
                Err(mpsc::TryRecvError::Empty) => break,
                // Frontend gone.
                Err(mpsc::TryRecvError::Disconnected) => {
                    if let Some(watch) = &st.watch {
                        let mut host = lock(local);
                        for app in watch {
                            host.remove_viewer(AppId(*app));
                        }
                    }
                    return st.watch.is_some_and(|w| w.is_empty());
                }
            };
            let reply = match req {
                HostReq::Shutdown if !crate::stopnote::allows_me(dir) => {
                    crate::dbg_log(&format!("apphost: {}", crate::stopnote::refused(&writer)));
                    None
                }
                HostReq::Shutdown => {
                    if let Some(watch) = &st.watch {
                        let mut host = lock(local);
                        for app in watch {
                            host.remove_viewer(AppId(*app));
                        }
                    }
                    shutdown.store(true, Ordering::SeqCst);
                    lock(local).wakers().wake_all();
                    return false;
                }
                // tsk-b7wpsh: the daemon asks this app server to exit when it
                // owns no running app (it runs another build). The decision is
                // atomic under the host lock; when it exits, the reply is best
                // effort (the daemon also probes the socket, so a lost reply
                // cannot strand it).
                HostReq::ReplaceIfIdle { req_id } => {
                    let evt = replace_if_idle(local, shutdown, req_id);
                    let replaced = matches!(evt, HostEvt::ReplaceResult { replaced: true, .. });
                    let _ = send(&mut writer, &evt);
                    if replaced {
                        // Exiting: no more frames to stream on this connection.
                        if let Some(watch) = &st.watch {
                            let mut host = lock(local);
                            for app in watch {
                                host.remove_viewer(AppId(*app));
                            }
                        }
                        return false;
                    }
                    None
                }
                HostReq::Watch { apps } => {
                    let new_set: HashSet<u64> = apps.into_iter().collect();
                    // This connection stops watching its previous set (if any).
                    if let Some(old) = st.watch.take() {
                        let mut host = lock(local);
                        for app in old {
                            host.remove_viewer(AppId(app));
                        }
                    }
                    st.watch = Some(new_set.clone());
                    // This connection now watches the new set.
                    let mut host = lock(local);
                    for app in &new_set {
                        host.add_viewer(AppId(*app));
                    }
                    drop(host);
                    // Stop tracking apps that are now filtered out.
                    let drop: Vec<AppId> = st.known.iter().copied().filter(|id| !st.watches(*id)).collect();
                    for id in drop {
                        st.forget(id);
                    }
                    // The apps it asks for now are owed a picture.
                    waiter.set(0);
                    None
                }
                HostReq::Pictures { again } => {
                    if st.rows_sent.is_none() {
                        st.rows_sent = Some(HashMap::new());
                        st.last_stamp.clear();
                        st.last_grid.clear();
                    }
                    for app in again {
                        st.picture_again(AppId(app));
                    }
                    waiter.set(0);
                    None
                }
                HostReq::Input { app, bytes, req_id } => input(&mut lock(local), &mut st, AppId(app), &bytes, req_id),
                other => {
                    // tsk-b7wpsh review item 5: `replace_if_idle` sets the
                    // shutdown flag under the host lock on ITS connection, but
                    // this is a DIFFERENT connection that may take the lock right
                    // after. Re-check the flag under THIS lock acquisition, so a
                    // Spawn/Respawn that lands after the idle decision is refused
                    // instead of applied (run() would then kill it and the launch
                    // is lost). A Spawn that lands BEFORE the decision makes
                    // any_alive true, so replace_if_idle refuses instead; the two
                    // cases together mean a launch racing the replace is never
                    // silently closed. The check and the apply share one lock
                    // acquisition, so it cannot slip in between them.
                    let mut host = lock(local);
                    if shutdown.load(Ordering::SeqCst) {
                        match other {
                            HostReq::Spawn { req_id, .. } | HostReq::Respawn { req_id, .. } => Some(HostEvt::SpawnFailed {
                                req_id,
                                error: "the app server is being replaced after an update; try again in a moment".to_string(),
                            }),
                            _ => handle_req(&mut host, other),
                        }
                    } else {
                        handle_req(&mut host, other)
                    }
                }
            };
            if let Some(evt) = reply {
                if !peer_gone && send(&mut writer, &evt).is_err() {
                    peer_gone = true;
                }
            }
        }

        if peer_gone {
            // Only what it sent before is left to do; its reader thread wakes us.
            std::thread::park_timeout(look_anyway);
            continue;
        }

        let now = Instant::now();
        if first_change.is_none() && waiter.is_set() {
            first_change = Some(now);
        }
        // Later with every further change, so asked again after each sleep.
        let due = first_change.map(|first| settle.look_at(first, waiter.last_change(), waiter.output(), last_look));
        if due.is_some_and(|at| at <= now) || fallback <= now {
            first_change = None;
            waiter.clear();
            let out = {
                let mut host = lock(local);
                #[cfg(test)]
                {
                    host.looks += 1;
                }
                collect_frames(&mut host, &mut st)
            };
            for evt in &out {
                if send(&mut writer, evt).is_err() {
                    peer_gone = true;
                    break;
                }
            }
            let done = Instant::now();
            last_look = Some(done);
            fallback = done + look_anyway;
            continue;
        }
        let until = due.map_or(fallback, |at| at.min(fallback));
        std::thread::park_timeout(until - now);
    }
}

/// Pass input on to an app and answer its sender (see `HostEvt::InputDone`).
///
/// When text was dropped, the Enter that follows it would submit whatever the
/// app had before, so the next Enter from the same connection is held back once.
/// Longer text that does arrive lifts that: the Enter then belongs to it.
fn input(host: &mut LocalAppHost, st: &mut ConnState, id: AppId, bytes: &[u8], req_id: u64) -> Option<HostEvt> {
    let run = host.respawn_total(id);
    let enter = bytes == b"\r";
    let outcome = if enter && host.is_alive(id) && st.text_lost.remove(&id) == Some(run) {
        InputOutcome::EnterHeld
    } else {
        let outcome = host.try_input(id, bytes);
        let mouse = bytes.starts_with(b"\x1b[<") || bytes.starts_with(b"\x1b[M");
        // Other escape sequences are keys such as an arrow, not text.
        let text = bytes.len() > 1 && (bytes[0] != 0x1b || bytes.starts_with(b"\x1b[200~"));
        if outcome == InputOutcome::Full && !enter && !mouse {
            st.text_lost.insert(id, run);
        } else if outcome == InputOutcome::Queued && text {
            st.text_lost.remove(&id);
        }
        outcome
    };
    let lost = matches!(outcome, InputOutcome::Full | InputOutcome::EnterHeld);
    (req_id != 0 || lost).then_some(HostEvt::InputDone { req_id, app: id.0, outcome })
}

/// Apply one (non-Shutdown/Watch) request to the host; returns the reply, if any.
fn handle_req(host: &mut LocalAppHost, req: HostReq) -> Option<HostEvt> {
    match req {
        HostReq::Spawn { req_id, cmd, args, cwd, cols, rows, env, tmux } => {
            let cwd_path = cwd.as_deref().map(std::path::Path::new);
            Some(match host.spawn(&cmd, &args, cwd_path, cols, rows, Some(env), tmux) {
                Ok(id) => HostEvt::Spawned { req_id, app: id.0, pid: host.pid(id) },
                Err(e) => HostEvt::SpawnFailed { req_id, error: e.to_string() },
            })
        }
        HostReq::Resize { app, cols, rows } => {
            host.resize(AppId(app), cols, rows);
            None
        }
        HostReq::Scroll { app, lines } => {
            host.scroll(AppId(app), lines);
            None
        }
        HostReq::SetMeta { app, meta } => {
            host.set_meta(AppId(app), meta);
            None
        }
        HostReq::Kill { app } => {
            host.kill(AppId(app));
            None
        }
        HostReq::Respawn { req_id, app, cmd, args, cwd, env, tmux } => {
            let cwd_path = cwd.as_deref().map(std::path::Path::new);
            Some(match host.respawn(AppId(app), cmd.as_deref(), args.as_deref(), cwd_path, Some(env), tmux) {
                Ok(pid) => HostEvt::Respawned { req_id, app, pid },
                Err(e) => HostEvt::SpawnFailed { req_id, error: e.to_string() },
            })
        }
        HostReq::ReadText { req_id, app, from, count } => {
            let count = count.min(MAX_READ_LINES);
            let (lines, total) = host.read_text(AppId(app), from, count).unwrap_or_default();
            Some(HostEvt::Text { req_id, app, lines, total })
        }
        HostReq::ReadCells { req_id, app, from, count } => {
            let count = count.min(MAX_READ_LINES);
            let (lines, total, screen_top) = host.read_cells(AppId(app), from, count).unwrap_or((vec![], 0, 0));
            Some(HostEvt::Cells { req_id, app, total, screen_top, rows: lines })
        }
        HostReq::ListApps => Some(HostEvt::AppList { apps: list_apps(host) }),
        // Handled by the caller (they touch connection / process state).
        HostReq::Shutdown | HostReq::Watch { .. } | HostReq::Pictures { .. } | HostReq::Input { .. } => None,
        // Handled by the caller: it decides under the host lock whether to exit
        // (tsk-b7wpsh), which this generic path cannot do.
        HostReq::ReplaceIfIdle { .. } => None,
    }
}

/// One `AppListEntry` per hosted app (the `ListApps` reply).
fn list_apps(host: &mut LocalAppHost) -> Vec<AppListEntry> {
    let now = std::time::Instant::now();
    let mut apps = Vec::new();
    for id in host.list() {
        let (cmd, args) = host
            .launch_cmd(id)
            .map(|(c, a)| (c.to_string(), a.to_vec()))
            .unwrap_or_else(|| (String::new(), Vec::new()));
        let (cols, rows) = host.dims(id).unwrap_or((0, 0));
        let age_secs = host.spawn_time(id).map(|t| now.duration_since(t).as_secs()).unwrap_or(0);
        apps.push(AppListEntry {
            app: id.0,
            cmd,
            args,
            pid: host.pid(id),
            cols,
            rows,
            age_secs,
            alive: host.is_alive(id),
            meta: host.meta(id).unwrap_or_default(),
            title: AppHost::title(host, id),
            cwd: host.cwd(id).map(str::to_string),
            viewers: host.viewer_count(id),
        });
    }
    apps.sort_by_key(|a| a.app);
    apps
}

/// Build this connection's outgoing events for one tick: `Gone` for apps that
/// exited (or that another connection already reaped), and a `Frame` for
/// every watched app whose grid / placements / mouse mode / title / cursor
/// changed or that has new images, bells or a clipboard store.
fn collect_frames(host: &mut LocalAppHost, st: &mut ConnState) -> Vec<HostEvt> {
    let mut out = Vec::new();
    let ids: Vec<AppId> = host.list();
    let live: HashSet<AppId> = ids.iter().copied().collect();
    let vanished: Vec<AppId> = st.known.iter().copied().filter(|id| !live.contains(id)).collect();
    for id in vanished {
        // Another connection reaped this app already (it is gone from `list()`);
        // its code is in the host's bounded exit memory, if it exited by itself.
        out.push(HostEvt::Gone { app: id.0, exit: host.remembered_exit(id) });
        st.forget(id);
    }
    for id in ids {
        if !host.is_alive(id) {
            // `is_alive` is the reap point: it captured the child's exit code
            // the first time it was seen dead. `remove` moves that code into the
            // host's bounded exit memory, so read it back from there.
            host.remove(id);
            out.push(HostEvt::Gone { app: id.0, exit: host.remembered_exit(id) });
            st.forget(id);
            continue;
        }
        if !st.watches(id) {
            continue;
        }
        st.known.insert(id);
        // Respawned broadcast (tsk-cwqmjh item 1): if the host's respawn total
        // for this app rose since this connection last saw it, tell the
        // connection BEFORE the app's next frame, so a frontend that did not ask
        // for the respawn still learns the run changed. `req_id: 0` marks an
        // unsolicited broadcast (a request's req_id is never 0). Sent to viewers
        // too (it is not a bell / clipboard store), then the watermark advances.
        let respawn_total = host.respawn_total(id);
        let seen_respawn = st.respawn_seen.entry(id).or_insert(0);
        if respawn_total > *seen_respawn {
            out.push(HostEvt::Respawned { req_id: 0, app: id.0, pid: host.pid(id) });
            *seen_respawn = respawn_total;
        }
        // Read before the copy: a change meanwhile is then seen next time.
        let stamp = host.change_stamp(id);
        if stamp.is_some() && st.last_stamp.get(&id).copied() == stamp {
            continue;
        }
        let Some(grid) = host.snapshot(id) else { continue };
        st.last_stamp.extend(stamp.map(|s| (id, s)));
        let placements = host.placements(id);
        let mouse = host.mouse_mode(id);
        let bracketed_paste = host.bracketed_paste(id);
        let scroll_offset = host.scroll_offset(id);
        let title = AppHost::title(host, id);
        let cursor = host.cursor(id);

        // New image blobs (not yet sent to this frontend).
        let seen = st.sent_images.entry(id).or_default();
        let mut images = Vec::new();
        for pl in &placements {
            if !seen.contains(&pl.image_id) {
                if let Some(png) = host.image_png(id, pl.image_id) {
                    images.push(ImgBlob { image_id: pl.image_id, png_b64: crate::kitty::b64(&png) });
                    seen.insert(pl.image_id);
                }
            }
        }

        // Bells / clipboard: per-connection deltas over the host's monotonic
        // counters. Viewers never take them (the desktop owns notifications).
        let viewer = st.watch.is_some();
        let total = host.bell_total(id);
        let seen_bells = st.bells_seen.entry(id).or_insert(0);
        let bells = if viewer { 0 } else { total.saturating_sub(*seen_bells).min(u32::MAX as u64) as u32 };
        *seen_bells = total;
        let (seq, text) = host.clipboard_latest(id);
        let seen_clip = st.clip_seen.entry(id).or_insert(0);
        let clip = if !viewer && seq > *seen_clip { text } else { None };
        *seen_clip = seq;

        let changed = st.last_grid.get(&id) != Some(&grid)
            || st.last_placements.get(&id) != Some(&placements)
            || st.last_mouse.get(&id) != Some(&mouse)
            || st.last_paste.get(&id) != Some(&bracketed_paste)
            || st.last_offset.get(&id) != Some(&scroll_offset)
            || st.last_title.get(&id) != Some(&title)
            || st.last_cursor.get(&id) != Some(&cursor);
        if changed || !images.is_empty() || bells > 0 || clip.is_some() {
            let (grid_now, rows) = match &mut st.rows_sent {
                None => (grid.clone(), None),
                Some(sent) => {
                    let seq = sent.entry(id).or_insert(0);
                    *seq += 1;
                    (Default::default(), Some(Rows::between(st.last_grid.get(&id), &grid, *seq)))
                }
            };
            out.push(HostEvt::Frame {
                app: id.0,
                grid: grid_now,
                placements: placements.clone(),
                images,
                alive: true,
                mouse,
                bells,
                clip,
                title: title.clone(),
                cursor,
                bracketed_paste,
                scroll_offset,
                rows,
            });
            st.last_grid.insert(id, grid);
            st.last_placements.insert(id, placements);
            st.last_mouse.insert(id, mouse);
            st.last_paste.insert(id, bracketed_paste);
            st.last_offset.insert(id, scroll_offset);
            st.last_title.insert(id, title);
            st.last_cursor.insert(id, cursor);
        }
    }
    out
}

/// Test-only re-export of the per-frontend serve loop (used by remote.rs's
/// loopback tests). Not part of the public API.
#[doc(hidden)]
pub fn server_serve_for_test(local: &SharedHost, stream: UnixStream, shutdown: &AtomicBool) {
    let path = stream.local_addr().ok().and_then(|a| a.as_pathname().map(std::path::Path::to_path_buf)).unwrap_or_default();
    serve_frontend(local, stream, shutdown, path.parent().unwrap_or(&path));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One app of 20x5 cells and one connection that has its picture already.
    struct One {
        host: LocalAppHost,
        st: ConnState,
        id: AppId,
    }

    impl One {
        /// Runs `script`, which prints `ready` when it is done with its start.
        fn new(script: &str) -> One {
            let mut host = LocalAppHost::new();
            let id = host.spawn("sh", &["-c".into(), script.into()], None, 20, 5, None, None).unwrap();
            let mut one = One { host, st: ConnState::default(), id };
            one.frame_with("the start", |f| text(f).contains("ready"));
            one.settle();
            one
        }

        /// Ticks until a frame fits, or fails after 5 s.
        fn frame_with(&mut self, what: &str, fits: impl Fn(&HostEvt) -> bool) -> HostEvt {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(f) = collect_frames(&mut self.host, &mut self.st).into_iter().find(|e| fits(e)) {
                    return f;
                }
                assert!(Instant::now() < deadline, "{what}: no frame shows it");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        /// Ticks until nothing came for a while.
        fn settle(&mut self) {
            let mut quiet = Instant::now();
            while quiet.elapsed() < Duration::from_millis(150) {
                if !collect_frames(&mut self.host, &mut self.st).is_empty() {
                    quiet = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn input(&mut self, line: &str) {
            assert_eq!(self.host.try_input(self.id, line.as_bytes()), InputOutcome::Queued);
        }
    }

    impl Drop for One {
        fn drop(&mut self) {
            self.host.kill(self.id);
        }
    }

    fn text(e: &HostEvt) -> String {
        let HostEvt::Frame { grid, .. } = e else { return String::new() };
        (0..grid.height()).flat_map(|y| (0..grid.width()).map(move |x| (x, y))).filter_map(|(x, y)| grid.get(x, y).map(|c| c.ch)).collect()
    }

    /// The app server looked at every screen 60 times a second by copying it,
    /// for every connection.
    #[test]
    fn a_screen_that_did_not_change_is_not_copied() {
        let mut one = One::new("echo ready; exec cat");
        let mut viewer = ConnState { watch: Some(HashSet::from([one.id.0])), ..Default::default() };
        assert!(!collect_frames(&mut one.host, &mut viewer).is_empty(), "a new connection gets the picture");
        let before = one.host.copies(one.id);
        for _ in 0..50 {
            assert!(collect_frames(&mut one.host, &mut one.st).is_empty());
            assert!(collect_frames(&mut one.host, &mut viewer).is_empty());
        }
        assert_eq!(one.host.copies(one.id) - before, 0, "copies of a screen that did not change");
        list_apps(&mut one.host);
        assert_eq!(one.host.copies(one.id) - before, 0, "copies for the size in `tuiui ps`");
    }

    /// Every connection notices a change for itself.
    #[test]
    fn a_change_reaches_every_connection() {
        let mut one = One::new("echo ready; exec cat");
        let mut other = ConnState::default();
        collect_frames(&mut one.host, &mut other);
        one.input("word\r");
        one.frame_with("typed text", |f| text(f).contains("word"));
        let late = collect_frames(&mut one.host, &mut other);
        assert!(late.iter().any(|f| text(f).contains("word")), "the other connection missed it");
    }

    // One test for each thing that changes a frame. A source that is forgotten
    // means a picture that stays old until something else changes.

    #[test]
    fn output_modes_title_and_cursor_reach_the_frame() {
        // Each line typed makes the app send one sequence.
        let mut one = One::new("stty -echo; echo ready; while read -r l; do printf \"$l\"; done");
        one.input("out\r");
        one.frame_with("output", |f| text(f).contains("out"));
        one.settle();
        one.input("\\033]2;a title\\007\r");
        one.frame_with("title", |f| matches!(f, HostEvt::Frame { title: Some(t), .. } if t == "a title"));
        one.settle();
        one.input("\\033[4;7H\r");
        one.frame_with("cursor", |f| matches!(f, HostEvt::Frame { cursor: Some((6, 3)), .. }));
        one.settle();
        one.input("\\033[?25l\r");
        one.frame_with("hidden cursor", |f| matches!(f, HostEvt::Frame { cursor: None, .. }));
        one.settle();
        one.input("\\033[?1000h\r");
        one.frame_with("mouse mode", |f| matches!(f, HostEvt::Frame { mouse, .. } if mouse.report_click));
        one.settle();
        one.input("\\033[?2004h\r");
        one.frame_with("bracketed paste", |f| matches!(f, HostEvt::Frame { bracketed_paste: true, .. }));
        one.settle();
        one.input("\\007\r");
        one.frame_with("bell", |f| matches!(f, HostEvt::Frame { bells: 1, .. }));
        one.settle();
        one.input("\\033]52;c;aGk=\\007\r");
        one.frame_with("clipboard", |f| matches!(f, HostEvt::Frame { clip: Some(c), .. } if c == "hi"));
    }

    #[test]
    fn a_resize_reaches_the_frame() {
        let mut one = One::new("trap '' WINCH; echo ready; exec sleep 60");
        one.host.resize(one.id, 30, 7);
        let f = collect_frames(&mut one.host, &mut one.st);
        assert!(matches!(&f[..], [HostEvt::Frame { grid, .. }] if (grid.width(), grid.height()) == (30, 7)), "{f:?}");
    }

    #[test]
    fn scrolling_and_the_jump_back_on_input_reach_the_frame() {
        let mut one = One::new("stty -echo; seq 1 40; echo ready; exec sleep 60");
        one.host.scroll(one.id, 3);
        let f = collect_frames(&mut one.host, &mut one.st);
        assert!(matches!(&f[..], [HostEvt::Frame { scroll_offset: 3, .. }]), "{f:?}");
        one.input("x");
        let f = collect_frames(&mut one.host, &mut one.st);
        assert!(matches!(&f[..], [HostEvt::Frame { scroll_offset: 0, .. }]), "{f:?}");
    }

    #[test]
    fn an_image_reaches_the_frame() {
        let mut one = One::new("echo ready; exec sleep 60");
        one.host.inject_test_image(one.id, b"png");
        let f = collect_frames(&mut one.host, &mut one.st);
        assert!(matches!(&f[..], [HostEvt::Frame { images, placements, .. }] if images.len() == 1 && placements.len() == 1), "{f:?}");
    }

    /// The new program has a new emulator: nothing may take it for the old one.
    #[test]
    fn the_first_picture_after_a_respawn_reaches_the_frame() {
        let mut one = One::new("echo ready; exec sleep 60");
        for n in 0..3 {
            one.host.respawn(one.id, None, Some(&["-c".into(), format!("echo run{n}; exec sleep 60")]), None, None, None).unwrap();
            one.frame_with("the new program", |f| text(f).contains(&format!("run{n}")));
            one.settle();
        }
    }

    /// One typed letter does not send the whole screen again.
    #[test]
    fn a_typed_letter_is_a_small_message() {
        let mut one = One::new("echo ready; exec cat");
        one.host.resize(one.id, 200, 50);
        one.st.rows_sent = Some(HashMap::new());
        one.st.picture_again(one.id);
        let full = one.frame_with("the full picture", |f| matches!(f, HostEvt::Frame { rows: Some(r), .. } if r.full));
        one.settle();
        one.input("x");
        let letter = one.frame_with("the letter", |f| matches!(f, HostEvt::Frame { .. }));
        let size = |e: &HostEvt| serde_json::to_vec(e).unwrap().len();
        println!("200 x 50: full {} bytes, one letter {} bytes", size(&full), size(&letter));
        assert!(matches!(&letter, HostEvt::Frame { rows: Some(r), .. } if !r.full && r.rows.len() == 1), "{letter:?}");
        assert!(size(&letter) < 4096 && size(&full) < 64 * 1024);
    }

    /// The bell, the clipboard store and the respawn were told already.
    #[test]
    fn a_picture_sent_again_repeats_nothing_else() {
        let mut one = One::new("echo ready; exec sleep 60");
        one.host.respawn(one.id, None, Some(&["-c".into(), "echo ready; printf '\\a\\033]52;c;aGk=\\007'; exec sleep 60".into()]), None, None, None).unwrap();
        one.frame_with("the clipboard store", |f| matches!(f, HostEvt::Frame { clip: Some(_), .. }));
        one.settle();
        one.st.rows_sent = Some(HashMap::new());
        one.st.picture_again(one.id);
        let f = collect_frames(&mut one.host, &mut one.st);
        assert!(matches!(&f[..], [HostEvt::Frame { bells: 0, clip: None, rows: Some(r), .. }] if r.full), "{f:?}");
    }

    /// Also when it stops watching an app and takes it up again.
    #[test]
    fn a_connection_that_watches_again_gets_the_picture() {
        let mut one = One::new("echo ready; exec sleep 60");
        one.st.forget(one.id);
        let f = collect_frames(&mut one.host, &mut one.st);
        assert!(f.iter().any(|f| text(f).contains("ready")), "{f:?}");
    }

    // One test for each thing that wakes a connection. Without a wake it would
    // look after a minute only, so a source that is forgotten fails here.

    struct Served {
        host: SharedHost,
        shutdown: Arc<AtomicBool>,
        /// The instance folder.
        dir: std::path::PathBuf,
        threads: Vec<std::thread::JoinHandle<bool>>,
    }

    struct Peer {
        stream: UnixStream,
        events: mpsc::Receiver<HostEvt>,
    }

    impl Served {
        fn new() -> Served {
            let mut host = LocalAppHost::new();
            host.look_anyway = Duration::from_secs(60);
            static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!("tuiui-served-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir_all(&dir).unwrap();
            Served { host: Arc::new(Mutex::new(host)), shutdown: Default::default(), dir, threads: Vec::new() }
        }

        fn connect(&mut self) -> Peer {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let (host, shutdown, dir) = (self.host.clone(), self.shutdown.clone(), self.dir.clone());
            self.threads.push(std::thread::spawn(move || serve_frontend(&host, theirs, &shutdown, &dir)));
            let mut lines = BufReader::new(ours.try_clone().unwrap());
            let (tx, events) = mpsc::channel();
            std::thread::spawn(move || {
                while let Ok(Some(e)) = recv_capped::<HostEvt, _>(&mut lines, crate::protocol::MAX_HOST_LINE) {
                    if tx.send(e).is_err() {
                        break;
                    }
                }
            });
            let peer = Peer { stream: ours, events };
            peer.sees("the roster", |e| matches!(e, HostEvt::Roster { .. }));
            peer
        }

        fn sh(&self, script: &str) -> AppId {
            lock(&self.host).spawn("sh", &["-c".into(), script.into()], None, 20, 5, None, None).unwrap()
        }

        /// One connection and one app that it has seen to be `ready`.
        fn ready(script: &str) -> (Served, Peer, AppId) {
            let mut served = Served::new();
            let peer = served.connect();
            let id = served.sh(script);
            peer.sees("the start", |e| text(e).contains("ready"));
            peer.quiet();
            (served, peer, id)
        }

        /// All connection threads end soon.
        fn threads_end(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.threads.iter().any(|t| !t.is_finished()) {
                assert!(Instant::now() < deadline, "a connection thread did not end");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for Served {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
            let mut host = lock(&self.host);
            for id in host.list() {
                host.kill(id);
            }
        }
    }

    impl Peer {
        fn sees(&self, what: &str, fits: impl Fn(&HostEvt) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match self.events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(e) if fits(&e) => return,
                    Ok(_) => {}
                    Err(e) => panic!("{what}: not told ({e})"),
                }
            }
        }

        fn quiet(&self) {
            while self.events.recv_timeout(Duration::from_millis(200)).is_ok() {}
        }

        fn ask(&mut self, req: HostReq) {
            send(&mut self.stream, &req).unwrap();
        }
    }

    #[test]
    fn typed_text_and_its_echo_wake_the_connection() {
        let (_served, mut peer, id) = Served::ready("echo ready; exec cat");
        peer.ask(HostReq::Input { app: id.0, bytes: b"word".to_vec(), req_id: 0 });
        peer.sees("the echo", |e| text(e).contains("word"));
    }

    #[test]
    fn a_resize_a_scroll_and_an_image_wake_the_connection() {
        let (served, peer, id) = Served::ready("trap '' WINCH; seq 1 40; echo ready; exec sleep 60");
        lock(&served.host).scroll(id, 3);
        peer.sees("the scrolling", |e| matches!(e, HostEvt::Frame { scroll_offset: 3, .. }));
        peer.quiet();
        lock(&served.host).try_input(id, b"x");
        peer.sees("the jump back", |e| matches!(e, HostEvt::Frame { scroll_offset: 0, .. }));
        peer.quiet();
        lock(&served.host).resize(id, 30, 7);
        peer.sees("the new size", |e| matches!(e, HostEvt::Frame { grid, .. } if grid.width() == 30));
        peer.quiet();
        lock(&served.host).inject_test_image(id, b"png");
        peer.sees("the image", |e| matches!(e, HostEvt::Frame { images, .. } if images.len() == 1));
    }

    #[test]
    fn a_new_app_and_a_respawn_wake_the_connection() {
        let mut served = Served::new();
        let peer = served.connect();
        peer.quiet();
        let id = served.sh("exec sleep 60");
        peer.sees("an app that prints nothing", |e| matches!(e, HostEvt::Frame { app, .. } if *app == id.0));
        peer.quiet();
        lock(&served.host).respawn(id, None, None, None, None, None).unwrap();
        peer.sees("the respawn", |e| matches!(e, HostEvt::Respawned { app, .. } if *app == id.0));
    }

    #[test]
    fn watching_another_app_wakes_the_connection() {
        let (_served, mut peer, id) = Served::ready("echo ready; exec sleep 60");
        peer.ask(HostReq::Watch { apps: vec![] });
        peer.quiet();
        peer.ask(HostReq::Watch { apps: vec![id.0] });
        peer.sees("its picture", |e| text(e).contains("ready"));
    }

    #[test]
    fn an_exit_without_output_wakes_every_connection() {
        let mut served = Served::new();
        let (one, two) = (served.connect(), served.connect());
        let id = served.sh("sleep 0.5; exit 3");
        for peer in [one, two] {
            peer.sees("the exit", |e| matches!(e, HostEvt::Gone { app, exit: Some(3) } if *app == id.0));
        }
    }

    #[test]
    fn an_exit_is_seen_while_another_program_holds_the_terminal() {
        let mut served = Served::new();
        let peer = served.connect();
        let id = served.sh("(trap '' HUP; exec sleep 8) & sleep 0.5; exit 3");
        peer.sees("the exit", |e| matches!(e, HostEvt::Gone { app, exit: Some(3) } if *app == id.0));
    }

    #[test]
    fn an_exit_is_seen_after_the_terminal_was_closed() {
        let mut served = Served::new();
        let peer = served.connect();
        let id = served.sh("exec sleep 1 <&- >&- 2>&-");
        peer.sees("the exit", |e| matches!(e, HostEvt::Gone { app, .. } if *app == id.0));
    }

    #[test]
    fn an_app_removed_by_someone_else_wakes_the_connection() {
        let (served, peer, id) = Served::ready("trap '' HUP; echo ready; exec sleep 8");
        // Without a kill, so that only the removal can have woken it.
        lock(&served.host).remove(id);
        peer.sees("that it is gone", |e| matches!(e, HostEvt::Gone { app, .. } if *app == id.0));
    }

    #[test]
    fn a_shutdown_ends_every_connection() {
        let mut served = Served::new();
        let (mut one, two) = (served.connect(), served.connect());
        two.quiet();
        one.ask(HostReq::Shutdown);
        // It is still served, so what it asked before was refused.
        one.ask(HostReq::ListApps);
        one.sees("an answer", |e| matches!(e, HostEvt::AppList { .. }));
        assert!(!served.shutdown.load(Ordering::SeqCst), "nobody confirmed it");

        crate::stopnote::write(&served.dir, &[crate::stopnote::Run::of(std::process::id()).unwrap()]).unwrap();
        one.ask(HostReq::Shutdown);
        served.threads_end();
    }

    #[test]
    fn a_replacement_ends_every_connection() {
        let mut served = Served::new();
        let (mut one, two) = (served.connect(), served.connect());
        two.quiet();
        one.ask(HostReq::ReplaceIfIdle { req_id: 1 });
        served.threads_end();
    }

    #[test]
    fn a_closed_connection_ends_its_thread() {
        let (mut served, peer, _id) = Served::ready("echo ready; exec sleep 60");
        peer.stream.shutdown(std::net::Shutdown::Both).unwrap();
        served.threads_end();
    }

    #[test]
    fn a_change_is_looked_at_soon_but_not_at_once() {
        let now = Instant::now();
        let ms = |n| now + Duration::from_millis(n);
        assert_eq!(SETTLE.look_at(now, now, 1, None), ms(2));
        assert_eq!(SETTLE.look_at(now, now, 1, now.checked_sub(PACE * 9)), ms(2), "a key after a pause must not wait for a step");
        assert_eq!(SETTLE.look_at(now, ms(5), 100, None), ms(7), "still writing");
        assert_eq!(SETTLE.look_at(now, ms(5), 5000, None), ms(13), "drawing a screen");
        assert_eq!(SETTLE.look_at(now, ms(60), 5000, None), now + PACE, "writing without a pause");
        assert_eq!(SETTLE.look_at(now, now, 1, Some(now)), now + PACE, "a flood");
    }

    /// An app that draws its screen in several writes is shown when it is done.
    #[test]
    fn a_screen_drawn_in_parts_is_shown_whole() {
        let mut served = Served::new();
        lock(&served.host).settle = Settle { little: Duration::from_millis(400), much: Duration::from_millis(400), most: Duration::from_secs(20) };
        let peer = served.connect();
        served.sh("printf one; sleep 0.3; printf two; sleep 0.3; printf three; exec sleep 8");
        peer.sees("the whole screen", |e| {
            let now = text(e);
            assert!(!now.contains("one") || now.contains("onetwothree"), "a part was shown: {now:?}");
            now.contains("onetwothree")
        });
    }

    /// An editor pauses while it draws a large screen, longer than after an echo.
    #[test]
    fn much_output_is_given_more_time() {
        let mut served = Served::new();
        lock(&served.host).settle = Settle { little: Duration::from_millis(50), much: Duration::from_millis(800), most: Duration::from_secs(20) };
        let peer = served.connect();
        served.sh("printf '%2000s\\033[Hone' ''; sleep 0.3; printf two; exec sleep 8");
        peer.sees("the whole screen", |e| {
            let now = text(e);
            assert!(!now.contains("one") || now.contains("onetwo"), "a part was shown: {now:?}");
            now.contains("onetwo")
        });
    }

    /// An app that never stops writing is shown all the same.
    #[test]
    fn an_app_that_never_pauses_is_shown() {
        let mut served = Served::new();
        lock(&served.host).settle = Settle { little: Duration::from_secs(60), much: Duration::from_secs(60), most: Duration::from_millis(300) };
        let peer = served.connect();
        served.sh("while :; do printf x; sleep 0.05; done");
        peer.sees("a part of it", |e| text(e).contains('x'));
    }

    /// Nothing happens: no look. A flood: no more looks than frames can be shown.
    #[test]
    fn looks_are_rare_when_idle_and_limited_in_a_flood() {
        let (served, _peer, _id) = Served::ready("echo ready; sleep 3; exec yes");
        let looks = || lock(&served.host).looks;
        let before = looks();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(looks() - before, 0, "looks while nothing happened");
        std::thread::sleep(Duration::from_millis(3000));
        let (before, start) = (looks(), Instant::now());
        std::thread::sleep(Duration::from_millis(1000));
        let flood = looks() - before;
        let most = start.elapsed().as_millis() / PACE.as_millis() + 2;
        assert!(flood >= 5 && u128::from(flood) <= most, "{flood} looks in a second of flood, at most {most} expected");
    }
}
