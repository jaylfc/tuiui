//! SIGUSR1 must not end the app server. Some tmux tools send it so the server
//! makes its socket again; the default action ends the process, and every app
//! in it. Unix only. Each test has its own instance and stops only the pids it
//! started, also when an assert fails.

#![cfg(unix)]

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tuiui::apphost::proto::{recv, send, AppListEntry, HostEvt, HostReq};

const LINE: &str = "apphost: SIGUSR1 received, ignored";
/// On Linux SIGUSR1 is signal 10. In `SigIgn` / `SigBlk` that is bit 9, value 0x200.
#[cfg(target_os = "linux")]
const SIGUSR1_BIT: u64 = 0x200;

/// A private root for one instance: private HOME / TMPDIR / XDG_CONFIG_HOME and
/// an instance directory, with XDG_RUNTIME_DIR removed. `--instance` routes
/// every socket here.
struct Root {
    dir: PathBuf,
}

impl Root {
    fn new(tag: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("usr1-{tag}{}", std::process::id()));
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

    fn log_path(&self) -> PathBuf {
        self.dir.join("home").join("tuiui-debug.log")
    }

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

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// One process this test started. Drop stops that pid and reaps it.
struct Started {
    child: Child,
}

impl Started {
    fn spawn(r: &Root, args: &[&str]) -> Self {
        let child = r
            .cmd(args)
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {args:?}: {e}"));
        Started { child }
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An app the app server started. Drop stops that pid only.
struct AppPid(u32);

impl Drop for AppPid {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0 as libc::pid_t, libc::SIGKILL) };
    }
}

fn wait_socket(path: PathBuf, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if UnixStream::connect(&path).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the socket {path:?} never came up");
}

fn sigusr1(pid: u32) {
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGUSR1) };
    assert_eq!(
        rc,
        0,
        "SIGUSR1 to {pid}: {}",
        std::io::Error::last_os_error()
    );
}

fn read_log(r: &Root) -> String {
    std::fs::read_to_string(r.log_path()).unwrap_or_default()
}

/// The log text once it holds `line`, or whatever it holds after `secs`.
fn wait_log(r: &Root, line: &str, secs: u64) -> String {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let log = read_log(r);
        if log.contains(line) || Instant::now() >= deadline {
            return log;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn show(o: &std::process::Output) -> String {
    format!(
        "{} stdout={:?} stderr={:?}",
        o.status,
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Start `sleep 60` through the desktop, the way the replace tests do.
fn launch_sleep(r: &Root) -> u32 {
    let out = r
        .cmd(&["launch", "--json", "sleep", "60"])
        .output()
        .expect("launch");
    assert!(out.status.success(), "launch failed: {}", show(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("launch json");
    v["pid"].as_u64().expect("pid") as u32
}

#[cfg(target_os = "linux")]
fn sig_mask(status: &str, field: &str) -> u64 {
    let line = status
        .lines()
        .find(|l| l.starts_with(field))
        .unwrap_or_else(|| panic!("no {field} in {status}"));
    let hex = line
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("no value in {line}"));
    u64::from_str_radix(&hex[..hex.len().min(16)], 16).unwrap_or_else(|e| panic!("mask {hex}: {e}"))
}

fn quiet(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::WouldBlock
    )
}

/// A frontend that stays connected: the roster is read, later events arrive on
/// `events`. A read that times out is tried again; the connection is not closed.
struct Desktop {
    writer: UnixStream,
    events: mpsc::Receiver<Result<HostEvt, String>>,
}

impl Desktop {
    fn connect(sock: &Path) -> Self {
        let writer = UnixStream::connect(sock).unwrap_or_else(|e| panic!("connect {sock:?}: {e}"));
        writer
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let reader = writer.try_clone().unwrap();
        let (tx, events) = mpsc::channel();
        std::thread::spawn(move || {
            let mut r = BufReader::new(reader);
            loop {
                match recv::<HostEvt, _>(&mut r) {
                    Ok(Some(evt)) => {
                        if tx.send(Ok(evt)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        let _ = tx.send(Err("the connection closed".into()));
                        return;
                    }
                    Err(e) if quiet(&e) => continue,
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string()));
                        return;
                    }
                }
            }
        });
        let desk = Desktop { writer, events };
        match desk.wait_for(5, |e| matches!(e, HostEvt::Roster { .. })) {
            Some(HostEvt::Roster { .. }) => desk,
            other => panic!("no roster on the new connection: {other:?}"),
        }
    }

    fn wait_for(&self, secs: u64, want: impl Fn(&HostEvt) -> bool) -> Option<HostEvt> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            match self.events.recv_timeout(left) {
                Ok(Ok(evt)) if want(&evt) => return Some(evt),
                Ok(Ok(_)) => continue,
                Ok(Err(e)) => panic!("the connection ended: {e}"),
                Err(mpsc::RecvTimeoutError::Timeout) => return None,
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the connection reader ended"),
            }
        }
    }

    fn list(&mut self) -> Vec<AppListEntry> {
        send(&mut self.writer, &HostReq::ListApps)
            .unwrap_or_else(|e| panic!("the same connection did not take the list request: {e}"));
        match self.wait_for(5, |e| matches!(e, HostEvt::AppList { .. })) {
            Some(HostEvt::AppList { apps }) => apps,
            _ => panic!("the same connection did not answer with the list of apps"),
        }
    }
}

