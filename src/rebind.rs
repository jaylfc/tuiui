//! A Unix listener that survives losing its socket path.
//!
//! A bound socket keeps working for connected peers after its file is deleted,
//! but nobody new can reach it. systemd does exactly that when it removes
//! `/run/user/<uid>` at the last logout, which used to strand a running daemon
//! and apphost (and every app) until a restart. [`RebindListener::watch`]
//! re-checks the path every few seconds and binds it again when it is gone.
//!
//! The path is fixed at bind time. It is never recomputed from the environment:
//! with the runtime dir missing, `socket_dir()` would answer with the temp dir.

use std::fs::Permissions;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// How often the watcher looks at the path.
const CHECK_EVERY: Duration = Duration::from_secs(5);
/// How long `accept` waits before it looks for a re-bound listener.
pub const ACCEPT_TICK_MS: i32 = 1000;
/// While `--answer` rules are pending the poll wait drops to this, so the
/// daemon's idle loop steps the rules often enough for a 1 s timeout to ever
/// match (two stable reads must fit in the deadline). Only the answers path
/// shortens; the seat watch of tsk-cednkh stays on the 1 s tick.
pub const ACCEPT_TICK_PENDING_MS: i32 = 300;

/// Device and inode of the socket file: tells our file from someone else's.
type Ident = (u64, u64);

/// What [`RebindListener::accept_tick`] returned: a connection, a poll
/// tick wake-up (only when `wake_on_tick` allowed it), or a stop.
#[derive(Debug)]
pub enum AcceptOutcome {
    Client(UnixStream),
    Tick,
    Stop,
}

pub struct RebindListener {
    /// Log prefix: `apphost`, `daemon`, `daemon control`.
    name: &'static str,
    path: PathBuf,
    state: Mutex<State>,
}

struct State {
    listener: Arc<UnixListener>,
    ident: Option<Ident>,
    /// Another live process's socket at our path, already logged, and that
    /// process. While it runs we do not connect again: a daemon busy with an
    /// attached client would queue every probe.
    foreign: Option<(Ident, Option<libc::pid_t>)>,
    /// Last re-bind failure, so a lasting one is logged once, not every check.
    last_error: Option<String>,
    closed: bool,
}

