//! Daemon lifecycle shared by the `tuiui` binary and `tuiui bridge --desktop`:
//! spawning the daemon, asking whether a client is attached, and sending
//! out-of-band control messages.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::time::{Duration, Instant};
use libc;
use serde_json::Value;
use crate::protocol::{daemon_ctl_path, socket_path, MAX_CLIENT_LINE};
use crate::session::ClientMsg;

/// How long any CLI socket read or write may block.
pub const IO_TIMEOUT: Duration = Duration::from_secs(3);

/// Give a CLI socket read and write timeouts so no subcommand can hang.
pub fn bound(s: &UnixStream) {
    let _ = s.set_read_timeout(Some(IO_TIMEOUT));
    let _ = s.set_write_timeout(Some(IO_TIMEOUT));
}

/// Send one newline-framed message, then keep the connection open reading to EOF
/// so the recipient processes the message before our socket closes.
///
/// Without this, a control message (`kill`/`reload`) that writes-then-exits can
/// race the daemon: the daemon hits a broken pipe on its next frame *write* and
/// bails before its reader thread has delivered our queued message. Holding the
/// connection open (until the daemon acts and closes its end) removes the race.
pub fn send_and_drain(stream: &mut UnixStream, bytes: &[u8]) -> io::Result<()> {
    bound(stream);
    stream.write_all(bytes)?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut sink = [0u8; 256];
    loop {
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    Ok(())
}

/// Send a control message (Shutdown/Reload) to the daemon. Returns whether a
/// daemon was reachable.
///
/// The daemon serves its single attached client serially, so a control message
/// on the main socket would queue behind that client and never be read. We send
/// to the out-of-band control socket (read by the daemon's control thread even
/// while attached), and also poke the main socket so an *unattached* daemon —
/// blocked in `accept()` — wakes and re-checks the control flag.
pub fn send_control(msg: &ClientMsg) -> io::Result<bool> {
    let mut buf = serde_json::to_vec(msg).map_err(io::Error::other)?;
    buf.push(b'\n');
    let mut reached = false;
    if let Ok(mut s) = UnixStream::connect(daemon_ctl_path()) {
        let _ = send_and_drain(&mut s, &buf);
        reached = true;
    }
    // Only an UNATTACHED daemon (blocked in accept) needs the poke. While a
    // client is attached the control thread already has the message, and a
    // poke would sit in the accept queue until that client detaches — then be
    // served as if it were a client, re-applying the message.
    let delivered = reached;
    let attached = if reached { attach_status() } else { None };
    if attached != Some(true) {
        if let Ok(mut s) = UnixStream::connect(socket_path()) {
            // Best-effort wake poke: close without draining so we don't block
            // when the daemon is busy. Once the control socket has the message
            // the poke must carry NOTHING: one wake can drain several queued
            // messages, and a later poke then gets served as a client, which
            // re-applied the message it carried (a headless `tuiui launch` x5
            // gave 6 apps). An empty poke served as a client is just an EOF.
            // Only a daemon with no control socket gets the message this way.
            bound(&s);
            if !delivered {
                let _ = s.write_all(&buf);
            }
            let _ = s.shutdown(std::net::Shutdown::Write);
            reached = true;
        }
    }
    Ok(reached)
}

/// Ask the daemon's control socket whether a desktop client is attached.
/// `None` when no daemon answers (none running, or one that predates the
/// `AttachStatus` query).
pub fn attach_status() -> Option<bool> {
    let mut s = UnixStream::connect(daemon_ctl_path()).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let mut buf = serde_json::to_vec(&ClientMsg::AttachStatus).ok()?;
    buf.push(b'\n');
    s.write_all(&buf).ok()?;
    let _ = s.shutdown(std::net::Shutdown::Write);
    let mut line = Vec::new();
    let mut r = std::io::BufReader::new(s);
    crate::protocol::read_line_capped(&mut r, &mut line, MAX_CLIENT_LINE).ok()?;
    serde_json::from_slice::<Value>(line.trim_ascii()).ok()?.get("attached")?.as_bool()
}

/// What a serialised spawn attempt did.
#[derive(Debug, PartialEq)]
pub enum Spawned {
    /// This process spawned the daemon and it is fully up.
    Started,
    /// Another spawner won the lock race; its daemon already answers.
    AlreadyRunning,
    /// This process spawned the daemon and it answers, but the apphost was
    /// not listening by the deadline. The daemon is running.
    ApphostSlow,
}

/// Advisory lock serialising daemon spawns. Lives as `spawn.lock` in the
/// private socket dir. It is held from the spawn decision until the control
/// socket answers (or the deadline passes), so a `tuiui start` racing another
/// spawner (both seeing no daemon) cannot spawn two daemons; the loser
/// re-checks `attach_status()` under the lock and spawns nothing. `flock`
/// locks die with their process (the fd closes), so there are no stale locks
/// after a crash.
pub struct SpawnLock {
    _file: std::fs::File,
}

/// How long a spawner waits for another spawner's lock before giving up.
const SPAWN_LOCK_WAIT: Duration = Duration::from_secs(6);

impl SpawnLock {
    /// Take the lock with a non-blocking `flock` retried until
    /// [`SPAWN_LOCK_WAIT`], so a stuck holder can never hang a loser forever.
    pub fn take() -> io::Result<Self> {
        let dir = crate::protocol::socket_dir();
        crate::protocol::ensure_private_dir(&dir)
            .map_err(|e| io::Error::new(e.kind(), format!("could not prepare the socket dir: {e}")))?;
        let path = dir.join("spawn.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("could not open the spawn lock: {e}")))?;
        let deadline = Instant::now() + SPAWN_LOCK_WAIT;
        loop {
            // SAFETY: `flock` touches no Rust state.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(SpawnLock { _file: file });
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::WouldBlock {
                return Err(io::Error::new(err.kind(), format!("could not take the spawn lock: {err}")));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out after {}s waiting for another tuiui to finish starting the daemon", SPAWN_LOCK_WAIT.as_secs()),
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for SpawnLock {
    fn drop(&mut self) {
        let _ = unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Wait (until `deadline`) for the apphost socket to accept connections.
pub fn wait_apphost(deadline: Instant) -> bool {
    loop {
        if UnixStream::connect(crate::protocol::apphost_socket_path()).is_ok() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Spawn the daemon fully detached: its own session (`setsid`, which also
/// makes it a new process group leader and drops any controlling TTY), with
/// stdin/stdout/stderr on /dev/null. It survives the client exiting, SSH
/// disconnects and terminal hangups.
pub fn spawn_daemon() -> io::Result<()> {
    spawn_daemon_sized(None).map(|_| ())
}

/// [`spawn_daemon`] with an optional provisional desktop size ("COLSxROWS"),
/// handed to the daemon in `TUIUI_HEADLESS_SIZE` (beats the config key).
pub fn spawn_daemon_sized(size: Option<&str>) -> io::Result<Spawned> {
    let _lock = SpawnLock::take()?;
    if attach_status().is_some() {
        // Another spawner won the race while we waited for the lock.
        return Ok(Spawned::AlreadyRunning);
    }
    let exe = std::env::current_exe()?;
    crate::dbg_log(&format!("daemon: spawning {} --daemon", exe.display()));
    let mut cmd = std::process::Command::new(exe);
    if let Some(sz) = size {
        cmd.env("TUIUI_HEADLESS_SIZE", sz);
    }
    cmd.arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches no Rust state; it runs
    // in the forked child before exec. Failure (already a group leader) is
    // not fatal, so its result is ignored.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("could not spawn the daemon: {e}")))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if attach_status().is_some() {
            // The control socket answers before the apphost is listening;
            // wait for it so scripts can `ps`/`launch` right after `start`.
            return Ok(if wait_apphost(deadline) {
                Spawned::Started
            } else {
                Spawned::ApphostSlow
            });
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "daemon did not answer on the control socket within 5s (see ~/tuiui-debug.log)",
    ))
}
