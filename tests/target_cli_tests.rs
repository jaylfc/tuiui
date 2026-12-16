//! App targets by name on the scripting CLI. Each test runs the real binary
//! against a private HOME / XDG_RUNTIME_DIR / USER.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Env {
    root: PathBuf,
    user: String,
}

impl Env {
    fn new(tag: &str) -> Env {
        let user = format!("tg{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("target-{user}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("xdg")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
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

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run tuiui")
    }

    /// Start the daemon.
    fn start(&self) {
        let out = self.run(&["start"]);
        assert!(out.status.success(), "start failed: {out:?}");
    }

    /// Launch `script` under sh with window name `name`; returns the app id.
    fn named(&self, name: &str, script: &str) -> u64 {
        let out = self.run(&["launch", "--json", "--name", name, "sh", "-c", script]);
        assert!(out.status.success(), "launch failed: {out:?}");
        let v: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("launch json");
        v["app"].as_u64().expect("app id")
    }

    /// Poll `capture <target>` until `pred` holds (5 s); returns the last output.
    fn wait_capture(&self, target: &str, pred: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let c = stdout(&self.run(&["capture", target]));
            if pred(&c) || Instant::now() > deadline {
                return c;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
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

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).trim().to_string()
}

const CAT: &str = "stty -echo; echo ready; exec cat -v";

#[test]
fn ps_reports_the_launch_name() {
    let env = Env::new("a");
    env.start();
    let id = env.named("foo-bar", CAT);
    let out = env.run(&["ps", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("ps json");
    let row = v["apps"].as_array().unwrap().iter().find(|a| a["id"] == id).expect("row");
    assert_eq!(row["name"], "foo-bar");
}

#[test]
fn send_and_capture_by_name_and_prefix() {
    let env = Env::new("b");
    env.start();
    env.named("foo-bar", CAT);
    env.wait_capture("foo-bar", |c| c.contains("ready"));
    let out = env.run(&["send", "foo-bar", "--enter", "hi"]);
    assert!(out.status.success(), "send failed: {out:?}");
    let c = env.wait_capture("foo", |c| c.contains("hi"));
    assert!(c.contains("hi"), "capture: {c}");
}

#[test]
fn unknown_name_exits_1() {
    let env = Env::new("c");
    env.start();
    for args in [["send", "nosuch", "x"], ["capture", "nosuch", ""], ["text", "nosuch", ""]] {
        let args: Vec<&str> = args.iter().copied().filter(|a| !a.is_empty()).collect();
        let out = env.run(&args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert!(stderr(&out).contains("no app named nosuch"), "{args:?}: {}", stderr(&out));
    }
}

#[test]
fn ambiguous_prefix_exits_2_and_lists_ids() {
    let env = Env::new("d");
    env.start();
    let a = env.named("dup-a", CAT);
    let b = env.named("dup-b", CAT);
    let out = env.run(&["capture", "dup"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let e = stderr(&out);
    assert!(e.contains(&format!("matches apps {a}, {b}; use an id")), "{e}");
    // The same rule applies to the other commands.
    let out = env.run(&["send", "dup", "x"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let out = env.run(&["kill-app", "dup"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

#[test]
fn restart_by_name() {
    let env = Env::new("e");
    env.start();
    let id = env.named("foo-bar", CAT);
    env.wait_capture("foo-bar", |c| c.contains("ready"));
    let out = env.run(&["restart", "foo-bar", "--", "sh", "-c", "echo two; sleep 30"]);
    assert!(out.status.success(), "restart failed: {out:?}");
    assert!(stdout(&out).starts_with(&format!("restarted app {id} ")), "{}", stdout(&out));
    let c = env.wait_capture("foo-bar", |c| c.contains("two"));
    assert!(c.contains("two"), "capture: {c}");
}

#[test]
fn kill_app_by_name() {
    let env = Env::new("f");
    env.start();
    let id = env.named("foo-bar", CAT);
    let out = env.run(&["kill-app", "foo-bar"]);
    assert!(out.status.success(), "kill-app failed: {out:?}");
    assert!(stdout(&out).contains(&format!("app {id}")), "{}", stdout(&out));
}

#[test]
fn numeric_unknown_id_keeps_its_error() {
    let env = Env::new("g");
    env.start();
    let out = env.run(&["capture", "99999"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("no app 99999"), "{}", stderr(&out));
}