fn ident(path: &Path) -> Option<Ident> {
    std::fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

fn alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 sends nothing, it only checks that the process exists.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn bind_private(path: &Path) -> std::io::Result<UnixListener> {
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    // `accept` polls first, so a peer that vanishes in between must not block it.
    listener.set_nonblocking(true)?;
    Ok(listener)
}

impl RebindListener {
    /// Bind `path`, replacing whatever file is there. The caller has already
    /// prepared the directory and decided that the path is its to take.
    pub fn bind(path: &Path, name: &'static str) -> std::io::Result<Arc<Self>> {
        let _ = std::fs::remove_file(path);
        let listener = bind_private(path)?;
        Ok(Arc::new(RebindListener {
            name,
            path: path.to_path_buf(),
            state: Mutex::new(State {
                listener: Arc::new(listener),
                ident: ident(path),
                foreign: None,
                last_error: None,
                closed: false,
            }),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start the thread that re-checks the path until [`close`](Self::close).
    /// It runs apart from the accept loop because the daemon does not accept
    /// while it serves an attached client.
    pub fn watch(self: &Arc<Self>) {
        let me = Arc::clone(self);
        std::thread::spawn(move || loop {
            std::thread::sleep(CHECK_EVERY);
            if !me.check() {
                return;
            }
        });
    }

    /// One look at the path, re-binding it if needed. Returns false once closed.
    fn check(&self) -> bool {
        let mut st = self.state();
        if st.closed {
            return false;
        }
        let now = ident(&self.path);
        if now.is_some() && now == st.ident {
            return true;
        }
        if let Some(theirs) = now {
            let known = st.foreign.filter(|(id, _)| *id == theirs);
            if known.and_then(|(_, pid)| pid).is_some_and(alive) {
                return true;
            }
            // Only a refused connection proves nobody listens there.
            let probe = UnixStream::connect(&self.path);
            if !matches!(&probe, Err(e) if e.kind() == ErrorKind::ConnectionRefused) {
                if known.is_none() {
                    crate::dbg_log(&format!(
                        "{}: another process owns {}; leaving it alone",
                        self.name,
                        self.path.display()
                    ));
                }
                st.foreign = Some((theirs, probe.ok().and_then(|s| crate::peercred::peer_pid(&s))));
                return true;
            }
        }
        match self.rebind(now.is_some()) {
            Ok(listener) => {
                st.listener = Arc::new(listener);
                st.ident = ident(&self.path);
                st.foreign = None;
                st.last_error = None;
                crate::dbg_log(&format!("{}: socket path gone, re-bound {}", self.name, self.path.display()));
            }
            Err(e) => {
                let e = e.to_string();
                if st.last_error.as_deref() != Some(e.as_str()) {
                    crate::dbg_log(&format!(
                        "{}: socket path gone, cannot re-bind {} yet: {e}",
                        self.name,
                        self.path.display()
                    ));
                    st.last_error = Some(e);
                }
            }
        }
        true
    }

    fn rebind(&self, remove_stale: bool) -> std::io::Result<UnixListener> {
        let dir = self.path.parent().unwrap_or(Path::new("/"));
        // The runtime dir itself is the system's to create, with its own owner
        // and mode. Wait for it instead of making a look-alike.
        if !dir.parent().is_some_and(Path::is_dir) {
            return Err(std::io::Error::new(ErrorKind::NotFound, "the runtime directory is missing"));
        }
        crate::protocol::ensure_private_dir(dir)?;
        if remove_stale {
            let _ = std::fs::remove_file(&self.path);
        }
        bind_private(&self.path)
    }

    /// Next connection, or `None` once `keep_going` says stop (asked at least
    /// once per tick, so a stop never depends on the path being reachable).
    pub fn accept(&self, keep_going: impl Fn() -> bool) -> Option<UnixStream> {
        match self.accept_tick(keep_going, || None) {
            AcceptOutcome::Client(s) => Some(s),
            // With `tick_interval_ms` always None the loop never yields these.
            AcceptOutcome::Tick | AcceptOutcome::Stop => None,
        }
    }

    /// Next connection, a tick wake-up, or a stop.
    ///
    /// Like [`accept`](Self::accept), but a poll timeout returns
    /// [`AcceptOutcome::Tick`] when `tick_interval_ms` says a tick is wanted.
    /// The closure returns the poll wait in ms: `Some(ACCEPT_TICK_PENDING_MS)`
    /// while `--answer` rules are pending, `Some(ACCEPT_TICK_MS)` for the seat
    /// watch, or `None` to poll `ACCEPT_TICK_MS` and continue without a Tick
    /// (exactly the old `accept()` behaviour). The daemon's idle loop uses this
    /// to step pending `--answer` rules while nobody is attached; `None`
    /// everywhere else. A tick is a wake-up, never a stop: only `keep_going`
    /// false stops. The 300 ms wait is for pending answers ONLY (tsk-4v3kbc
    /// review B): a seat-watch-only daemon stays on the 1 s tick.
    pub fn accept_tick(
        &self,
        keep_going: impl Fn() -> bool,
        tick_interval_ms: impl Fn() -> Option<i32>,
    ) -> AcceptOutcome {
        while keep_going() {
            let listener = Arc::clone(&self.state().listener);
            let mut fd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // The caller decides the poll wait: 300 ms while answers are pending,
            // 1 s for the seat watch, None to poll 1 s and continue without a
            // Tick (the old accept() behaviour). Never 0: a 0 timeout would
            // return at once and spin (tuiui-dev 13139).
            let want = tick_interval_ms();
            let tick_ms = want.unwrap_or(ACCEPT_TICK_MS);
            // SAFETY: one valid pollfd, and `listener` keeps its fd open.
            if unsafe { libc::poll(&mut fd, 1, tick_ms) } <= 0 {
                if want.is_some() {
                    return AcceptOutcome::Tick;
                }
                continue;
            }
            match listener.accept() {
                // macOS hands the listener's non-blocking flag to the stream.
                Ok((stream, _)) => match stream.set_nonblocking(false) {
                    Ok(()) => return AcceptOutcome::Client(stream),
                    Err(e) => crate::dbg_log(&format!("{}: dropped a new connection: {e}", self.name)),
                },
                Err(e) if e.kind() != ErrorKind::WouldBlock => {
                    // Out of descriptors, say: the peer stays queued, so do not spin.
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => {}
            }
        }
        AcceptOutcome::Stop
    }

    /// Stop watching and remove the socket file if it is still ours.
    pub fn close(&self) {
        let mut st = self.state();
        st.closed = true;
        if st.ident.is_some() && ident(&self.path) == st.ident {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let root = std::env::temp_dir().join(format!("tuiui-rb-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("d")).unwrap();
            std::fs::set_permissions(root.join("d"), Permissions::from_mode(0o700)).unwrap();
            Scratch(root)
        }
        fn sock(&self) -> PathBuf {
            self.0.join("d/s.sock")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, Permissions::from_mode(0o700));
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A client can connect and the listener hands out that connection.
    fn reachable(l: &RebindListener) -> bool {
        let Ok(_client) = UnixStream::connect(l.path()) else { return false };
        let tries = std::cell::Cell::new(0);
        l.accept(|| {
            tries.set(tries.get() + 1);
            tries.get() < 3
        })
        .is_some()
    }

    /// Close a listener and wait until connecting is refused. Another test that
    /// is starting a process right now holds a copy of the descriptor until
    /// that process execs, so the socket can outlive the drop for a moment.
    fn close_for_real(l: UnixListener, path: &Path) {
        drop(l);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(path).is_ok() {
            assert!(std::time::Instant::now() < deadline, "{path:?} still has a listener");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// `--answer-timeout 1` must be answerable while detached: with rules
    /// pending the accept tick is 300 ms or less (two stable reads fit in one
    /// second), while with nothing pending it stays on the 1 s tick so the
    /// seat watch of tsk-cednkh is untouched.
    #[test]
    fn a_pending_answer_ticks_within_300_ms() {
        let s = Scratch::new("tick");
        let l = RebindListener::bind(&s.sock(), "test").unwrap();
        let start = std::time::Instant::now();
        match l.accept_tick(|| true, || Some(ACCEPT_TICK_PENDING_MS)) {
            AcceptOutcome::Tick => {
                let waited = start.elapsed();
                assert!(
                    waited <= Duration::from_millis(350),
                    "a pending-answer tick took {waited:?}; it must be 300 ms or less"
                );
            }
            other => panic!("expected a tick while answers are pending, got {other:?}"),
        }
    }

    /// B (tsk-4v3kbc review 13128, lead ruling 13131): the 300 ms tick is for
    /// pending `--answer` rules ONLY. A daemon whose only tick want is the seat
    /// watch (tsk-cednkh) must stay on the 1 s tick, not wake every 300 ms
    /// forever. RED on f5e8111: the old `accept_tick` shortened the tick
    /// whenever `wake_on_tick()` was true, and the daemon's closure was
    /// `has_pending_answers() || seat_watch_needs_tick()`, so a seat-watch-only
    /// daemon woke every 300 ms. The interval closure now returns 1000 ms for a
    /// seat-watch-only daemon, and this test asserts the wait is ~1 s.
    #[test]
    fn a_seat_watch_only_daemon_stays_on_the_1s_tick() {
        let s = Scratch::new("tick-seatwatch");
        let l = RebindListener::bind(&s.sock(), "test").unwrap();
        let start = std::time::Instant::now();
        // No answers pending, only the seat watch wants a tick: the interval is
        // the 1 s tick, so the first Tick must not arrive before ~1 s.
        match l.accept_tick(|| true, || Some(ACCEPT_TICK_MS)) {
            AcceptOutcome::Tick => {
                let waited = start.elapsed();
                assert!(
                    waited >= Duration::from_millis(900),
                    "a seat-watch-only tick took {waited:?}; it must stay on the ~1 s tick, not drop to 300 ms"
                );
            }
            other => panic!("expected a tick for the seat watch, got {other:?}"),
        }
    }

    /// B fix round 2 (tuiui-dev 13139, lead 13141): `accept()` with no client
    /// must never busy-loop. On c8bf93e it polls with timeout 0 and `continue`s
    /// with no wait, spinning a core. This test counts `keep_going` calls over
    /// ~1.2 s; on c8bf93e it is in the millions, after the fix it is <= 3.
    #[test]
    fn accept_does_not_busy_loop_when_idle() {
        let s = Scratch::new("idle-loop");
        let l = RebindListener::bind(&s.sock(), "test").unwrap();
        let passes = std::cell::Cell::new(0u64);
        let start = std::time::Instant::now();
        // keep_going flips false after ~1.2 s, so accept() returns on its own.
        // On c8bf93e it polls with timeout 0 and spins, counting millions here.
        l.accept(|| {
            passes.set(passes.get() + 1);
            start.elapsed() < Duration::from_millis(1200)
        });
        let n = passes.get();
        assert!(
            n <= 3,
            "accept() busy-looped: {n} keep_going passes in ~1.2 s (must be <= 3)"
        );
    }

    #[test]
    fn rebinds_when_the_directory_is_removed() {
        let s = Scratch::new("gone");
        let l = RebindListener::bind(&s.sock(), "test").unwrap();
        assert!(reachable(&l));
        std::fs::remove_dir_all(s.0.join("d")).unwrap();
        assert!(!reachable(&l));
        assert!(l.check());
        assert!(reachable(&l));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&s.0.join("d")), 0o700);
        assert_eq!(mode(&s.sock()), 0o600);
    }

    #[test]
    fn keeps_retrying_while_the_runtime_dir_is_missing() {
        let s = Scratch::new("retry");
        let l = RebindListener::bind(&s.sock(), "test").unwrap();
        std::fs::remove_dir_all(&s.0).unwrap();
        assert!(l.check(), "a failed re-bind must not stop the watcher");
        assert!(!s.0.exists(), "the runtime dir is not ours to create");
        std::fs::create_dir(&s.0).unwrap();
        assert!(l.check());
        assert!(reachable(&l));
    }

    #[test]
    fn leaves_another_live_listener_alone() {
        let s = Scratch::new("foreign");
        let l = RebindListener::bind(&s.sock(), "test").unwrap();
        // Keep the old file so the new one cannot reuse its inode number.
        std::fs::rename(s.sock(), s.0.join("d/old")).unwrap();
        let _other = UnixListener::bind(s.sock()).unwrap();
        let theirs = ident(&s.sock());
        assert!(l.check());
        assert_eq!(ident(&s.sock()), theirs);
        let me = std::process::id() as libc::pid_t;
        assert_eq!(l.state().foreign, theirs.map(|id| (id, Some(me))), "the owner's pid is remembered");
        l.close();
        assert_eq!(ident(&s.sock()), theirs, "close must not remove their socket");
    }

    #[test]
    fn takes_the_path_back_once_the_other_process_is_gone() {
        let s = Scratch::new("reclaim");
        let l = RebindListener::bind(&s.sock(), "test").unwrap();
        std::fs::rename(s.sock(), s.0.join("d/old")).unwrap();
        let other = UnixListener::bind(s.sock()).unwrap();
        assert!(l.check());
        // Stand in for the owner with a process that has already ended.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        let theirs = ident(&s.sock());
        l.state().foreign = theirs.map(|id| (id, Some(child.id() as libc::pid_t)));
        assert!(l.check());
        assert_eq!(ident(&s.sock()), theirs, "someone still listens there");
        close_for_real(other, &s.sock());
        l.state().foreign = theirs.map(|id| (id, Some(child.id() as libc::pid_t)));
        assert!(l.check());
        assert!(reachable(&l));
    }

    #[test]
    fn replaces_a_stale_socket_file() {
        let s = Scratch::new("stale");
        let l = RebindListener::bind(&s.sock(), "test").unwrap();
        std::fs::rename(s.sock(), s.0.join("d/old")).unwrap();
        close_for_real(UnixListener::bind(s.sock()).unwrap(), &s.sock());
        assert!(l.check());
        assert!(reachable(&l));
    }

    #[test]
    fn close_stops_the_watch_and_removes_the_file() {
        let s = Scratch::new("close");
        let l = RebindListener::bind(&s.sock(), "test").unwrap();
        l.close();
        assert!(!s.sock().exists());
        assert!(!l.check());
        assert!(!s.sock().exists(), "a closed listener must not come back");
    }
}
