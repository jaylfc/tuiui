//! End-to-end idle guard (lead 13141, tuiui-dev 13139/13142): the real daemon
//! and app server, started with no clients, must never pin a CPU core. RED on
//! c8bf93e, where `accept()` polls with a 0 timeout and spins. This catches the
//! whole class of busy-loop regressions, not just the one loop.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A private root for one instance: private HOME / TMPDIR / XDG_CONFIG_HOME and
/// an instance directory, with XDG_RUNTIME_DIR removed (tuiui-dev 13142). The
/// `--instance` flag routes every socket here, so the runtime dir is not needed.
struct Root {
    dir: PathBuf,
}

impl Root {
    fn new(tag: &str) -> Self {
        let dir =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("idle-{tag}{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["home", "tmp", "cfg", "inst"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        use std::os::unix::fs::PermissionsExt;
        for d in ["home", "tmp", "cfg", "inst"] {
            std::fs::set_permissions(dir.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Root { dir }
    }

    fn inst(&self) -> PathBuf {
        self.dir.join("inst")
    }

    /// A `tuiui` command for this private instance. `--instance` comes first so
    /// the server flag after it is parsed the same way `tuiui start` spawns it.
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        c.arg("--instance")
            .arg(self.inst())
            .args(args)
            .env("HOME", self.dir.join("home"))
            .env("TMPDIR", self.dir.join("tmp"))
            .env("XDG_CONFIG_HOME", self.dir.join("cfg"))
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("TUIUI_DEBUG")
            .stdin(Stdio::null());
        c
    }
}

/// Holds the two server processes this test started. Drop stops only the pids
/// it started (never by name) and reaps them, so a failed assert cannot leak a
/// spinning server (tuiui-dev 13142).
struct Servers {
    apphost: ChildGuard,
    daemon: ChildGuard,
}

impl Drop for Servers {
    fn drop(&mut self) {
        // ChildGuard drop handles kill/wait; this is a no-op but kept for clarity.
        let _ = self.daemon.try_wait();
        let _ = self.apphost.try_wait();
    }
}

/// A guard that kills a child process on drop. Created immediately after spawn
/// so an early panic cannot leave the process running.
struct ChildGuard(Child);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(child)
    }

    fn id(&self) -> u32 {
        self.0.id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.0.try_wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Cumulative CPU time of `pid` in seconds.
///
/// On Linux this reads `utime` + `stime` from `/proc/<pid>/stat` (fields 14 and
/// 15, after the last `)` of the comm field) and divides by the clock tick, so
/// the 3 s window has millisecond resolution. procps `ps -o time=` prints whole
/// seconds there, which would make the window flaky (a server crossing a second
/// boundary reads 33%, a 30% spin can read 0%). On macOS, which has no `/proc`,
/// it falls back to `ps -o time=`, which prints fractions there. An empty or
/// unparsable reading panics (the process is gone), never returns 0 (tuiui-dev
/// 13149).
fn cpu_seconds(pid: u32) -> f64 {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap_or_else(|e| panic!("cannot read /proc/{pid}/stat (process gone?): {e}"));
        proc_stat_cpu_seconds(&stat, pid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = Command::new("ps")
            .args(["-o", "time=", "-p", &pid.to_string()])
            .output()
            .unwrap_or_else(|e| panic!("ps -o time= -p {pid}: {e}"));
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        parse_ps_time(&s, pid)
    }
}

/// `utime` + `stime` (fields 14 and 15) from a `/proc/<pid>/stat` line, in
/// seconds. The comm field (field 2) can contain spaces and parentheses, so the
/// split is anchored at the LAST `)`. Panics on anything unparsable.
#[cfg(target_os = "linux")]
fn proc_stat_cpu_seconds(stat: &str, pid: u32) -> f64 {
    let close = stat.rfind(')').unwrap_or_else(|| panic!("/proc/{pid}/stat has no ')': {stat:?}"));
    // Fields after comm start at token 0 = field 3 (state). utime is field 14,
    // stime field 15, i.e. tokens 11 and 12.
    let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    let utime: i64 = rest
        .get(11)
        .unwrap_or_else(|| panic!("/proc/{pid}/stat has no utime field: {stat:?}"))
        .parse()
        .unwrap_or_else(|e| panic!("/proc/{pid}/stat utime unparsable: {e}"));
    let stime: i64 = rest
        .get(12)
        .unwrap_or_else(|| panic!("/proc/{pid}/stat has no stime field: {stat:?}"))
        .parse()
        .unwrap_or_else(|e| panic!("/proc/{pid}/stat stime unparsable: {e}"));
    // SAFETY: sysconf(_SC_CLK_TCK) has no preconditions and cannot fail here.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    assert!(hz > 0, "sysconf(_SC_CLK_TCK) returned {hz}; cannot convert ticks to seconds");
    (utime + stime) as f64 / hz as f64
}

/// Parse a `ps` cputime field: `[[dd-]hh:]mm:ss[.ff]`. Returns seconds. An empty
/// or unparsable field panics (the process is gone), never returns 0.
#[cfg(not(target_os = "linux"))]
fn parse_ps_time(s: &str, pid: u32) -> f64 {
    let s = s.trim();
    assert!(!s.is_empty(), "ps -o time= -p {pid} returned an empty reading (process gone?)");
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<f64>().unwrap_or_else(|e| panic!("ps cputime day field {d:?} unparsable: {e}")), r),
        None => (0.0, s),
    };
    let parts: Vec<&str> = rest.split(':').collect();
    let (h, m, sec) = match parts.len() {
        2 => (
            0.0,
            parts[0]
                .parse::<f64>()
                .unwrap_or_else(|e| panic!("ps cputime {s:?} minute unparsable: {e}")),
            parts[1]
                .parse::<f64>()
                .unwrap_or_else(|e| panic!("ps cputime {s:?} second unparsable: {e}")),
        ),
        3 => (
            parts[0]
                .parse::<f64>()
                .unwrap_or_else(|e| panic!("ps cputime {s:?} hour unparsable: {e}")),
            parts[1]
                .parse::<f64>()
                .unwrap_or_else(|e| panic!("ps cputime {s:?} minute unparsable: {e}")),
            parts[2]
                .parse::<f64>()
                .unwrap_or_else(|e| panic!("ps cputime {s:?} second unparsable: {e}")),
        ),
        _ => panic!("ps cputime {s:?} is not [[dd-]hh:]mm:ss[.ff] (process gone?)"),
    };
    days * 86400.0 + h * 3600.0 + m * 60.0 + sec
}

