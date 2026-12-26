//! Frontend-side handle to the apphost: implements [`AppHost`] by talking to the
//! apphost server over a socket and serving reads from a locally-cached copy of
//! the last frame each app pushed.

use crate::apphost::proto::{recv, send, HostEvt, HostReq, InputOutcome, PICTURES_PROTO};
use crate::apphost::rows::Rows;
use crate::apphost::wake::Wakers;
use crate::apphost::{AppHost, AppId};
use crate::buffer::CellBuffer;
use crate::kittygfx::Placement;
use std::collections::HashMap;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Cached {
    grid: Option<CellBuffer>,
    /// The number of the last picture that came as rows. `None`: the next has to be a full one.
    seq: Option<u64>,
    /// A picture was lost, so the app's rows on the screen may be old ones.
    lost_rows: bool,
    placements: Vec<Placement>,
    images: HashMap<u32, Vec<u8>>,
    alive: bool,
    mouse: crate::mouse::AppMouse,
    bracketed_paste: bool,
    /// Lines scrolled back into history as of the last frame (v8+; 0 = live).
    scroll_offset: u32,
    /// The emulator cursor `(col, row)` as of the last frame (v3+ apphosts).
    cursor: Option<(u16, u16)>,
    /// Bell rings accumulated since the frontend last drained them.
    bells: u32,
    /// The app's latest OSC-52 clipboard store, not yet forwarded.
    clip: Option<String>,
    /// How many `Respawned` broadcasts the app has received since the frontend
    /// last drained them (tsk-cwqmjh item 1). The apphost broadcasts one to
    /// EVERY connection on a successful respawn (req_id 0); the daemon's
    /// `pump_respawns` drains this to end the window's pending `--answer` rules
    /// and note a new seat start (a respawn keeps the `AppId`, so nothing else
    /// notices the run changed).
    respawns: u32,
    /// The app's OS pid, as reported by the apphost on `Spawned`. `None`
    /// for apps the frontend learned about via the connect-time `Roster`
    /// (already running before this frontend came up).
    pid: Option<u32>,
    /// Original `cmd` + `args` the frontend asked the apphost to spawn.
    /// `None` for roster-only entries.
    cmd: Option<String>,
    args: Option<Vec<String>>,
    /// Wall-clock instant the frontend dispatched the `Spawn` request
    /// (the apphost's own spawn time isn't on the wire, so the frontend
    /// stamps this as a close approximation).
    spawned_at: Option<Instant>,
    /// The app's OSC 0/2 title as of its last frame (v3+ apphosts).
    title: Option<String>,
    /// The child's exit code, captured from the `Gone` event (v9+ apphosts).
    /// `None` while the app runs, for a deliberate stop, or against an older
    /// apphost. The daemon's seat watcher reads it via `take_exit_code`.
    exit: Option<u32>,
    /// The latest input of ours the app did not get, until it is read (v12+).
    refused: Option<InputOutcome>,
}

impl Cached {
    fn take_rows(&mut self, rows: Rows) {
        let next = rows.full || self.seq.is_some_and(|last| rows.seq == last + 1);
        self.seq = (next && rows.apply(&mut self.grid)).then_some(rows.seq);
        self.lost_rows = self.seq.is_none();
    }
}

#[derive(Default)]
struct Cache {
    apps: HashMap<AppId, Cached>,
    meta: HashMap<AppId, Vec<u8>>,
    /// The apphost's declared protocol version (0 until/unless it says).
    proto: u32,
    /// The apphost's build version from its roster (`None` until/unless it
    /// says, i.e. an app server older than tsk-b7wpsh). The daemon compares it
    /// against its own to decide whether to replace an idle app server.
    build: Option<String>,
    /// Rises after every event from the app server (`AppHost::change_count`).
    changes: u64,
}

/// How long a fresh connection waits for the app server's roster. Long enough
/// for a loaded machine; a server that is stuck never sends it.
const ROSTER_WAIT: Duration = Duration::from_secs(10);

type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<AppId, String>>>>>;
/// Replies to `HostReq::ReplaceIfIdle` (tsk-b7wpsh): the `replaced` flag of
/// the `ReplaceResult` that completes the request. Same lifecycle as `Pending`
/// (registered before the send), dropped when the connection ends.
type PendingReplace = Arc<Mutex<HashMap<u64, mpsc::Sender<bool>>>>;
/// While a `Spawn` is in flight, we also need the cmd/args the frontend sent
/// so we can populate the per-app cache (the apphost's `Spawned` reply
/// doesn't carry cmd/args). Lives next to the reply channel; cleared on
/// reply or timeout.
type Inflight = Arc<Mutex<HashMap<u64, (String, Vec<String>)>>>;

pub struct RemoteAppHost {
    writer: UnixStream,
    /// The instance folder, where its socket is.
    dir: std::path::PathBuf,
    cache: Arc<Mutex<Cache>>,
    pending: Pending,
    pending_replace: PendingReplace,
    inflight: Inflight,
    next_req: AtomicU64,
    /// Set false by the reader loop when the app server closes the connection
    /// or a read fails: nobody will answer a request any more.
    connected: Arc<AtomicBool>,
    by_service: Option<u32>,
    /// The process at the other end.
    run: Option<crate::stopnote::Run>,
    /// Who the reader loop wakes, once somebody asked for it.
    wakers: Arc<OnceLock<Wakers>>,
    /// When it last asked for full pictures.
    asked_again: Option<Instant>,
}

impl RemoteAppHost {
    /// Connect to an already-running apphost at `path`.
    pub fn connect(path: &Path) -> std::io::Result<Self> {
        let mut writer = UnixStream::connect(path)?;
        // Asked now: once it is gone, its process says nothing.
        let by_service = crate::service::runs_app_server(&writer);
        let run = crate::stopnote::Run::behind(&writer);
        let reader = writer.try_clone()?;
        let cache: Arc<Mutex<Cache>> = Arc::new(Mutex::new(Cache::default()));
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let pending_replace: PendingReplace = Arc::new(Mutex::new(HashMap::new()));
        let inflight: Inflight = Arc::new(Mutex::new(HashMap::new()));
        let connected = Arc::new(AtomicBool::new(true));
        let wakers: Arc<OnceLock<Wakers>> = Arc::default();

        // The server sends Roster first; read it synchronously so the frontend
        // can rebuild windows immediately after connect. A peer that does not
        // send one is not a working app server.
        let mut buf_reader = std::io::BufReader::new(reader);
        buf_reader.get_ref().set_read_timeout(Some(ROSTER_WAIT))?;
        let no_roster = |why: String| std::io::Error::other(format!("the app server sent no roster: {why}"));
        match recv::<HostEvt, _>(&mut buf_reader) {
            Ok(Some(evt @ HostEvt::Roster { .. })) => apply_evt(evt, &cache, &pending, &pending_replace, &inflight),
            Ok(Some(_)) => return Err(no_roster("another message came first".into())),
            Ok(None) => return Err(no_roster("it closed the connection".into())),
            Err(e) => return Err(no_roster(e.to_string())),
        }
        buf_reader.get_ref().set_read_timeout(None)?;
        if cache.lock().unwrap().proto >= PICTURES_PROTO {
            let _ = send(&mut writer, &HostReq::Pictures { again: vec![] });
        }

        {
            let cache = cache.clone();
            let pending = pending.clone();
            let pending_replace = pending_replace.clone();
            let inflight = inflight.clone();
            let connected = connected.clone();
            let wakers = wakers.clone();
            std::thread::spawn(move || {
                reader_loop_buffered(buf_reader, cache, pending, pending_replace, inflight, connected, &wakers);
            });
        }
        let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        Ok(RemoteAppHost { writer, dir, cache, pending, pending_replace, inflight, next_req: AtomicU64::new(1), connected, by_service, run, wakers, asked_again: None })
    }

    /// The build version the app server reported on its roster (`None` until
    /// it says, i.e. an app server older than tsk-b7wpsh). The daemon compares
    /// it against its own build to decide whether to replace it when idle.
    pub fn build_version(&self) -> Option<String> {
        self.cache.lock().unwrap().build.clone()
    }
}

