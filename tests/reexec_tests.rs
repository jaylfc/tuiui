//! A client that outlives `tuiui reload` moves to the file now at the path it
//! was started from: a copy of the real binary on a pty, with a private HOME
//! and its own `--instance`.
//!
//! Linux only: the assertions read `/proc/<pid>/exe`.
#![cfg(target_os = "linux")]

use portable_pty::{native_pty_system, Child, CommandBuilder, PtyPair, PtySize};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_tuiui");

/// Run a shell snippet with `$1` and `$2`. Files that will be executed are
/// written by a child, so no thread of this process ever holds them open for
/// writing while another one forks (that is ETXTBSY).
fn sh(script: &str, a: &Path, b: &Path) {
    let ok = Command::new("sh").args(["-c", script, "sh"]).args([a, b]).status().unwrap().success();
    assert!(ok, "setup step failed: {script}");
}

/// One attached client, running a copy of the binary from its own folder.
struct Seat {
    dir: PathBuf,
    exe: PathBuf,
    pty: PtyPair,
    client: Box<dyn Child + Send + Sync>,
}

impl Seat {
    fn start(tag: &str, args: &[&str]) -> Seat {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("rx{tag}{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["home", "tmp", "xdg", "i"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            std::fs::set_permissions(dir.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let exe = dir.join("tuiui");
        sh("cp \"$1\" \"$2\" && chmod 755 \"$2\"", Path::new(BIN), &exe);
        let size = PtySize { rows: 40, cols: 120, pixel_width: 0, pixel_height: 0 };
        let pty = native_pty_system().openpty(size).unwrap();
        let mut cmd = CommandBuilder::new(&exe);
        cmd.env_clear();
        for (k, v) in env_of(&dir) {
            cmd.env(k, v);
        }
        cmd.arg("--instance");
        cmd.arg(dir.join("i"));
        cmd.args(args);
        cmd.cwd(&dir);
        let mut out = pty.master.try_clone_reader().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while matches!(out.read(&mut buf), Ok(n) if n > 0) {}
        });
        let client = pty.slave.spawn_command(cmd).unwrap();
        let mut seat = Seat { dir, exe, pty, client };
        seat.wait_attached("at start");
        seat
    }

    /// `tuiui --instance <dir> <args>` with the ORIGINAL binary.
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.arg("--instance").arg(self.dir.join("i")).args(args).env_clear().envs(env_of(&self.dir)).stdin(Stdio::null());
        c
    }

    /// Run a command that has to succeed; returns its trimmed stdout.
    fn cli(&self, args: &[&str]) -> String {
        let o = self.command(args).output().expect("run tuiui");
        assert!(o.status.success(), "{args:?}: {o:?}");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// `tuiui reload`. It can miss the moment between the two daemons when the
    /// client starts the next one quickly, and then says the old one did not
    /// exit; the assertions after it judge what happened.
    fn reload(&self) {
        let o = self.command(&["reload"]).output().expect("run tuiui");
        let missed = String::from_utf8_lossy(&o.stderr).contains("did not exit for the reload");
        assert!(o.status.success() || missed, "reload: {o:?}");
    }

    fn attached(&self) -> bool {
        let Ok(mut s) = UnixStream::connect(self.dir.join("i/daemon-ctl.sock")) else { return false };
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        if s.write_all(b"\"AttachStatus\"\n").is_err() {
            return false;
        }
        let mut line = String::new();
        let _ = BufReader::new(s).read_line(&mut line);
        line.contains("\"attached\":true")
    }

    /// Attached on every poll for a while: a wake poke also reads as attached
    /// for a moment. The client must be alive the whole time.
    fn wait_attached(&mut self, when: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut streak = 0;
        while streak < 10 {
            let gone = self.client.try_wait().unwrap();
            assert!(gone.is_none(), "{when}: the client exited: {gone:?}");
            assert!(Instant::now() < deadline, "{when}: no client attached");
            streak = if self.attached() { streak + 1 } else { 0 };
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The inode of the program the client process runs.
    fn client_inode(&self) -> u64 {
        let pid = self.client.process_id().unwrap();
        std::fs::metadata(format!("/proc/{pid}/exe")).expect("client is running").ino()
    }

    fn launch_sleep(&self) -> u64 {
        let v: serde_json::Value = serde_json::from_str(&self.cli(&["launch", "--json", "sleep", "300"])).unwrap();
        v["pid"].as_u64().unwrap()
    }

    fn app_pids(&self) -> Vec<u64> {
        let v: serde_json::Value = serde_json::from_str(&self.cli(&["ps", "--json"])).unwrap();
        v["apps"].as_array().unwrap().iter().filter_map(|a| a["pid"].as_u64()).collect()
    }

    /// Move another file over the client's path; returns its inode.
    fn replace(&self, script: &str) -> u64 {
        let next = self.dir.join("next");
        sh(script, Path::new(BIN), &next);
        let ino = std::fs::metadata(&next).unwrap().ino();
        std::fs::rename(&next, &self.exe).unwrap();
        ino
    }

    /// End the instance and check the client left the terminal as it found it.
    fn end(mut self) {
        self.cli(&["kill"]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.client.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the client outlived `kill`");
            std::thread::sleep(Duration::from_millis(50));
        }
        let fd = self.pty.master.as_raw_fd().unwrap();
        // SAFETY: termios is plain data and fd is the open pty master.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(fd, &mut t) }, 0);
        let cooked = libc::ICANON | libc::ECHO;
        assert_eq!(t.c_lflag & cooked, cooked, "the terminal was left in raw mode");
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let _ = self.command(&["kill"]).output();
        let _ = self.client.kill();
        let _ = self.client.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env_of(dir: &Path) -> Vec<(&'static str, std::ffi::OsString)> {
    vec![
        ("HOME", dir.join("home").into()),
        ("TMPDIR", dir.join("tmp").into()),
        ("XDG_RUNTIME_DIR", dir.join("xdg").into()),
        ("XDG_CONFIG_HOME", dir.join("home/.config").into()),
        ("PATH", "/usr/bin:/bin".into()),
        ("SHELL", "/bin/sh".into()),
        ("TERM", "xterm-256color".into()),
        ("USER", "it".into()),
    ]
}

/// A build that differs in bytes and still runs.
const NEW_BUILD: &str = "cp \"$1\" \"$2\" && printf x >> \"$2\" && chmod 755 \"$2\"";

fn moves_to_the_new_file(tag: &str, args: &[&str]) {
    let mut seat = Seat::start(tag, args);
    let app = seat.launch_sleep();
    let pid = seat.client.process_id();
    let new = seat.replace(NEW_BUILD);
    seat.reload();
    seat.wait_attached("after the reload");
    assert_eq!(seat.client.process_id(), pid);
    assert_eq!(seat.client_inode(), new, "the client still runs the old file");
    assert!(seat.app_pids().contains(&app), "the app did not survive");
    seat.end();
}

#[test]
fn reload_moves_the_attached_client_to_the_new_file() {
    moves_to_the_new_file("n", &[]);
}

#[test]
fn reload_moves_an_open_client_to_the_new_file() {
    moves_to_the_new_file("o", &["open"]);
}

/// The same bytes renamed in: no exec, and the daemon is started from the path,
/// not from a name that ends in ` (deleted)`.
#[test]
fn the_same_build_renamed_in_keeps_the_client_and_the_path() {
    let mut seat = Seat::start("s", &[]);
    let old = seat.client_inode();
    seat.replace("cp \"$1\" \"$2\" && chmod 755 \"$2\"");
    seat.reload();
    seat.wait_attached("after the reload");
    assert_eq!(seat.client_inode(), old);
    let log = std::fs::read_to_string(seat.dir.join("home/tuiui-debug.log")).unwrap();
    // The client normally starts the next daemon (`reload` does it for a slow
    // one), and must name the path, not fall back to `/proc/self/exe`.
    assert!(!log.contains("daemon: spawning /proc/self/exe"), "{log}");
    assert!(!log.contains("(deleted) --daemon"), "{log}");
    assert!(!log.contains("reexec: "));
    seat.end();
}

#[test]
fn a_new_file_that_does_not_run_leaves_the_old_client_attached() {
    let mut seat = Seat::start("b", &[]);
    let app = seat.launch_sleep();
    let old = seat.client_inode();
    seat.replace("printf '#!/bin/sh\\nexit 1\\n' > \"$2\" && chmod 755 \"$2\" && : \"$1\"");
    seat.reload();
    seat.wait_attached("after the reload");
    assert_eq!(seat.client_inode(), old);
    assert!(seat.app_pids().contains(&app), "the app did not survive");
    let log = std::fs::read_to_string(seat.dir.join("home/tuiui-debug.log")).unwrap();
    assert!(log.contains("reexec: "), "nothing was logged");
    seat.end();
}