/// One SIGUSR1 is noted and the app server keeps serving.
#[test]
fn sigusr1_does_not_end_the_app_server() {
    let r = Root::new("one");
    let mut server = Started::spawn(&r, &["--apphost"]);
    let sock = r.inst().join("apphost.sock");
    wait_socket(sock.clone(), 8);
    sigusr1(server.child.id());
    let log = wait_log(&r, LINE, 5);
    let status = server.child.try_wait().expect("try_wait");
    let again = UnixStream::connect(&sock);
    assert!(
        log.contains(LINE),
        "the log never held the line within 5s:\n{log}"
    );
    assert!(status.is_none(), "the app server ended: {status:?}");
    again.expect("a new connection to the socket");
}

/// A burst of signals neither ends the process nor stops new connections.
#[test]
fn many_signals_do_no_harm() {
    let r = Root::new("many");
    let mut server = Started::spawn(&r, &["--apphost"]);
    let sock = r.inst().join("apphost.sock");
    wait_socket(sock.clone(), 8);
    let pid = server.child.id();
    for _ in 0..1000 {
        sigusr1(pid);
    }
    let status = server.child.try_wait().expect("try_wait");
    let again = UnixStream::connect(&sock);
    assert!(status.is_none(), "the app server ended: {status:?}");
    again.expect("a new connection to the socket");
}

/// The program the app server starts does not inherit an ignore or a block of
/// SIGUSR1. A handler is cleared by exec; an ignore or a block would not be.
#[cfg(target_os = "linux")]
#[test]
fn an_app_gets_the_signal_as_usual() {
    let r = Root::new("app");
    let _apphost = Started::spawn(&r, &["--apphost"]);
    wait_socket(r.inst().join("apphost.sock"), 8);
    let _daemon = Started::spawn(&r, &["--daemon"]);
    wait_socket(r.inst().join("daemon-ctl.sock"), 8);
    let app = AppPid(launch_sleep(&r));
    let status = std::fs::read_to_string(format!("/proc/{}/status", app.0))
        .unwrap_or_else(|e| panic!("/proc/{}/status: {e}", app.0));
    assert_eq!(
        sig_mask(&status, "SigIgn:") & SIGUSR1_BIT,
        0,
        "SIGUSR1 is ignored:\n{status}"
    );
    assert_eq!(
        sig_mask(&status, "SigBlk:") & SIGUSR1_BIT,
        0,
        "SIGUSR1 is blocked:\n{status}"
    );
}

/// A desktop that stays connected, and the app it opened, survive a run of
/// signals. `SA_RESTART` does not cover `poll` or a read with a time limit, so
/// a read that ends with `ErrorKind::Interrupted` must be tried again: this
/// same connection has to answer afterwards.
#[test]
fn a_connected_desktop_and_its_app_survive() {
    let r = Root::new("desk");
    let mut apphost = Started::spawn(&r, &["--apphost"]);
    let sock = r.inst().join("apphost.sock");
    wait_socket(sock.clone(), 8);
    let mut daemon = Started::spawn(&r, &["--daemon"]);
    wait_socket(r.inst().join("daemon-ctl.sock"), 8);
    // Open the long-lived connection first, then the app, so both are up while
    // the signals arrive. The list is asked on this same socket afterwards.
    let mut desk = Desktop::connect(&sock);
    let app = AppPid(launch_sleep(&r));
    let pid = apphost.child.id();
    for _ in 0..20 {
        sigusr1(pid);
        std::thread::sleep(Duration::from_millis(10));
    }
    let apps = desk.list();
    let row = apps.iter().find(|a| a.pid == Some(app.0));
    let host = apphost.child.try_wait().expect("apphost try_wait");
    let desk_proc = daemon.child.try_wait().expect("daemon try_wait");
    assert!(
        row.is_some_and(|a| a.alive),
        "the app is not alive in the list: {apps:?}"
    );
    assert!(host.is_none(), "the app server ended: {host:?}");
    assert!(desk_proc.is_none(), "the desktop ended: {desk_proc:?}");
    assert_eq!(
        unsafe { libc::kill(app.0 as libc::pid_t, 0) },
        0,
        "the app process is gone"
    );
}
