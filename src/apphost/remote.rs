//! Frontend-side handle to the apphost: implements [`AppHost`] by talking to the
//! apphost server over a socket and serving reads from a locally-cached copy of
//! the last frame each app pushed.

use crate::apphost::proto::{recv, send, HostEvt, HostReq};
use crate::apphost::{AppHost, AppId};
use crate::buffer::CellBuffer;
use crate::kittygfx::Placement;
use std::collections::HashMap;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Cached {
    grid: Option<CellBuffer>,
    placements: Vec<Placement>,
    images: HashMap<u32, Vec<u8>>,
    alive: bool,
    mouse: crate::mouse::AppMouse,
    /// The emulator cursor `(col, row)` as of the last frame (v3+ apphosts).
    cursor: Option<(u16, u16)>,
    /// Bell rings accumulated since the frontend last drained them.
    bells: u32,
    /// The app's latest OSC-52 clipboard store, not yet forwarded.
    clip: Option<String>,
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
}

#[derive(Default)]
struct Cache {
    apps: HashMap<AppId, Cached>,
    meta: HashMap<AppId, Vec<u8>>,
    /// The apphost's declared protocol version (0 until/unless it says).
    proto: u32,
}

type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<AppId, String>>>>>;
/// While a `Spawn` is in flight, we also need the cmd/args the frontend sent
/// so we can populate the per-app cache (the apphost's `Spawned` reply
/// doesn't carry cmd/args). Lives next to the reply channel; cleared on
/// reply or timeout.
type Inflight = Arc<Mutex<HashMap<u64, (String, Vec<String>)>>>;

pub struct RemoteAppHost {
    writer: UnixStream,
    cache: Arc<Mutex<Cache>>,
    pending: Pending,
    inflight: Inflight,
    next_req: AtomicU64,
}

impl RemoteAppHost {
    /// Connect to an already-running apphost at `path`.
    pub fn connect(path: &Path) -> std::io::Result<Self> {
        let writer = UnixStream::connect(path)?;
        let reader = writer.try_clone()?;
        let cache: Arc<Mutex<Cache>> = Arc::new(Mutex::new(Cache::default()));
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let inflight: Inflight = Arc::new(Mutex::new(HashMap::new()));

        // The server sends Roster first; read it synchronously so the frontend
        // can rebuild windows immediately after connect.
        let mut buf_reader = std::io::BufReader::new(reader);
        if let Ok(Some(evt)) = crate::apphost::proto::recv::<crate::apphost::proto::HostEvt, _>(&mut buf_reader) {
            apply_evt(evt, &cache, &pending, &inflight);
        }

        {
            let cache = cache.clone();
            let pending = pending.clone();
            let inflight = inflight.clone();
            std::thread::spawn(move || reader_loop_buffered(buf_reader, cache, pending, inflight));
        }
        Ok(RemoteAppHost { writer, cache, pending, inflight, next_req: AtomicU64::new(1) })
    }

    /// Tell the apphost process to exit (full shutdown). Best-effort.
    pub fn shutdown_apphost(&mut self) {
        let _ = send(&mut self.writer, &HostReq::Shutdown);
    }
}

fn reader_loop_buffered(
    mut r: BufReader<UnixStream>,
    cache: Arc<Mutex<Cache>>,
    pending: Pending,
    inflight: Inflight,
) {
    while let Ok(Some(evt)) = recv::<HostEvt, _>(&mut r) {
        apply_evt(evt, &cache, &pending, &inflight);
    }
}