fn reader_loop_buffered(
    mut r: BufReader<UnixStream>,
    cache: Arc<Mutex<Cache>>,
    pending: Pending,
    pending_replace: PendingReplace,
    inflight: Inflight,
    connected: Arc<AtomicBool>,
    wakers: &OnceLock<Wakers>,
) {
    let wake = || {
        if let Some(w) = wakers.get() {
            w.wake_all();
        }
    };
    while let Ok(Some(evt)) = recv::<HostEvt, _>(&mut r) {
        apply_evt(evt, &cache, &pending, &pending_replace, &inflight);
        cache.lock().unwrap().changes += 1;
        wake();
    }
    // Our connection is closed. Mark it before dropping the reply channels, so
    // a request made right now cannot wait for an answer that never comes.
    connected.store(false, Ordering::SeqCst);
    pending_replace.lock().unwrap().clear();
    pending.lock().unwrap().clear();
    wake();
}

fn apply_evt(evt: HostEvt, cache: &Arc<Mutex<Cache>>, pending: &Pending, pending_replace: &PendingReplace, inflight: &Inflight) {
    match evt {
        HostEvt::Spawned { req_id, app, pid } => {
            // Seed the cache entry as alive immediately, BEFORE replying to the
            // blocked spawn(). Otherwise the window is created before the first
            // AppFrame arrives, is_alive() returns false (no entry yet), and the
            // frontend's per-tick reap_dead instantly closes the brand-new app.
            // Also capture the cmd/args the frontend requested (the apphost
            // doesn't echo them) and stamp the local wall-clock as the spawn
            // time (the apphost's exact `Instant` isn't on the wire; this is
            // within milliseconds of the real spawn, and the activity monitor
            // only needs minute-resolution ages).
            let (cmd, args) = inflight.lock().unwrap().remove(&req_id).unwrap_or_default();
            let mut c = cache.lock().unwrap();
            let entry = c.apps.entry(AppId(app)).or_default();
            entry.alive = true;
            if pid.is_some() {
                entry.pid = pid;
            }
            if !cmd.is_empty() {
                entry.cmd = Some(cmd);
            }
            if !args.is_empty() {
                entry.args = Some(args);
            }
            entry.spawned_at = Some(Instant::now());
            drop(c);
            if let Some(tx) = pending.lock().unwrap().remove(&req_id) {
                let _ = tx.send(Ok(AppId(app)));
            }
        }
        HostEvt::SpawnFailed { req_id, error } => {
            // Clear the inflight stash too — the apphost will never reply
            // with a Spawned for this req_id, so leaving it there would
            // leak the (cmd, args) entry until the apphost disconnects.
            inflight.lock().unwrap().remove(&req_id);
            if let Some(tx) = pending.lock().unwrap().remove(&req_id) {
                let _ = tx.send(Err(error));
            }
        }
        HostEvt::Frame { app, grid, placements, images, alive, mouse, bells, clip, title, cursor, bracketed_paste, scroll_offset, rows } => {
            let mut c = cache.lock().unwrap();
            let entry = c.apps.entry(AppId(app)).or_default();
            match rows {
                Some(rows) => entry.take_rows(rows),
                None => entry.grid = Some(grid),
            }
            entry.title = title;
            entry.placements = placements;
            entry.alive = alive;
            entry.mouse = mouse;
            entry.bracketed_paste = bracketed_paste;
            entry.scroll_offset = scroll_offset;
            entry.cursor = cursor;
            entry.bells = entry.bells.saturating_add(bells);
            if clip.is_some() {
                entry.clip = clip;
            }
            for b in images {
                use base64::Engine;
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&b.png_b64) {
                    entry.images.insert(b.image_id, bytes);
                }
            }
        }
        HostEvt::Gone { app, exit } => {
            if let Some(e) = cache.lock().unwrap().apps.get_mut(&AppId(app)) {
                e.alive = false;
                // v9+ apphosts carry the child's exit code; older ones omit it
                // and `exit` reads as `None`, so a deliberate stop and an unread
                // code both stay `None` (never a crash to restart).
                e.exit = exit;
            }
        }
        HostEvt::Roster { apps, proto, build } => {
            let mut c = cache.lock().unwrap();
            c.proto = proto;
            c.build = build;
            for entry in apps {
                let id = AppId(entry.app);
                c.meta.insert(id, entry.meta);
                let cached = c.apps.entry(id).or_default();
                cached.alive = true;
                if entry.pid.is_some() {
                    cached.pid = entry.pid;
                }
            }
        }
        HostEvt::Text { .. } => {
            // Reply to HostReq::ReadText; only the `tuiui text` CLI asks, on
            // its own connection, so the remote handle never expects one.
        }
        HostEvt::Cells { .. } => {},
        HostEvt::Respawned { req_id, app, pid } => {
            // The apphost broadcasts a `Respawned` to EVERY connection on a
            // successful respawn (req_id 0 = unsolicited; a real request's reply
            // carries that request's req_id). Either way the run behind `app`
            // changed, so record it: bump the drain counter (the daemon's
            // `pump_respawns` reads it via `take_respawned` to end the window's
            // pending `--answer` rules and note a new seat start) and refresh the
            // child's pid. This is how the remote handle learns a `tuiui restart`
            // happened on another connection (tsk-cwqmjh item 1). The entry is
            // created if it is not cached yet (a respawn can race the first frame).
            let mut c = cache.lock().unwrap();
            let entry = c.apps.entry(AppId(app)).or_default();
            entry.respawns = entry.respawns.saturating_add(1);
            if pid.is_some() {
                entry.pid = pid;
            }
            entry.alive = true;
            drop(c);
            // A reply to a real `Respawn` request completes that request's
            // channel; an unsolicited broadcast (req_id 0) completes nothing
            // (no request ever uses req_id 0).
            if req_id != 0 {
                if let Some(tx) = pending.lock().unwrap().remove(&req_id) {
                    let _ = tx.send(Ok(AppId(app)));
                }
            }
        }
        HostEvt::AppList { .. } => {
            // Reply to HostReq::ListApps (used by `tuiui ps` / `tuiui kill-app`).
            // The remote handle isn't the consumer — those CLI commands open a
            // short-lived connection and read the reply themselves, so we drop it.
        }
        HostEvt::InputDone { app, outcome, .. } => {
            if matches!(outcome, InputOutcome::Full | InputOutcome::EnterHeld) {
                if let Some(e) = cache.lock().unwrap().apps.get_mut(&AppId(app)) {
                    e.refused = Some(outcome);
                }
            }
        }
        HostEvt::ReplaceResult { req_id, replaced, .. } => {
            // Reply to HostReq::ReplaceIfIdle (tsk-b7wpsh). A dropped
            // receiver just means nobody is waiting any more.
            if let Some(tx) = pending_replace.lock().unwrap().remove(&req_id) {
                let _ = tx.send(replaced);
            }
        }
    }
}

