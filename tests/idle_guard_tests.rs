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
    apphost: Child,
    daemon: Child,
}

impl Drop for Servers {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = self.apphost.kill();
        let _ = self.apphost.wait();
    }
}

/// Cumulative CPU time of `pid` in seconds, read with `ps -o time=` so it works
/// on Linux and macOS alike (no `/proc`, no silent skip on macOS).
fn cpu_seconds(pid: u32) -> f64 {
    let out = Command::new("ps")
        .args(["-o", "time=", "-p", &pid.to_string()])
        .output()
        .unwrap_or_else(|e| panic!("ps -o time= -p {pid}: {e}"));
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    parse_ps_time(&s)
}

/// Parse a `ps` cputime field: `[[dd-]hh:]mm:ss[.ff]`. Returns seconds.
fn parse_ps_time(s: &str) -> f64 {
    let s = s.trim();
    if s.is_empty() {
        return 0.0;
    }
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<f64>().unwrap_or(0.0), r),
        None => (0.0, s),
    };
    let parts: Vec<&str> = rest.split(':').collect();
    let (h, m, sec) = match parts.len() {
        2 => (0.0, parts[0].parse().unwrap_or(0.0), parts[1].parse().unwrap_or(0.0)),
        3 => (parts[0].parse().unwrap_or(0.0), parts[1].parse().unwrap_or(0.0), parts[2].parse().unwrap_or(0.0)),
        _ => (0.0, 0.0, 0.0),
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
    // its own: exactly two server processes, both ours.
    let apphost = r.cmd(&["--apphost"]).spawn().expect("spawn apphost");
    wait_socket(r.inst().join("apphost.sock"), 8);
    let daemon = r.cmd(&["--daemon"]).spawn().expect("spawn daemon");
    // The control socket answers before the main loop is fully up; that is the
    // same readiness signal `tuiui start` uses, and it never attaches a client.
    wait_socket(r.inst().join("daemon-ctl.sock"), 8);

    let (ap, dp) = (apphost.id(), daemon.id());
    let servers = Servers { apphost, daemon };

    // Let the start-up burst pass, then measure over a 3 s window.
    std::thread::sleep(Duration::from_secs(1));
    let t0 = Instant::now();
    let a0 = cpu_seconds(ap);
    let d0 = cpu_seconds(dp);
    std::thread::sleep(Duration::from_secs(3));
    let a1 = cpu_seconds(ap);
    let d1 = cpu_seconds(dp);
    let window_s = t0.elapsed().as_secs_f64();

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