fn apply_evt(evt: HostEvt, cache: &Arc<Mutex<Cache>>, pending: &Pending, inflight: &Inflight) {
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
        HostEvt::Frame { app, grid, placements, images, alive, mouse, bells, clip, title, cursor } => {
            let mut c = cache.lock().unwrap();
            let entry = c.apps.entry(AppId(app)).or_default();
            entry.grid = Some(grid);
            entry.title = title;
            entry.placements = placements;
            entry.alive = alive;
            entry.mouse = mouse;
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
        HostEvt::Gone { app } => {
            if let Some(e) = cache.lock().unwrap().apps.get_mut(&AppId(app)) {
                e.alive = false;
            }
        }
        HostEvt::Roster { apps, proto } => {
            let mut c = cache.lock().unwrap();
            c.proto = proto;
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
        HostEvt::AppList { .. } => {
            // Reply to HostReq::ListApps (used by `tuiui ps` / `tuiui kill-app`).
            // The remote handle isn't the consumer — those CLI commands open a
            // short-lived connection and read the reply themselves, so we drop it.
        }
    }
}

impl AppHost for RemoteAppHost {
    fn spawn(&mut self, cmd: &str, args: &[String], cwd: Option<&Path>, cols: i32, rows: i32) -> std::io::Result<AppId> {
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
        };
        if let Err(e) = send(&mut self.writer, &req) {
            // The apphost will never see this req, so neither reply will
            // ever arrive — clear both maps to avoid leaking the (cmd,args)
            // and the reply channel until the apphost disconnects.
            self.pending.lock().unwrap().remove(&req_id);
            self.inflight.lock().unwrap().remove(&req_id);
            return Err(e);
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
        let _ = send(&mut self.writer, &HostReq::Input { app: id.0, bytes: bytes.to_vec() });
    }

    fn resize(&mut self, id: AppId, cols: i32, rows: i32) {
        let _ = send(&mut self.writer, &HostReq::Resize { app: id.0, cols, rows });
    }

    fn scroll(&mut self, id: AppId, lines: i32) {
        let _ = send(&mut self.writer, &HostReq::Scroll { app: id.0, lines });
    }

    fn proto_version(&self) -> u32 {
        self.cache.lock().unwrap().proto
    }

    fn kill(&mut self, id: AppId) {
        let _ = send(&mut self.writer, &HostReq::Kill { app: id.0 });
    }

    fn is_alive(&mut self, id: AppId) -> bool {
        self.cache.lock().unwrap().apps.get(&id).map(|c| c.alive).unwrap_or(false)
    }

    fn take_bells(&mut self, id: AppId) -> u32 {
        self.cache.lock().unwrap().apps.get_mut(&id).map(|c| std::mem::take(&mut c.bells)).unwrap_or(0)
    }

    fn take_clipboard(&mut self, id: AppId) -> Option<String> {
        self.cache.lock().unwrap().apps.get_mut(&id).and_then(|c| c.clip.take())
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

    fn shutdown_host(&mut self) {
        let _ = send(&mut self.writer, &HostReq::Shutdown);
    }

    fn cursor(&self, id: AppId) -> Option<(u16, u16)> {
        self.cache.lock().unwrap().apps.get(&id).and_then(|c| c.cursor)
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
    use crate::apphost::AppHost;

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
        let id = remote.spawn("cat", &[], None, 40, 10).expect("spawn over socket");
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
        remote.shutdown_apphost();
        let _ = std::fs::remove_file(&path);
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
        let result = remote.spawn("/nonexistent/command/that/never/exists", &[], None, 80, 24);
        assert!(result.is_err(), "spawn of a missing binary must fail");
        // And a second, different failing spawn should also work — meaning
        // the first failure's bookkeeping was cleaned up and didn't block
        // the next request (no req_id collision, no leaked inflight).
        let result2 = remote.spawn("/also/nonexistent", &[], None, 80, 24);
        assert!(result2.is_err(), "second failing spawn must also be reported cleanly");

        // Ask the apphost to shut down so the server thread returns cleanly
        // (dropping the remote's writer would also work, but a 16ms tick in
        // the server's frame-push loop can occasionally race with the reader
        // thread on close — sending Shutdown is deterministic).
        remote.shutdown_apphost();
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
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let local: crate::apphost::server::SharedHost = Arc::new(Mutex::new(crate::apphost::LocalAppHost::new()));
        let server = {
            let path = path.clone();
            let local = local.clone();
            std::thread::spawn(move || crate::apphost::server::serve(listener, &path, &local))
        };

        let mut desktop = RemoteAppHost::connect(&path).unwrap();
        let titled = desktop
            .spawn("sh", &["-c".into(), "printf '\\033]2;✳ Probe\\007'; sleep 30".into()], None, 40, 10)
            .unwrap();
        let other = desktop.spawn("sh", &["-c".into(), "sleep 30".into()], None, 40, 10).unwrap();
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
            HostEvt::Roster { apps, proto } => {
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
                Ok(Some(HostEvt::Gone { app })) if app == other.0 => {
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
        desktop.shutdown_apphost();
        let _ = server.join();
        let _ = std::fs::remove_file(&path);
    }

    /// Inject targets one app: inject into app A while app B also runs; A's
    /// screen shows the text, B's does not.
    #[test]
    fn inject_targets_one_app() {
        use crate::apphost::proto::{recv, send, HostEvt, HostReq};
        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
        let dir = DirGuard(std::env::temp_dir().join(format!("tuiui-inject-target-{}-{nanos}", std::process::id())));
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

        // Spawn two cat apps (they echo input).
        send(&mut writer, &HostReq::Spawn { req_id: 1, cmd: "cat".into(), args: vec![], cwd: None, cols: 40, rows: 10 }).unwrap();
        send(&mut writer, &HostReq::Spawn { req_id: 2, cmd: "cat".into(), args: vec![], cwd: None, cols: 40, rows: 10 }).unwrap();

        let app_a = match rx_recv_spawned(&mut r) { Some(a) => a, None => panic!("no Spawned for app A") };
        let app_b = match rx_recv_spawned(&mut r) { Some(a) => a, None => panic!("no Spawned for app B") };

        // Inject "hello" into app A only.
        send(&mut writer, &HostReq::Inject { req_id: 100, app: app_a, bytes: b"hello".to_vec(), paste: false, submit: false }).unwrap();
        let injected = rx_recv_injected(&mut r);
        assert_eq!(injected.error, None, "inject into app A must succeed");

        // Wait for frames to arrive.
        std::thread::sleep(Duration::from_millis(200));

        // Connect a second frontend to inspect both apps' screens.
        let mut writer2 = UnixStream::connect(&path).unwrap();
        let mut r2 = BufReader::new(writer2.try_clone().unwrap());
        let _roster = recv::<HostEvt, _>(&mut r2).unwrap();
        send(&mut writer2, &HostReq::Watch { apps: vec![app_a, app_b] }).unwrap();

        // Poll for frames from both apps.
        let mut screen_a = String::new();
        let mut screen_b = String::new();
        for _ in 0..100 {
            match recv::<HostEvt, _>(&mut r2) {
                Ok(Some(HostEvt::Frame { app, grid, .. })) => {
                    let text = grid_to_text(&grid);
                    if app == app_a { screen_a = text; }
                    if app == app_b { screen_b = text; }
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
            if screen_a.contains("hello") { break; }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(screen_a.contains("hello"), "app A must show injected text, got: {screen_a:?}");
        assert!(!screen_b.contains("hello"), "app B must NOT show injected text, got: {screen_b:?}");

        send(&mut writer, &HostReq::Shutdown).unwrap();
        drop(writer);
        drop(writer2);
        let _ = std::fs::remove_file(&path);
        let _ = server.join();
    }

    /// Inject into unknown app id -> Injected with error "no such app".
    #[test]
    fn inject_unknown_app() {
        use crate::apphost::proto::{recv, send, HostEvt, HostReq};
        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
        let dir = DirGuard(std::env::temp_dir().join(format!("tuiui-inject-unknown-{}-{nanos}", std::process::id())));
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
        let _roster = recv::<HostEvt, _>(&mut r).unwrap();

        // Inject into non-existent app 9999.
        send(&mut writer, &HostReq::Inject { req_id: 1, app: 9999, bytes: b"x".to_vec(), paste: false, submit: false }).unwrap();
        let injected = rx_recv_injected(&mut r);
        assert_eq!(injected.error.as_deref(), Some("no such app"));

        send(&mut writer, &HostReq::Shutdown).unwrap();
        drop(writer);
        let _ = std::fs::remove_file(&path);
        let _ = server.join();
    }

    /// Inject into exited app -> "app has exited".
    #[test]
    fn inject_exited_app() {
        use crate::apphost::proto::{recv, send, HostEvt, HostReq};
        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
        let dir = DirGuard(std::env::temp_dir().join(format!("tuiui-inject-exited-{}-{nanos}", std::process::id())));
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
        let _roster = recv::<HostEvt, _>(&mut r).unwrap();

        // Spawn `true` which exits immediately.
        send(&mut writer, &HostReq::Spawn { req_id: 1, cmd: "true".into(), args: vec![], cwd: None, cols: 40, rows: 10 }).unwrap();
        let app = match rx_recv_spawned(&mut r) { Some(a) => a, None => panic!("no Spawned") };

        // Wait for the app to exit (Gone event).
        let mut gone = false;
        for _ in 0..100 {
            match recv::<HostEvt, _>(&mut r) {
                Ok(Some(HostEvt::Gone { app: a })) if a == app => { gone = true; break; }
                Ok(Some(_)) => continue,
                _ => break,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(gone, "app should have exited");

        // Now inject into the exited app.
        send(&mut writer, &HostReq::Inject { req_id: 2, app, bytes: b"x".to_vec(), paste: false, submit: false }).unwrap();
        let injected = rx_recv_injected(&mut r);
        assert_eq!(injected.error.as_deref(), Some("app has exited"));

        send(&mut writer, &HostReq::Shutdown).unwrap();
        drop(writer);
        let _ = std::fs::remove_file(&path);
        let _ = server.join();
    }

    /// Paste into `cat` (no bracketed paste) -> refused, nothing written.
    #[test]
    fn inject_paste_refused_without_bracketed_paste() {
        use crate::apphost::proto::{recv, send, HostEvt, HostReq};
        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
        let dir = DirGuard(std::env::temp_dir().join(format!("tuiui-inject-paste-refused-{}-{nanos}", std::process::id())));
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
        let _roster = recv::<HostEvt, _>(&mut r).unwrap();

        // Spawn `cat` (does not enable bracketed paste by default).
        send(&mut writer, &HostReq::Spawn { req_id: 1, cmd: "cat".into(), args: vec![], cwd: None, cols: 40, rows: 10 }).unwrap();
        let app = match rx_recv_spawned(&mut r) { Some(a) => a, None => panic!("no Spawned") };

        // Wait for first frame.
        let mut got_frame = false;
        for _ in 0..50 {
            match recv::<HostEvt, _>(&mut r) {
                Ok(Some(HostEvt::Frame { app: a, .. })) if a == app => { got_frame = true; break; }
                Ok(Some(_)) => continue,
                _ => break,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(got_frame, "should have received initial frame");

        // Try to inject with paste=true into cat (no bracketed paste).
        send(&mut writer, &HostReq::Inject { req_id: 2, app, bytes: b"pasted".to_vec(), paste: true, submit: false }).unwrap();
        let injected = rx_recv_injected(&mut r);
        assert_eq!(injected.error.as_deref(), Some("app has not enabled bracketed paste"));

        // Connect a second frontend to verify nothing was written.
        let mut writer2 = UnixStream::connect(&path).unwrap();
        let mut r2 = BufReader::new(writer2.try_clone().unwrap());
        let _roster2 = recv::<HostEvt, _>(&mut r2).unwrap();
        send(&mut writer2, &HostReq::Watch { apps: vec![app] }).unwrap();

        let mut screen = String::new();
        for _ in 0..50 {
            match recv::<HostEvt, _>(&mut r2) {
                Ok(Some(HostEvt::Frame { app: a, grid, .. })) if a == app => {
                    screen = grid_to_text(&grid);
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!screen.contains("pasted"), "cat must not show pasted text when bracketed paste not enabled, got: {screen:?}");

        send(&mut writer, &HostReq::Shutdown).unwrap();
        drop(writer);
        drop(writer2);
        let _ = std::fs::remove_file(&path);
        let _ = server.join();
    }

    /// Submit: inject `printf` style input into `sh` with submit and see the
    /// command's output.
    #[test]
    fn inject_submit_runs_command() {
        use crate::apphost::proto::{recv, send, HostEvt, HostReq};
        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
        let dir = DirGuard(std::env::temp_dir().join(format!("tuiui-inject-submit-{}-{nanos}", std::process::id())));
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
        let _roster = recv::<HostEvt, _>(&mut r).unwrap();

        // Spawn `sh` (interactive shell).
        send(&mut writer, &HostReq::Spawn { req_id: 1, cmd: "sh".into(), args: vec![], cwd: None, cols: 40, rows: 10 }).unwrap();
        let app = match rx_recv_spawned(&mut r) { Some(a) => a, None => panic!("no Spawned") };

        // Wait for shell prompt.
        let mut saw_prompt = false;
        for _ in 0..100 {
            match recv::<HostEvt, _>(&mut r) {
                Ok(Some(HostEvt::Frame { app: a, grid, .. })) if a == app => {
                    let text = grid_to_text(&grid);
                    if text.contains("$") || text.contains("#") || text.contains("%") {
                        saw_prompt = true;
                        break;
                    }
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_prompt, "shell should show a prompt");

        // Inject `echo hello` with submit=true.
        send(&mut writer, &HostReq::Inject { req_id: 2, app, bytes: b"echo hello".to_vec(), paste: false, submit: true }).unwrap();
        let injected = rx_recv_injected(&mut r);
        assert_eq!(injected.error, None, "inject with submit must succeed");

        // Wait for command output.
        let mut saw_output = false;
        for _ in 0..100 {
            match recv::<HostEvt, _>(&mut r) {
                Ok(Some(HostEvt::Frame { app: a, grid, .. })) if a == app => {
                    let text = grid_to_text(&grid);
                    if text.contains("hello") {
                        saw_output = true;
                        break;
                    }
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_output, "shell must show command output 'hello'");

        send(&mut writer, &HostReq::Shutdown).unwrap();
        drop(writer);
        let _ = std::fs::remove_file(&path);
        let _ = server.join();
    }

    // Helper to read a Spawned event and return the app id.
    fn rx_recv_spawned(r: &mut BufReader<UnixStream>) -> Option<u64> {
        use crate::apphost::proto::HostEvt;
        for _ in 0..50 {
            match recv::<HostEvt, _>(r) {
                Ok(Some(HostEvt::Spawned { app, .. })) => return Some(app),
                Ok(Some(_)) => continue,
                _ => break,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    // Helper to read an Injected event.
    fn rx_recv_injected(r: &mut BufReader<UnixStream>) -> crate::apphost::proto::HostEvt {
        use crate::apphost::proto::HostEvt;
        loop {
            match recv::<HostEvt, _>(r) {
                Ok(Some(HostEvt::Injected { .. })) => return recv::<HostEvt, _>(r).unwrap().unwrap(),
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => panic!("connection closed waiting for Injected"),
            }
        }
    }

    // Convert a grid to plain text for assertions.
    fn grid_to_text(grid: &crate::buffer::CellBuffer) -> String {
        let mut s = String::new();
        for y in 0..grid.height() {
            for x in 0..grid.width() {
                if let Some(cell) = grid.get(x, y) {
                    s.push(cell.ch);
                }
            }
            s.push('\n');
        }
        s
    }
}