impl AppHost for RemoteAppHost {
    fn spawn(&mut self, cmd: &str, args: &[String], cwd: Option<&Path>, cols: i32, rows: i32, env: Option<Vec<(String, String)>>, tmux: Option<String>) -> std::io::Result<AppId> {
        let req_id = self.next_req.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(req_id, tx);
        // Stash the cmd/args so the Spawned handler can populate the cache
        // (the apphost doesn't echo them back).
        self.inflight.lock().unwrap().insert(req_id, (cmd.to_string(), args.to_vec()));
        let req = HostReq::Spawn {
            req_id,
            cmd: cmd.to_string(),
            args: args.to_vec(),
            cwd: cwd.map(|p| p.to_string_lossy().into_owned()),
            cols,
            rows,
            env: env.unwrap_or_default(),
            tmux: tmux.clone(),
        };
        if let Err(e) = send(&mut self.writer, &req) {
            // The apphost will never see this req, so neither reply will
            // ever arrive — clear both maps to avoid leaking the (cmd,args)
            // and the reply channel until the apphost disconnects.
            self.pending.lock().unwrap().remove(&req_id);
            self.inflight.lock().unwrap().remove(&req_id);
            return Err(e);
        }
        if !self.connected.load(Ordering::SeqCst) {
            // Drops the sender: nobody will answer, so do not wait for it.
            self.pending.lock().unwrap().remove(&req_id);
        }
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(id)) => Ok(id),
            Ok(Err(e)) => {
                // SpawnFailed was already handled in apply_evt (cleared both
                // maps); the timeout path is the only case where we need to
                // clean up here, since the apphost will never reply.
                Err(std::io::Error::other(e))
            }
            Err(_) => {
                self.pending.lock().unwrap().remove(&req_id);
                self.inflight.lock().unwrap().remove(&req_id);
                Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "apphost spawn timed out"))
            }
        }
    }

    fn input(&mut self, id: AppId, bytes: &[u8]) {
        let _ = send(&mut self.writer, &HostReq::Input { app: id.0, bytes: bytes.to_vec(), req_id: 0 });
    }

    fn resize(&mut self, id: AppId, cols: i32, rows: i32) {
        let _ = send(&mut self.writer, &HostReq::Resize { app: id.0, cols, rows });
    }

    fn scroll(&mut self, id: AppId, lines: i32) {
        let _ = send(&mut self.writer, &HostReq::Scroll { app: id.0, lines });
    }

    fn change_count(&self) -> Option<u64> {
        Some(self.cache.lock().unwrap().changes)
    }

    fn ask_for_lost_pictures(&mut self) {
        if self.asked_again.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
            return;
        }
        let again: Vec<u64> = self.cache.lock().unwrap().apps.iter().filter(|(_, a)| a.alive && a.lost_rows).map(|(id, _)| id.0).collect();
        if !again.is_empty() {
            crate::dbg_log(&format!("frontend: a picture was lost, asking again for apps {again:?}"));
            self.asked_again = Some(Instant::now());
            let _ = send(&mut self.writer, &HostReq::Pictures { again });
        }
    }

    fn wake_on_change(&mut self, wakers: &Wakers) {
        let _ = self.wakers.set(wakers.clone());
        // For what came before anybody could be woken.
        wakers.wake_all();
    }

    fn proto_version(&self) -> u32 {
        self.cache.lock().unwrap().proto
    }

    fn build_version(&self) -> Option<String> {
        self.cache.lock().unwrap().build.clone()
    }

    fn connection_lost(&self) -> bool {
        !self.connected.load(Ordering::SeqCst)
    }

    fn kept_by_service(&self) -> Option<u32> {
        self.by_service
    }

    fn stop_confirmed(&self) -> bool {
        self.run.is_some_and(|r| crate::stopnote::named(&self.dir, r))
    }

    fn ask_replace_if_idle(&mut self) -> Option<mpsc::Receiver<bool>> {
        let req_id = self.next_req.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending_replace.lock().unwrap().insert(req_id, tx);
        let sent = send(&mut self.writer, &HostReq::ReplaceIfIdle { req_id }).is_ok();
        if !sent || !self.connected.load(Ordering::SeqCst) {
            // Drops the sender, which tells the caller the connection has ended.
            self.pending_replace.lock().unwrap().remove(&req_id);
        }
        Some(rx)
    }

    fn kill(&mut self, id: AppId) {
        let _ = send(&mut self.writer, &HostReq::Kill { app: id.0 });
    }

    fn is_alive(&mut self, id: AppId) -> bool {
        self.cache.lock().unwrap().apps.get(&id).map(|c| c.alive).unwrap_or(false)
    }

    fn take_exit_code(&mut self, id: AppId) -> Option<u32> {
        self.cache.lock().unwrap().apps.get_mut(&id).map(|c| c.exit.take()).unwrap_or(None)
    }

    fn take_bells(&mut self, id: AppId) -> u32 {
        self.cache.lock().unwrap().apps.get_mut(&id).map(|c| std::mem::take(&mut c.bells)).unwrap_or(0)
    }

    fn take_clipboard(&mut self, id: AppId) -> Option<String> {
        self.cache.lock().unwrap().apps.get_mut(&id).and_then(|c| c.clip.take())
    }

    fn take_input_refused(&mut self, id: AppId) -> Option<InputOutcome> {
        self.cache.lock().unwrap().apps.get_mut(&id).and_then(|c| c.refused.take())
    }

    fn take_respawned(&mut self, id: AppId) -> bool {
        let mut c = self.cache.lock().unwrap();
        match c.apps.get_mut(&id) {
            Some(entry) if entry.respawns > 0 => {
                entry.respawns = 0;
                true
            }
            _ => false,
        }
    }

    fn snapshot(&self, id: AppId) -> Option<CellBuffer> {
        self.cache.lock().unwrap().apps.get(&id).and_then(|c| c.grid.clone())
    }

    fn placements(&self, id: AppId) -> Vec<Placement> {
        self.cache.lock().unwrap().apps.get(&id).map(|c| c.placements.clone()).unwrap_or_default()
    }

    fn image_png(&self, id: AppId, image_id: u32) -> Option<Vec<u8>> {
        self.cache.lock().unwrap().apps.get(&id).and_then(|c| c.images.get(&image_id).cloned())
    }

    fn list(&self) -> Vec<AppId> {
        self.cache.lock().unwrap().apps.keys().copied().collect()
    }

    fn set_meta(&mut self, id: AppId, meta: Vec<u8>) {
        self.cache.lock().unwrap().meta.insert(id, meta.clone());
        let _ = send(&mut self.writer, &HostReq::SetMeta { app: id.0, meta });
    }

    fn meta(&self, id: AppId) -> Option<Vec<u8>> {
        self.cache.lock().unwrap().meta.get(&id).cloned()
    }

    fn remove(&mut self, id: AppId) {
        let mut c = self.cache.lock().unwrap();
        c.apps.remove(&id);
        c.meta.remove(&id);
    }

    fn pid(&self, id: AppId) -> Option<u32> {
        self.cache.lock().unwrap().apps.get(&id).and_then(|c| c.pid)
    }

    fn spawn_time(&self, id: AppId) -> Option<std::time::Instant> {
        self.cache.lock().unwrap().apps.get(&id).and_then(|c| c.spawned_at)
    }

    /// Try to recover the original `cmd` + `args` for `id` from the inflight
    /// stash; the session falls back to the concrete `LocalAppHost` first and
    /// only asks here if that didn't match.
    fn launch_cmd(&self, id: AppId) -> Option<(String, Vec<String>)> {
        let c = self.cache.lock().unwrap();
        let entry = c.apps.get(&id)?;
        let cmd = entry.cmd.clone()?;
        let args = entry.args.clone().unwrap_or_default();
        Some((cmd, args))
    }

    /// Best effort. Only for a stop that somebody confirmed: it writes the note
    /// that the app server asks for, for this process too, which may be next.
    fn shutdown_host(&mut self) {
        use crate::stopnote::{write, Run};
        let both: Vec<Run> = Run::of(std::process::id()).into_iter().chain(Run::behind(&self.writer)).collect();
        if let Err(e) = write(&self.dir, &both) {
            crate::dbg_log(&format!("daemon: could not note that the stop is confirmed: {e}"));
        }
        let _ = send(&mut self.writer, &HostReq::Shutdown);
    }

    fn cursor(&self, id: AppId) -> Option<(u16, u16)> {
        self.cache.lock().unwrap().apps.get(&id).and_then(|c| c.cursor)
    }

    fn bracketed_paste(&self, id: AppId) -> bool {
        self.cache.lock().unwrap().apps.get(&id).map(|c| c.bracketed_paste).unwrap_or(false)
    }

    fn scroll_offset(&self, id: AppId) -> u32 {
        self.cache.lock().unwrap().apps.get(&id).map(|c| c.scroll_offset).unwrap_or(0)
    }
    fn mouse_mode(&self, id: AppId) -> crate::mouse::AppMouse {
        self.cache.lock().unwrap().apps.get(&id).map(|c| c.mouse).unwrap_or_default()
    }

    fn title(&self, id: AppId) -> Option<String> {
        self.cache.lock().unwrap().apps.get(&id).and_then(|c| c.title.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wait for the wake itself, not for a moment, so a slow machine cannot fail it.
    fn woken(waiter: &crate::apphost::wake::Waiter) -> bool {
        waiter.wait_until(std::time::Instant::now() + std::time::Duration::from_secs(10));
        waiter.is_set()
    }

    /// The desktop loop sleeps, so each event of the app server and the end of
    /// the connection have to wake it.
    #[test]
    fn each_event_and_the_lost_connection_wake_the_desktop() {
        let dir = std::env::temp_dir().join(format!("tuiui-wake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let (go, step) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let mut s = listener.accept().unwrap().0;
            send(&mut s, &HostEvt::Roster { apps: vec![], proto: 12, build: None }).unwrap();
            step.recv().unwrap();
            send(&mut s, &HostEvt::SpawnFailed { req_id: 77, error: "x".into() }).unwrap();
            step.recv().unwrap();
        });
        let wakers = Wakers::default();
        let waiter = wakers.register();
        waiter.clear();
        let mut host = RemoteAppHost::connect(&path).unwrap();
        host.wake_on_change(&wakers);
        assert!(waiter.is_set(), "what came before anybody could be woken");

        waiter.clear();
        let before = host.change_count();
        go.send(()).unwrap();
        assert!(woken(&waiter), "an event of the app server");
        assert_ne!(host.change_count(), before, "woken before the event was there");

        waiter.clear();
        go.send(()).unwrap();
        assert!(woken(&waiter), "the lost connection");
        assert!(host.connection_lost(), "woken before the end was there");
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
    use crate::apphost::AppHost;

    /// A stand-in app server of protocol `proto`. Returns the desktop's side and
    /// the server's side of the connection, after the roster.
    fn stand_in(name: &str, proto: u32) -> (RemoteAppHost, BufReader<UnixStream>) {
        let dir = std::env::temp_dir().join(format!("tuiui-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            let apps = vec![crate::apphost::proto::RosterEntry { app: 1, meta: vec![], pid: None }];
            send(&mut stream, &HostEvt::Roster { apps, proto, build: None }).unwrap();
            stream
        });
        let host = RemoteAppHost::connect(&path).unwrap();
        let stream = server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (host, BufReader::new(stream))
    }

    fn frame(grid: CellBuffer, rows: Option<Rows>) -> HostEvt {
        HostEvt::Frame {
            app: 1, grid, placements: vec![], images: vec![], alive: true, mouse: Default::default(), bells: 0,
            clip: None, title: None, cursor: None, bracketed_paste: false, scroll_offset: 0, rows,
        }
    }

    /// `n` in the first row of a small screen.
    fn picture(n: u32) -> CellBuffer {
        let mut p = CellBuffer::new(20, 4);
        p.write_str(0, (n % 4) as i32, &format!("picture {n}"), crate::cell::Rgba::rgb(1, 2, 3), crate::cell::Rgba::TRANSPARENT);
        p
    }

    fn shows(host: &RemoteAppHost, want: &CellBuffer) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if host.snapshot(AppId(1)).as_ref() == Some(want) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        false
    }

    #[test]
    fn a_lost_picture_is_asked_for_again() {
        let (mut host, mut server) = stand_in("lostrows", PICTURES_PROTO);
        assert!(matches!(recv(&mut server), Ok(Some(HostReq::Pictures { again })) if again.is_empty()));
        let sent = |server: &mut BufReader<UnixStream>, old: Option<u32>, new: u32, seq| {
            let rows = Rows::between(old.map(picture).as_ref(), &picture(new), seq);
            send(server.get_mut(), &frame(CellBuffer::default(), Some(rows))).unwrap();
        };
        sent(&mut server, None, 1, 1);
        sent(&mut server, Some(1), 2, 2);
        assert!(shows(&host, &picture(2)));
        host.ask_for_lost_pictures();
        // Number 3 never arrives. What builds on it must not be drawn.
        sent(&mut server, Some(3), 4, 4);
        let before = host.change_count();
        sent(&mut server, Some(4), 5, 5);
        let end = Instant::now() + Duration::from_secs(5);
        while !host.cache.lock().unwrap().apps[&AppId(1)].lost_rows || host.change_count() == before {
            assert!(Instant::now() < end, "nobody noticed the lost picture");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(host.snapshot(AppId(1)), Some(picture(2)));
        host.ask_for_lost_pictures();
        host.ask_for_lost_pictures();
        assert!(matches!(recv(&mut server), Ok(Some(HostReq::Pictures { again })) if again == [1]));
        sent(&mut server, None, 6, 6);
        assert!(shows(&host, &picture(6)));
        // Asked once only: the next request is this one.
        host.scroll(AppId(1), 1);
        assert!(matches!(recv(&mut server), Ok(Some(HostReq::Scroll { .. }))));
    }

    /// An app server of the version before is not asked, and sends whole grids.
    #[test]
    fn an_older_app_server_is_not_asked_for_rows() {
        let (mut host, mut server) = stand_in("oldrows", PICTURES_PROTO - 1);
        send(server.get_mut(), &frame(picture(1), None)).unwrap();
        assert!(shows(&host, &picture(1)));
        host.ask_for_lost_pictures();
        host.scroll(AppId(1), 1);
        assert!(matches!(recv(&mut server), Ok(Some(HostReq::Scroll { .. }))));
    }

    /// The desktop shows what the app server has, after many small changes.
    #[test]
    fn the_desktop_has_the_same_picture_as_the_app_server() {
        let dir = std::env::temp_dir().join(format!("tuiui-samerows-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let local = Arc::new(Mutex::new(crate::apphost::LocalAppHost::new()));
        let its = local.clone();
        let server = std::thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            crate::apphost::server::server_serve_for_test(&its, stream, &AtomicBool::new(false));
        });
        let mut remote = RemoteAppHost::connect(&path).unwrap();
        let script = "i=0; while [ $i -lt 60 ]; do printf '\\033[3%dm\\033[%d;%dH%d 界é' $((i%8)) $((i%9+1)) $((i%30+1)) $i; i=$((i+1)); sleep 0.01; done; printf '\\033[10;1Hend'; exec sleep 60";
        let id = remote.spawn("sh", &["-c".into(), script.into()], None, 40, 10, None, None).unwrap();
        let ended = |g: &CellBuffer| (0..3).map(|x| g.get(x, 9).unwrap().ch).eq("end".chars());
        let end = Instant::now() + Duration::from_secs(20);
        while !remote.snapshot(id).is_some_and(|g| ended(&g)) {
            assert!(Instant::now() < end, "the last picture did not arrive");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(remote.snapshot(id), local.lock().unwrap().snapshot(id));
        assert!(remote.cache.lock().unwrap().apps[&id].seq.is_some_and(|n| n > 3), "it came as rows, in several pictures");
        remote.kill(id);
        remote.shutdown_host();
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loopback_spawn_and_frame() {
        // Start a server on a throwaway socket inside the per-user dir.
        let path = crate::protocol::socket_dir().join("apphost-test.sock");
        let dir = crate::protocol::socket_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();

        // Minimal server thread: own a LocalAppHost, serve one frontend.
        let server = std::thread::spawn(move || {
            use crate::apphost::LocalAppHost;
            let local = Arc::new(Mutex::new(LocalAppHost::new()));
            let shutdown = std::sync::atomic::AtomicBool::new(false);
            if let Some(Ok(stream)) = listener.incoming().next() {
                crate::apphost::server::server_serve_for_test(&local, stream, &shutdown);
            }
        });

        // Give the listener a moment, then connect a RemoteAppHost.
        std::thread::sleep(Duration::from_millis(50));
        let mut remote = RemoteAppHost::connect(&path).unwrap();
        let id = remote.spawn("cat", &[], None, 40, 10, None, None).expect("spawn over socket");
        // Must report alive IMMEDIATELY (before any frame), or the frontend's
        // per-tick reap_dead would close the brand-new window. (regression guard)
        assert!(remote.is_alive(id), "a freshly spawned app must be alive before its first frame");

        // Poll until a frame for the app arrives with the requested grid size.
        let mut got = false;
        for _ in 0..100 {
            if let Some(g) = remote.snapshot(id) {
                if g.width() == 40 && g.height() == 10 {
                    got = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(got, "expected a frame for the spawned app");
        assert_eq!(remote.cursor(id), Some((0, 0)), "frame cursor must reach the frontend cache");
        assert!(remote.is_alive(id));

        remote.kill(id);
        remote.shutdown_host();
        let _ = std::fs::remove_file(&path);
        let _ = server.join();
    }

    /// Keyboard scrollback reads the app's real offset from the frame cache:
    /// a scroll over the socket must come back as `scroll_offset`, and the
    /// apphost clamps it to the history it actually has.
    #[test]
    fn loopback_scroll_offset_reaches_the_frontend() {
        let path = crate::protocol::socket_dir().join("apphost-scroll-test.sock");
        std::fs::create_dir_all(crate::protocol::socket_dir()).unwrap();
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let local = Arc::new(Mutex::new(crate::apphost::LocalAppHost::new()));
            let shutdown = std::sync::atomic::AtomicBool::new(false);
            if let Some(Ok(stream)) = listener.incoming().next() {
                crate::apphost::server::server_serve_for_test(&local, stream, &shutdown);
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        let mut remote = RemoteAppHost::connect(&path).unwrap();
        // 30 lines in a 10-row screen: 21 lines of history (plus the prompt row).
        let id = remote.spawn("sh", &["-c".into(), "seq 1 30; exec cat".into()], None, 40, 10, None, None).unwrap();
        let wait_offset = |remote: &RemoteAppHost, want: u32| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while remote.scroll_offset(id) != want && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            remote.scroll_offset(id)
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !remote.snapshot(id).is_some_and(|g| (0..g.width()).any(|x| g.get(x, 0).is_some_and(|c| c.ch == '2')))
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(remote.scroll_offset(id), 0, "live before scrolling");
        remote.scroll(id, 5);
        assert_eq!(wait_offset(&remote, 5), 5, "scroll back reaches the cache");
        remote.scroll(id, 1000);
        assert_eq!(wait_offset(&remote, 21), 21, "offset is clamped to the real history");
        remote.scroll(id, -1000);
        assert_eq!(wait_offset(&remote, 0), 0, "back to live");
        remote.kill(id);
        remote.shutdown_host();
        let _ = std::fs::remove_file(&path);
        let _ = server.join();
    }

    /// A CLI that sends `Input` and exits must still have its input applied,
    /// even if the apphost fails to write a frame to it first (`tuiui send`
    /// watches an app for its paste mode, then writes and leaves). The server
    /// used to drop the connection on that write error with the input unread.
    #[test]
    fn input_from_a_peer_that_stopped_reading_is_still_applied() {
        use crate::apphost::proto::{send, HostReq};
        use crate::apphost::{AppHost, LocalAppHost};
        let path = crate::protocol::socket_dir().join(format!("apphost-gone-{}.sock", std::process::id()));
        std::fs::create_dir_all(crate::protocol::socket_dir()).unwrap();
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let local = Arc::new(Mutex::new(LocalAppHost::new()));
        let sh = |c: &str| vec!["-c".to_string(), c.to_string()];
        let id = local.lock().unwrap().spawn("sh", &sh("stty -echo; echo ready; exec cat -v"), None, 40, 10, None, None).unwrap();
        let srv_local = local.clone();
        let server = std::thread::spawn(move || {
            let shutdown = std::sync::atomic::AtomicBool::new(false);
            if let Some(Ok(stream)) = listener.incoming().next() {
                crate::apphost::server::server_serve_for_test(&srv_local, stream, &shutdown);
            }
        });
        let mut s = std::os::unix::net::UnixStream::connect(&path).unwrap();
        // Ask for frames, then stop reading: the server's next frame write fails.
        send(&mut s, &HostReq::Watch { apps: vec![id.0] }).unwrap();
        s.shutdown(std::net::Shutdown::Read).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let _ = send(&mut s, &HostReq::Input { app: id.0, bytes: b"after-gone\r".to_vec(), req_id: 0 });
        drop(s);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut seen = String::new();
        while std::time::Instant::now() < deadline {
            seen = local.lock().unwrap().read_text(id, 0, 10).map(|(l, _)| l.join("\n")).unwrap_or_default();
            if seen.contains("after-gone") {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        local.lock().unwrap().kill(id);
        let _ = std::fs::remove_file(&path);
        assert!(seen.contains("after-gone"), "input from a closed peer was dropped; screen: {seen}");
        let _ = server.join();
    }

    /// `tuiui ps` / `tuiui kill-app` depend on `ListApps` round-tripping
    /// correctly through a real server connection. Spawn 3 apps, list, assert
    /// the apphost reports 3 rows with the expected fields.
    #[test]
    fn loopback_list_apps_round_trip() {
        use crate::apphost::proto::{send, HostEvt, HostReq};
        use std::io::BufReader;

        let path = crate::protocol::socket_dir().join("apphost-list-test.sock");
        let dir = crate::protocol::socket_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();

        let server = std::thread::spawn(move || {
            use crate::apphost::LocalAppHost;
            let local = Arc::new(Mutex::new(LocalAppHost::new()));
            let shutdown = std::sync::atomic::AtomicBool::new(false);
            if let Some(Ok(stream)) = listener.incoming().next() {
                crate::apphost::server::server_serve_for_test(&local, stream, &shutdown);
            }
        });

        std::thread::sleep(Duration::from_millis(50));
        let mut writer = UnixStream::connect(&path).unwrap();
        let mut r = BufReader::new(writer.try_clone().unwrap());

        // Spawn three apps, then ask for the list. The server processes
        // commands synchronously, so by the time we read AppList all three
        // apps are registered with the shared LocalAppHost.
        for i in 1..=3u64 {
            send(
                &mut writer,
                &HostReq::Spawn {
                    req_id: i,
                    // Long-lived sleep so the child is alive when we read
                    // the AppList. `true` exits instantly and trips
                    // is_alive.
                    cmd: "sh".into(),
                    args: vec!["-c".into(), "sleep 30".into()],
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    env: vec![],
                    tmux: None,
                },
            )
            .unwrap();
        }
        send(&mut writer, &HostReq::ListApps).unwrap();

        // A background reader drains the apphost's frame stream so the
        // server's `send` never blocks on a full kernel buffer. We pass the
        // AppList back through a oneshot channel and ignore everything else.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || loop {
            match crate::apphost::proto::recv::<HostEvt, _>(&mut r) {
                Ok(Some(HostEvt::AppList { apps })) => {
                    let _ = tx.send(apps);
                    // Keep reading: server will continue pushing Frames until
                    // we close the socket. Ignore them.
                }
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => break,
            }
        });
        let apps = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("timeout waiting for AppList");
        assert_eq!(apps.len(), 3, "expected 3 rows, got {apps:?}");
        for a in &apps {
            assert_eq!(a.cmd, "sh");
            assert!(a.pid.is_some(), "spawned app must have a pid");
            assert!(a.alive, "freshly spawned sh -c sleep 30 should be alive");
            assert_eq!(a.cols, 80);
            assert_eq!(a.rows, 24);
        }

        // Tell the apphost to shut down; the background reader will hit EOF
        // and exit, the server returns, the thread joins.
        crate::stopnote::write(path.parent().unwrap(), &[crate::stopnote::Run::of(std::process::id()).unwrap()]).unwrap();
        send(&mut writer, &HostReq::Shutdown).unwrap();
        drop(writer);
        let _ = std::fs::remove_file(&path);
        let _ = server.join();
    }

    /// `ReadText` returns scrollback (not just the viewport) as plain lines,
    /// numbered from the oldest retained line, replying only to the asker.
    #[test]
    fn loopback_read_text_scrollback() {
        use crate::apphost::proto::{send, HostEvt, HostReq};
        use std::io::BufReader;

        // A private dir per run (not the shared per-user socket dir), removed
        // by the guard even if an assertion fails.
        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
        let dir = DirGuard(std::env::temp_dir().join(format!("tuiui-rt-{}-{nanos}", std::process::id())));
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::set_permissions(&dir.0, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let path = dir.0.join("apphost.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            use crate::apphost::LocalAppHost;
            let local = Arc::new(Mutex::new(LocalAppHost::new()));
            let shutdown = std::sync::atomic::AtomicBool::new(false);
            if let Some(Ok(stream)) = listener.incoming().next() {
                crate::apphost::server::server_serve_for_test(&local, stream, &shutdown);
            }
        });

        std::thread::sleep(Duration::from_millis(50));
        let mut writer = UnixStream::connect(&path).unwrap();
        let mut r = BufReader::new(writer.try_clone().unwrap());
        send(
            &mut writer,
            &HostReq::Spawn {
                req_id: 1,
                cmd: "sh".into(),
                args: vec!["-c".into(), "seq 1 200; sleep 5".into()],
                cwd: None,
                cols: 20,
                rows: 5,
                env: vec![],
                tmux: None,
            },
        )
        .unwrap();

        // Reader thread: forward Spawned and Text events, drop the rest.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || loop {
            match crate::apphost::proto::recv::<HostEvt, _>(&mut r) {
                Ok(Some(e @ (HostEvt::Spawned { .. } | HostEvt::Text { .. }))) => {
                    let _ = tx.send(e);
                }
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => break,
            }
        });
        let app = match rx.recv_timeout(Duration::from_secs(3)).expect("Spawned") {
            HostEvt::Spawned { app, .. } => app,
            other => panic!("expected Spawned, got {other:?}"),
        };

        // Poll until the output has landed (total reaches the 200 lines).
        let mut got: Option<(Vec<String>, u32)> = None;
        for i in 0..100u64 {
            send(&mut writer, &HostReq::ReadText { req_id: 100 + i, app, from: 0, count: 50 }).unwrap();
            if let Ok(HostEvt::Text { app: a, lines, total, .. }) = rx.recv_timeout(Duration::from_secs(2)) {
                assert_eq!(a, app);
                if total >= 200 {
                    got = Some((lines, total));
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let (lines, total) = got.expect("scrollback never reached 200 lines");
        assert!(total >= 200, "total {total}");
        assert_eq!(lines.len(), 50, "count honoured");
        let want: Vec<String> = (1..=50).map(|n| n.to_string()).collect();
        assert_eq!(lines, want, "lines 1..50 in order, from the oldest line");

        // Out of range: empty lines, real total, no error.
        send(&mut writer, &HostReq::ReadText { req_id: 7, app, from: 1_000_000, count: 10 }).unwrap();
        match rx.recv_timeout(Duration::from_secs(2)).expect("Text") {
            HostEvt::Text { req_id, lines, total: t, .. } => {
                assert_eq!(req_id, 7);
                assert!(lines.is_empty());
                assert!(t >= 200);
            }
            other => panic!("expected Text, got {other:?}"),
        }

        // Unknown app: empty and total 0.
        send(&mut writer, &HostReq::ReadText { req_id: 8, app: 9999, from: 0, count: 10 }).unwrap();
        match rx.recv_timeout(Duration::from_secs(2)).expect("Text") {
            HostEvt::Text { req_id, app: a, lines, total } => {
                assert_eq!((req_id, a, total), (8, 9999, 0));
                assert!(lines.is_empty());
            }
            other => panic!("expected Text, got {other:?}"),
        }

        crate::stopnote::write(path.parent().unwrap(), &[crate::stopnote::Run::of(std::process::id()).unwrap()]).unwrap();
        send(&mut writer, &HostReq::Shutdown).unwrap();
        drop(writer);
        let _ = std::fs::remove_file(&path);
        let _ = server.join();
    }

    /// Regression: when the apphost returns `SpawnFailed` for a spawn, the
    /// `inflight` map must clear the (cmd, args) entry — otherwise the next
    /// successful spawn that re-uses the same `req_id` (e.g. after a wrap)
    /// would briefly see stale cmd/args in the cache. The bug was that the
    /// `SpawnFailed` arm of `apply_evt` only cleared `pending`, leaking the
    /// inflight entry until the apphost disconnected.
    #[test]
    fn spawn_failure_clears_inflight() {
        let path = crate::protocol::socket_dir().join("apphost-fail-test.sock");
        let dir = crate::protocol::socket_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();

        let server = std::thread::spawn(move || {
            use crate::apphost::LocalAppHost;
            let local = Arc::new(Mutex::new(LocalAppHost::new()));
            let shutdown = std::sync::atomic::AtomicBool::new(false);
            if let Some(Ok(stream)) = listener.incoming().next() {
                crate::apphost::server::server_serve_for_test(&local, stream, &shutdown);
            }
        });

        std::thread::sleep(Duration::from_millis(50));
        let mut remote = RemoteAppHost::connect(&path).unwrap();
        // A bogus command path — the apphost will reply with SpawnFailed.
        // (We expect exactly one error, not a panic or hang.)
        let result = remote.spawn("/nonexistent/command/that/never/exists", &[], None, 80, 24, None, None);
        assert!(result.is_err(), "spawn of a missing binary must fail");
        // And a second, different failing spawn should also work — meaning
        // the first failure's bookkeeping was cleaned up and didn't block
        // the next request (no req_id collision, no leaked inflight).
        let result2 = remote.spawn("/also/nonexistent", &[], None, 80, 24, None, None);
        assert!(result2.is_err(), "second failing spawn must also be reported cleanly");

        // Ask the apphost to shut down so the server thread returns cleanly
        // (dropping the remote's writer would also work, but a 16ms tick in
        // the server's frame-push loop can occasionally race with the reader
        // thread on close — sending Shutdown is deterministic).
        remote.shutdown_host();
        drop(remote);
        let _ = std::fs::remove_file(&path);
        let _ = server.join();
    }

    /// v3 multi-frontend: while one frontend (the "desktop") stays connected
    /// and streaming, a second connection must still get its roster and an
    /// `AppList` (carrying the desktop's meta and the app's OSC title), a
    /// viewer watching one app gets only that app's frames, and `Gone` reaches
    /// every connection.
    #[test]
    fn second_frontend_lists_apps_while_first_is_connected() {
        use crate::apphost::proto::{recv, send, HostEvt, HostReq};
        let dir = crate::protocol::socket_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("apphost-multi-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = crate::rebind::RebindListener::bind(&path, "apphost").unwrap();
        let local: crate::apphost::server::SharedHost = Arc::new(Mutex::new(crate::apphost::LocalAppHost::new()));
        let server = {
            let local = local.clone();
            std::thread::spawn(move || crate::apphost::server::serve(&listener, &local))
        };

        let mut desktop = RemoteAppHost::connect(&path).unwrap();
        let titled = desktop
            .spawn("sh", &["-c".into(), "printf '\\033]2;✳ Probe\\007'; sleep 30".into()], None, 40, 10, None, None)
            .unwrap();
        let other = desktop.spawn("sh", &["-c".into(), "sleep 30".into()], None, 40, 10, None, None).unwrap();
        desktop.set_meta(titled, br#"{"title":"Win"}"#.to_vec());
        // The desktop's cache learns the OSC title from the frame stream.
        let mut got_title = false;
        for _ in 0..150 {
            if desktop.title(titled).as_deref() == Some("✳ Probe") {
                got_title = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(got_title, "Frame.title must reach the frontend");

        // A `tuiui ps`-style second connection, with the desktop still attached.
        let mut ps = UnixStream::connect(&path).unwrap();
        ps.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut r = BufReader::new(ps.try_clone().unwrap());
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Roster { apps, proto, .. } => {
                assert_eq!(proto, crate::apphost::proto::PROTO_VERSION);
                assert_eq!(apps.len(), 2);
                assert!(apps.iter().all(|a| a.pid.is_some()), "roster carries pids");
            }
            other => panic!("expected roster, got {other:?}"),
        }
        send(&mut ps, &HostReq::Watch { apps: vec![] }).unwrap();
        // The desktop's SetMeta is applied by its own connection thread, while
        // the title above came from the frame thread, so the first listing can
        // race ahead of the meta. Re-list until it lands (bounded).
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let row = loop {
            send(&mut ps, &HostReq::ListApps).unwrap();
            let list = loop {
                match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
                    HostEvt::AppList { apps } => break apps,
                    _ => continue,
                }
            };
            let row = list.into_iter().find(|a| a.app == titled.0).expect("titled app listed");
            if !row.meta.is_empty() || std::time::Instant::now() >= deadline {
                break row;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(row.meta, br#"{"title":"Win"}"#.to_vec());
        assert_eq!(row.title.as_deref(), Some("✳ Probe"));
        drop(r);
        drop(ps);

        // A viewer of one app: only its frames arrive.
        let mut view = UnixStream::connect(&path).unwrap();
        view.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut vr = BufReader::new(view.try_clone().unwrap());
        let _roster = recv::<HostEvt, _>(&mut vr).unwrap();
        send(&mut view, &HostReq::Watch { apps: vec![other.0] }).unwrap();
        // Frames for both may race the Watch on the first tick; after a
        // resize of `other` we must see its frame, and kill → Gone.
        std::thread::sleep(Duration::from_millis(100));
        desktop.resize(other, 30, 8);
        let mut saw_resized = false;
        for _ in 0..50 {
            match recv::<HostEvt, _>(&mut vr) {
                Ok(Some(HostEvt::Frame { app, grid, .. })) if app == other.0 && grid.width() == 30 => {
                    saw_resized = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(saw_resized, "viewer gets the watched app's frames");
        desktop.kill(other);
        let mut saw_gone = false;
        for _ in 0..200 {
            match recv::<HostEvt, _>(&mut vr) {
                Ok(Some(HostEvt::Gone { app, .. })) if app == other.0 => {
                    saw_gone = true;
                    break;
                }
                Ok(Some(HostEvt::Frame { app, .. })) => assert_eq!(app, other.0, "viewer only gets watched frames"),
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(saw_gone, "viewer is told the watched app is gone");
        // ...and so is the desktop (whichever thread reaped it).
        let mut desktop_gone = false;
        for _ in 0..100 {
            if !desktop.is_alive(other) {
                desktop_gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(desktop_gone, "desktop also learns the app is gone");

        desktop.kill(titled);
        desktop.shutdown_host();
        let _ = server.join();
        let _ = std::fs::remove_file(&path);
    }
    /// A peer that sends a 17 MiB line with no newline gets ITS connection
    /// closed (the cap is 16 MiB); another connection keeps being served.
    #[test]
    fn oversized_line_closes_only_that_connection() {
        use crate::apphost::proto::{recv, HostEvt};
        use std::io::{BufReader, Read, Write};

        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
        let dir = DirGuard(std::env::temp_dir().join(format!("tuiui-cap-{}-{nanos}", std::process::id())));
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::set_permissions(&dir.0, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let path = dir.0.join("apphost.sock");
        let listener = crate::rebind::RebindListener::bind(&path, "apphost").unwrap();
        let local: crate::apphost::server::SharedHost = Arc::new(Mutex::new(crate::apphost::LocalAppHost::new()));
        {
            let local = local.clone();
            // Detached: the guard removes the socket dir; the server thread
            // dies with the test process.
            std::thread::spawn(move || crate::apphost::server::serve(&listener, &local));
        }
        std::thread::sleep(Duration::from_millis(50));

        // The hostile peer: 17 MiB, no newline. Written from a thread so a
        // full socket buffer can never hang the test.
        let mut bad = UnixStream::connect(&path).unwrap();
        bad.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut bad_w = bad.try_clone().unwrap();
        std::thread::spawn(move || {
            let chunk = vec![b'x'; 1 << 20];
            for _ in 0..17 {
                if bad_w.write_all(&chunk).is_err() {
                    return; // the server closed on us: expected
                }
            }
        });
        // It must see EOF or an error (the roster arrives first, then close).
        let mut sink = [0u8; 4096];
        let deadline = std::time::Instant::now() + Duration::from_secs(25);
        let closed = loop {
            match bad.read(&mut sink) {
                Ok(0) => break true,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break false,
                Err(_) => break true,
            }
            if std::time::Instant::now() > deadline {
                break false;
            }
        };
        assert!(closed, "the oversized connection must be closed");

        // A second connection is still served.
        let good = UnixStream::connect(&path).unwrap();
        good.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut gr = BufReader::new(good.try_clone().unwrap());
        match recv::<HostEvt, _>(&mut gr) {
            Ok(Some(HostEvt::Roster { .. })) => {}
            other => panic!("second connection should get a Roster, got {other:?}"),
        }
    }

    /// tsk-cednkh: the exit code survives the TRAP. `collect_frames` lets the
    /// FIRST connection that notices reap the app; every other connection sends
    /// `Gone` for an id that is simply missing. This is the daemon's case: it
    /// connects SECOND, so a `tuiui view` or another client may reap first and
    /// the daemon would lose the code. The apphost must remember the code of an
    /// app that exited by itself, and the second connection's `Gone` must carry
    /// it. A deliberate stop (`Kill`) reports no code, even on the reaper.
    #[test]
    fn exit_code_survives_second_connection_reaping() {
        use crate::apphost::proto::{recv, HostEvt};
        let dir = crate::protocol::socket_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("apphost-exit-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = crate::rebind::RebindListener::bind(&path, "apphost").unwrap();
        let local: crate::apphost::server::SharedHost = Arc::new(Mutex::new(crate::apphost::LocalAppHost::new()));
        let server = {
            let local = local.clone();
            std::thread::spawn(move || crate::apphost::server::serve(&listener, &local))
        };

        // First connection: spawns the apps and stays attached (its reader thread
        // keeps the connection alive), so its tick reaps the apps when they exit.
        let mut first = RemoteAppHost::connect(&path).unwrap();
        let app = first
            .spawn("sh", &["-c".into(), "sleep 0.3; exit 3".into()], None, 40, 10, None, None)
            .unwrap();
        let app2 = first
            .spawn("sh", &["-c".into(), "sleep 30".into()], None, 40, 10, None, None)
            .unwrap();

        // Second connection (the daemon's seat watcher): connects AFTER the apps
        // are up. It never sends `Watch`, so it watches all apps and tracks them
        // in `known`; it must be told `Gone` for each, with the exit code.
        let second = UnixStream::connect(&path).unwrap();
        second.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut sr = BufReader::new(second.try_clone().unwrap());
        match recv::<HostEvt, _>(&mut sr).unwrap().unwrap() {
            HostEvt::Roster { .. } => {}
            other => panic!("second connection should get a Roster, got {other:?}"),
        }

        // The self-exiting app: the first connection reaps it; the second must
        // still carry the exit code from the host's memory.
        let mut got_exit: Option<Option<u32>> = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while got_exit.is_none() && std::time::Instant::now() < deadline {
            match recv::<HostEvt, _>(&mut sr) {
                Ok(Some(HostEvt::Gone { app: ga, exit })) if ga == app.0 => {
                    got_exit = Some(exit);
                    break;
                }
                Ok(Some(HostEvt::Frame { .. })) => continue,
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => break,
            }
        }
        assert_eq!(got_exit, Some(Some(3)), "second connection must carry the exit code");

        // A deliberate stop reports no code, even on the connection that reaps.
        first.kill(app2);
        let mut got_kill: Option<Option<u32>> = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while got_kill.is_none() && std::time::Instant::now() < deadline {
            match recv::<HostEvt, _>(&mut sr) {
                Ok(Some(HostEvt::Gone { app: ga, exit })) if ga == app2.0 => {
                    got_kill = Some(exit);
                    break;
                }
                Ok(Some(HostEvt::Frame { .. })) => continue,
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => break,
            }
        }
        assert_eq!(got_kill, Some(None), "a deliberate stop reports no code");

        first.shutdown_host();
        let _ = server.join();
        let _ = std::fs::remove_file(&path);
    }

    /// tsk-cwqmjh item 1 (RED): a respawn must be broadcast to EVERY connection
    /// BEFORE the new run's first frame. A second connection watching the app
    /// must see `HostEvt::Respawned` for it (unsolicited, `req_id: 0`) before
    /// any frame of the new run. Today the reply goes only to the requesting
    /// connection, so the watcher just sees the new run's frames.
    #[test]
    fn respawn_broadcasts_to_other_connections_before_the_new_run_frame() {
        use crate::apphost::proto::{recv, send, HostEvt, HostReq};
        let dir = crate::protocol::socket_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
        let path = dir.join(format!("apphost-respawn-bcast-{}-{nanos}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = crate::rebind::RebindListener::bind(&path, "apphost").unwrap();
        let local: crate::apphost::server::SharedHost = Arc::new(Mutex::new(crate::apphost::LocalAppHost::new()));
        let server = {
            let local = local.clone();
            std::thread::spawn(move || crate::apphost::server::serve(&listener, &local))
        };
        std::thread::sleep(Duration::from_millis(50));

        // The "desktop": spawns the app (RemoteAppHost has no respawn, and the
        // `tuiui restart` CLI talks over its own raw connection anyway).
        let mut desktop = RemoteAppHost::connect(&path).unwrap();
        let app = desktop.spawn("sh", &["-c".into(), "sleep 30".into()], None, 40, 10, None, None).unwrap();
        // Wait for the original run's first frame to be cached.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while desktop.snapshot(app).is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(desktop.snapshot(app).is_some(), "the app must produce a first frame");

        // The observer: watches everything, takes ONE frame of the (static)
        // original run, then waits for the respawn signal.
        let mut obs = UnixStream::connect(&path).unwrap();
        obs.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut or = BufReader::new(obs.try_clone().unwrap());
        match recv::<HostEvt, _>(&mut or).unwrap().unwrap() {
            HostEvt::Roster { .. } => {}
            other => panic!("expected roster, got {other:?}"),
        }
        send(&mut obs, &HostReq::Watch { apps: vec![app.0] }).unwrap();
        // Drain the original run's frame (the app is a static `sleep 30`, so no
        // further frame can arrive until the respawn swaps the child).
        match recv::<HostEvt, _>(&mut or).unwrap().unwrap() {
            HostEvt::Frame { app: fa, .. } => assert_eq!(fa, app.0),
            other => panic!("expected the original frame, got {other:?}"),
        }

        // The responder: a raw connection asking for the respawn, like
        // `tuiui restart`. It must still get its own reply (req_id 99).
        let mut resp = UnixStream::connect(&path).unwrap();
        resp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut rr = BufReader::new(resp.try_clone().unwrap());
        match recv::<HostEvt, _>(&mut rr).unwrap().unwrap() {
            HostEvt::Roster { .. } => {}
            other => panic!("expected roster, got {other:?}"),
        }
        send(
            &mut resp,
            &HostReq::Respawn {
                req_id: 99,
                app: app.0,
                cmd: Some("sh".into()),
                args: Some(vec!["-c".into(), "sleep 30".into()]),
                cwd: None,
                env: vec![],
                tmux: None,
            },
        )
        .unwrap();
        let mut got_reply = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !got_reply && std::time::Instant::now() < deadline {
            match recv::<HostEvt, _>(&mut rr) {
                Ok(Some(HostEvt::Respawned { req_id, app: ra, .. })) if req_id == 99 && ra == app.0 => got_reply = true,
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(got_reply, "the requesting connection must still get its Respawned reply");

        // The observer must see the broadcast BEFORE the new run's frame. On the
        // old head no broadcast exists: the next event is the new run's frame.
        let mut saw_bcast = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !saw_bcast && std::time::Instant::now() < deadline {
            match recv::<HostEvt, _>(&mut or) {
                Ok(Some(HostEvt::Respawned { req_id, app: ra, pid })) if ra == app.0 => {
                    assert_eq!(req_id, 0, "the broadcast is unsolicited: req_id 0, not a request's id");
                    assert!(pid.is_some(), "the broadcast carries the new child's pid");
                    saw_bcast = true;
                }
                Ok(Some(HostEvt::Frame { app: fa, .. })) if fa == app.0 => {
                    panic!("the new run's frame arrived with no Respawned broadcast before it");
                }
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => break,
            }
        }
        assert!(saw_bcast, "a respawn must be broadcast to every connection");

        desktop.shutdown_host();
        let _ = server.join();
        let _ = std::fs::remove_file(&path);
    }

    /// tsk-cwqmjh item 1 (guard, forward-compat): an unsolicited `Respawned`
    /// broadcast (`req_id: 0`) must not complete another request. A frontend
    /// with a `ReadText` out matches its reply by `req_id` and ignores a
    /// broadcast that arrives meanwhile. On an old head no broadcast exists, so
    /// this passes trivially; it guards the new wire for pre-change readers.
    #[test]
    fn unsolicited_respawned_does_not_complete_another_request() {
        use crate::apphost::proto::{recv, send, HostEvt, HostReq};
        let dir = crate::protocol::socket_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
        let path = dir.join(format!("apphost-respawn-guard-{}-{nanos}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = crate::rebind::RebindListener::bind(&path, "apphost").unwrap();
        let local: crate::apphost::server::SharedHost = Arc::new(Mutex::new(crate::apphost::LocalAppHost::new()));
        let server = {
            let local = local.clone();
            std::thread::spawn(move || crate::apphost::server::serve(&listener, &local))
        };
        std::thread::sleep(Duration::from_millis(50));

        let mut desktop = RemoteAppHost::connect(&path).unwrap();
        let app = desktop.spawn("sh", &["-c".into(), "sleep 30".into()], None, 40, 10, None, None).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while desktop.snapshot(app).is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }

        // The reader: one `ReadText` out, matched by req_id like any frontend.
        let mut rd = UnixStream::connect(&path).unwrap();
        rd.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut rr = BufReader::new(rd.try_clone().unwrap());
        match recv::<HostEvt, _>(&mut rr).unwrap().unwrap() {
            HostEvt::Roster { .. } => {}
            other => panic!("expected roster, got {other:?}"),
        }
        send(&mut rd, &HostReq::Watch { apps: vec![] }).unwrap();
        send(&mut rd, &HostReq::ReadText { req_id: 5, app: app.0, from: 0, count: 5 }).unwrap();

        // A second connection respawns the app while the ReadText is out.
        let mut resp = UnixStream::connect(&path).unwrap();
        resp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut pr = BufReader::new(resp.try_clone().unwrap());
        match recv::<HostEvt, _>(&mut pr).unwrap().unwrap() {
            HostEvt::Roster { .. } => {}
            other => panic!("expected roster, got {other:?}"),
        }
        send(
            &mut resp,
            &HostReq::Respawn {
                req_id: 99,
                app: app.0,
                cmd: Some("sh".into()),
                args: Some(vec!["-c".into(), "sleep 30".into()]),
                cwd: None,
                env: vec![],
                tmux: None,
            },
        )
        .unwrap();
        let mut got_reply = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !got_reply && std::time::Instant::now() < deadline {
            match recv::<HostEvt, _>(&mut pr) {
                Ok(Some(HostEvt::Respawned { req_id, app: ra, .. })) if req_id == 99 && ra == app.0 => got_reply = true,
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(got_reply, "the respawn must have happened");

        // The reader must get its Text{req_id:5} reply, and any Respawned it
        // sees in the meantime must NOT carry req_id 5 (it would complete the
        // wrong request).
        let mut got_text = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !got_text && std::time::Instant::now() < deadline {
            match recv::<HostEvt, _>(&mut rr) {
                Ok(Some(HostEvt::Respawned { req_id, app: ra, .. })) if ra == app.0 => {
                    assert_ne!(req_id, 5, "an unsolicited broadcast must not complete the ReadText");
                }
                Ok(Some(HostEvt::Text { req_id, app: ta, .. })) if req_id == 5 && ta == app.0 => got_text = true,
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => break,
            }
        }
        assert!(got_text, "the ReadText reply must still arrive");

        desktop.shutdown_host();
        let _ = server.join();
        let _ = std::fs::remove_file(&path);
    }

}