/// Wait until `path` accepts a connection, or panic after `secs`.
fn wait_socket(path: PathBuf, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if std::os::unix::net::UnixStream::connect(&path).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the socket {path:?} never came up");
}

/// The real daemon and app server, idle with no clients, must stay near 0% of a
/// core. RED on c8bf93e: `accept()` polled with a 0 timeout and spun, so both
/// the app server listener and the daemon control socket burned a core. The
/// start-up burst is excluded by measuring from 1 s after the sockets answer,
/// over a 3 s window, at a 5% bar (lead 13141, tuiui-dev 13142).
#[test]
fn idle_daemon_and_apphost_never_pin_a_core() {
    let r = Root::new("ig");
    // Start the app server first so the daemon connects to it and never spawns
    // its own: exactly two server processes, both ours. Guard each child
    // immediately after spawn so an early panic cannot leave it running.
    let apphost = ChildGuard::new(r.cmd(&["--apphost"]).spawn().expect("spawn apphost"));
    wait_socket(r.inst().join("apphost.sock"), 8);
    let daemon = ChildGuard::new(r.cmd(&["--daemon"]).spawn().expect("spawn daemon"));
    // The control socket answers before the main loop is fully up; that is the
    // same readiness signal `tuiui start` uses, and it never attaches a client.
    wait_socket(r.inst().join("daemon-ctl.sock"), 8);

    let (ap, dp) = (apphost.id(), daemon.id());
    let mut servers = Servers { apphost, daemon };

    // Verify both processes are still alive before the measuring window.
    assert!(
        servers.apphost.try_wait().expect("try_wait apphost").is_none(),
        "the app server exited before the measuring window"
    );
    assert!(
        servers.daemon.try_wait().expect("try_wait daemon").is_none(),
        "the daemon exited before the measuring window"
    );

    // Let the start-up burst pass, then measure over a 3 s window.
    std::thread::sleep(Duration::from_secs(1));
    let t0 = Instant::now();
    let a0 = cpu_seconds(ap);
    let d0 = cpu_seconds(dp);
    std::thread::sleep(Duration::from_secs(3));
    let a1 = cpu_seconds(ap);
    let d1 = cpu_seconds(dp);
    let window_s = t0.elapsed().as_secs_f64();

    // Verify both processes are still alive after the measuring window.
    assert!(
        servers.apphost.try_wait().expect("try_wait apphost").is_none(),
        "the app server exited during the measuring window"
    );
    assert!(
        servers.daemon.try_wait().expect("try_wait daemon").is_none(),
        "the daemon exited during the measuring window"
    );

    // Stop only the pids this test started, then remove the private root.
    drop(servers);
    let _ = std::fs::remove_dir_all(&r.dir);

    let a_pct = (a1 - a0) / window_s * 100.0;
    let d_pct = (d1 - d0) / window_s * 100.0;
    assert!(
        a_pct <= 5.0,
        "the app server used {a_pct:.1}% of a core while idle (bar 5%); it must not spin"
    );
    assert!(
        d_pct <= 5.0,
        "the daemon used {d_pct:.1}% of a core while idle (bar 5%); it must not spin"
    );
}
