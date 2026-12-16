//! `tuiui start`: headless, idempotent daemon start (like `tmux new -d`).
//! Each test runs the real binary against a private HOME / XDG_RUNTIME_DIR /
//! USER so it never touches a real session.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Env {
    root: PathBuf,
    user: String,
}

impl Env {
    fn new(tag: &str) -> Env {
        let user = format!("st{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("start-{user}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("xdg")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        // The runtime dir must be mode 0700 and ours for tuiui to use it.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join("xdg"), std::fs::Permissions::from_mode(0o700)).unwrap();
        Env { root, user }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        c.args(args)
            .env("XDG_RUNTIME_DIR", self.root.join("xdg"))
            .env("HOME", self.root.join("home"))
            .env("USER", &self.user)
            .env_remove("TUIUI_DEBUG")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> (Output, Duration) {
        let t = Instant::now();
        let out = self.cmd(args).output().expect("run tuiui");
        (out, t.elapsed())
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.cmd(&["kill"]).output();
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn start_is_headless_and_idempotent() {
    let env = Env::new("a");
    let (out, took) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {out:?}");
    assert_eq!(stdout(&out), "tuiui: started");
    assert!(took < Duration::from_secs(6), "start took {took:?}");

    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "second start failed: {out:?}");
    assert_eq!(stdout(&out), "tuiui: already running");
}

#[test]
fn launch_works_with_no_client_attached() {
    let env = Env::new("c");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {out:?}");
    let (out, _) = env.run(&["launch", "sh", "-c", "sleep 30"]);
    assert!(out.status.success(), "launch failed: {out:?}");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (out, _) = env.run(&["ps", "--json"]);
        let last = stdout(&out);
        if out.status.success() && last.contains("sleep") {
            return;
        }
        assert!(Instant::now() < deadline, "no sleep app in ps within 5s; last: {last}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn start_json_reports_started_then_running() {
    let env = Env::new("d");
    let (out, _) = env.run(&["start", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("json");
    assert_eq!(v["started"], true);
    assert_eq!(v["running"], true);

    let (out, _) = env.run(&["start", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("json");
    assert_eq!(v["started"], false);
    assert_eq!(v["running"], true);
}

/// A headless control message is applied exactly once. The wake poke on the
/// main socket used to carry the message itself, and the unattached daemon
/// served that poke as a client, re-applying it: 5 launches gave 6 apps.
#[test]
fn headless_launch_is_applied_exactly_once() {
    let env = Env::new("once");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {out:?}");
    for _ in 0..5 {
        let (out, _) = env.run(&["launch", "sleep", "60"]);
        assert!(out.status.success(), "launch failed: {out:?}");
    }
    // Give any duplicate time to appear before counting.
    std::thread::sleep(Duration::from_millis(1500));
    let (out, _) = env.run(&["ps", "--json"]);
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("ps --json");
    let n = doc["apps"].as_array().map(|a| a.len()).unwrap_or(0);
    assert_eq!(n, 5, "5 headless launches must give 5 apps, got {n}: {doc}");
}

fn first_app(env: &Env) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (out, _) = env.run(&["ps", "--json"]);
        if let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
            if let Some(a) = doc["apps"].as_array().and_then(|a| a.first()) {
                return a.clone();
            }
        }
        assert!(Instant::now() < deadline, "no app in ps within 5s");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn start_size_and_launch_max_give_a_big_pty() {
    let env = Env::new("sz");
    let (out, _) = env.run(&["start", "--size", "180x50"]);
    assert!(out.status.success(), "start failed: {out:?}");
    let (out, _) = env.run(&["launch", "--max", "sh", "-c", "sleep 30"]);
    assert!(out.status.success(), "launch failed: {out:?}");
    // Resizes reach the apphost asynchronously: poll until the size settles.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let app = first_app(&env);
        let (c, r) = (app["cols"].as_i64().unwrap_or(0), app["rows"].as_i64().unwrap_or(0));
        if c >= 170 && r >= 40 {
            return;
        }
        assert!(Instant::now() < deadline, "app stayed {c}x{r}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn start_size_on_running_daemon_notes_and_exits_zero() {
    let env = Env::new("sz2");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success());
    let (out, _) = env.run(&["start", "--size", "180x50"]);
    assert!(out.status.success(), "{out:?}");
    let s = stdout(&out) + &String::from_utf8_lossy(&out.stderr);
    assert!(s.contains("already running"), "{s}");
    assert!(s.contains("--size"), "{s}");
}

#[test]
fn start_size_rejects_bad_values_with_exit_2() {
    let env = Env::new("sz3");
    let (out, _) = env.run(&["start", "--size", "5x5"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

/// A headless `tuiui reload` must leave a daemon running (it used to exit for
/// the reload with no client to respawn it), and the apps must survive.
#[test]
fn headless_reload_respawns_the_daemon_and_keeps_apps() {
    let env = Env::new("rl");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {out:?}");
    let (out, _) = env.run(&["launch", "sleep", "60"]);
    assert!(out.status.success(), "launch failed: {out:?}");
    let (out, _) = env.run(&["reload"]);
    assert!(out.status.success(), "reload failed: {out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "tuiui: reloaded");
    let (out, _) = env.run(&["start", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("start --json");
    assert_eq!(v["started"], false, "a daemon must already be running after a headless reload: {v}");
    let (out, _) = env.run(&["ps", "--json"]);
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("ps --json");
    assert_eq!(doc["apps"].as_array().map(|a| a.len()), Some(1), "the app survives the reload: {doc}");
}
