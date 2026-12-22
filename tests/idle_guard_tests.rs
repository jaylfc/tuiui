//! End-to-end idle guard (lead 13141, tuiui-dev 13139/13142): the real daemon
//! and app server, started with no clients, must never pin a CPU core. RED on
//! c8bf93e, where `accept()` polls with a 0 timeout and spins. This catches the
//! whole class of busy-loop regressions, not just the one loop.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tuiui::protocol::FrameMsg;
use tuiui::session::ClientMsg;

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

/// A desktop client without a terminal: keeps the screen the daemon sent.
struct Client {
    sock: std::os::unix::net::UnixStream,
    lines: std::sync::mpsc::Receiver<Vec<u8>>,
    screen: std::collections::HashMap<(i32, i32), char>,
    clears: usize,
}

impl Client {
    fn attach(r: &Root, w: i32, h: i32) -> Self {
        let sock = std::os::unix::net::UnixStream::connect(r.inst().join("daemon.sock")).unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        let from = std::io::BufReader::new(sock.try_clone().unwrap());
        std::thread::spawn(move || {
            for line in std::io::BufRead::split(from, b'\n').map_while(Result::ok) {
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        let mut c = Client { sock, lines, screen: Default::default(), clears: 0 };
        c.send(&ClientMsg::Resize { w, h });
        c
    }

    fn send(&mut self, msg: &ClientMsg) {
        let mut line = serde_json::to_vec(msg).unwrap();
        line.push(b'\n');
        std::io::Write::write_all(&mut self.sock, &line).unwrap();
    }

    /// Take in every frame that arrives within `time`, and count them.
    fn frames(&mut self, time: Duration) -> usize {
        let end = Instant::now() + time;
        let mut n = 0;
        while let Ok(line) = self.lines.recv_timeout(end.saturating_duration_since(Instant::now())) {
            let f: FrameMsg = serde_json::from_slice(&line).expect("a frame");
            if f.clear {
                self.screen.clear();
                self.clears += 1;
            }
            self.screen.extend(f.changes.iter().map(|c| ((c.x, c.y), c.cell.ch)));
            n += 1;
        }
        n
    }

    fn shows(&self, text: &str) -> bool {
        let rows = self.screen.keys().map(|(_, y)| *y).max().unwrap_or(0);
        (0..=rows).any(|y| {
            (0..400).map(|x| self.screen.get(&(x, y)).copied().unwrap_or(' ')).collect::<String>().contains(text)
        })
    }

    fn wait_for(&mut self, text: &str) {
        let end = Instant::now() + Duration::from_secs(15);
        while !self.shows(text) {
            assert!(Instant::now() < end, "{text:?} never reached the client");
            self.frames(Duration::from_millis(50));
        }
    }
}

/// An attached desktop on which nothing happens sends nothing but the tray's
/// once-a-second numbers. Counted in frames, not in time, so a slow machine
/// cannot fail it: before the draw-on-change loop it sent about 60 a second.
/// The picture must be right all the same: typed text, a new size, a new client.
#[test]
fn an_idle_attached_desktop_sends_few_frames_and_no_stale_picture() {
    let r = Root::new("at");
    let apphost = r.cmd(&["--apphost"]).spawn().expect("spawn apphost");
    wait_socket(r.inst().join("apphost.sock"), 8);
    let daemon = r.cmd(&["--daemon"]).spawn().expect("spawn daemon");
    wait_socket(r.inst().join("daemon-ctl.sock"), 8);
    let servers = Servers { apphost, daemon };

    let mut c = Client::attach(&r, 100, 30);
    c.send(&ClientMsg::Launch {
        name: "echo".into(),
        command: "cat".into(),
        args: vec![],
        cwd: None,
        maximized: false,
        answers: vec![],
        answer_timeout: 0,
    });
    c.wait_for("echo");
    c.frames(Duration::from_secs(2));
    let idle = c.frames(Duration::from_secs(4));

    // Typed after a quiet spell, so the loop is not drawing anyway.
    c.send(&ClientMsg::Key(b"marmalade".to_vec()));
    c.wait_for("marmalade");

    // A new size: one clear, then the whole picture again.
    c.frames(Duration::from_secs(1));
    let clears = c.clears;
    c.send(&ClientMsg::Resize { w: 120, h: 34 });
    let end = Instant::now() + Duration::from_secs(15);
    while c.clears == clears {
        assert!(Instant::now() < end, "no full picture after a resize");
        c.frames(Duration::from_millis(50));
    }
    c.wait_for("marmalade");

    // A client that attaches later gets the whole picture although nothing changed.
    let _ = c.sock.shutdown(std::net::Shutdown::Both);
    drop(c);
    std::thread::sleep(Duration::from_secs(1));
    let mut c = Client::attach(&r, 120, 34);
    c.wait_for("marmalade");

    drop(servers);
    let _ = std::fs::remove_dir_all(&r.dir);
    assert!(idle <= 40, "{idle} frames in 4 s to a client of an idle desktop; the tray needs about 4");
}
