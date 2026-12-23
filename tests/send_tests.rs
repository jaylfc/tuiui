//! `tuiui send`: write input to an app's PTY. Each test runs the real binary against a private HOME / XDG_RUNTIME_DIR /
//! USER so it never touches a real session.

mod common;

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Env {
    root: PathBuf,
    user: String,
}

impl Env {
    fn new(tag: &str) -> Env {
        let user = format!("sn{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("send-{user}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        std::fs::create_dir_all(root.join("inst")).unwrap();
        // The runtime dir must be mode 0700 and ours for tuiui to use it.
        use std::os::unix::fs::PermissionsExt;
        for d in ["home", "tmp", "inst"] {
            std::fs::set_permissions(root.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Env { root, user }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        c.arg("--instance")
            .arg(self.root.join("inst"))
            .args(args)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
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
        let _ = common::stop(&["kill"], |a| self.cmd(a).output().expect("run tuiui"));
        std::thread::sleep(Duration::from_millis(300));
        // If `kill` is what broke, stop this test's own servers anyway: match
        // the whole command line with its private instance dir.
        let dir = self.root.join("inst");
        let servers = format!(".*/tuiui --(daemon|apphost) --instance {}", dir.display());
        let _ = Command::new("pkill").args(["-x", "-f", "--", &servers]).status();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).trim().to_string()
}

impl Env {
    /// Start the daemon and launch `script` under sh; returns the app id.
    fn app(&self, script: &str) -> u64 {
        let (out, _) = self.run(&["start"]);
        assert!(out.status.success(), "start failed: {out:?}");
        let (out, _) = self.run(&["launch", "--json", "sh", "-c", script]);
        assert!(out.status.success(), "launch failed: {out:?}");
        let v: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("launch json");
        v["app"].as_u64().expect("app id")
    }

    fn capture(&self, id: u64) -> String {
        stdout(&self.run(&["capture", &id.to_string()]).0)
    }

    /// Poll `capture` until `pred` holds (5 s); returns the last capture.
    fn wait_capture(&self, id: u64, pred: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let c = self.capture(id);
            if pred(&c) || Instant::now() > deadline {
                return c;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[test]
fn send_enter_reaches_the_app() {
    let env = Env::new("a");
    let id = env.app("stty -echo; echo ready; exec cat -v");
    env.wait_capture(id, |c| c.contains("ready"));
    let (out, _) = env.run(&["send", &id.to_string(), "--enter", "hello"]);
    assert!(out.status.success(), "send failed: {out:?}");
    assert_eq!(stdout(&out), "", "plain send prints nothing");
    let c = env.wait_capture(id, |c| c.contains("hello"));
    assert!(c.contains("hello"), "capture: {c}");
}

#[test]
fn send_keys_ctrl_c_kills_cat() {
    let env = Env::new("b");
    let id = env.app("stty -echo; echo ready; exec cat -v");
    env.wait_capture(id, |c| c.contains("ready"));
    let (out, _) = env.run(&["send", &id.to_string(), "--keys", "C-c"]);
    assert!(out.status.success(), "send failed: {out:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (out, _) = env.run(&["ps", "--json"]);
        let v: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("ps json");
        let alive = v["apps"].as_array().unwrap().iter().any(|a| a["id"] == id && a["alive"] == true);
        if !alive {
            break;
        }
        assert!(Instant::now() < deadline, "cat still alive after C-c");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn send_to_unknown_app_exits_1() {
    let env = Env::new("c");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {out:?}");
    let (out, _) = env.run(&["send", "99999", "x"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("no app 99999"), "{}", stderr(&out));
}

#[test]
fn send_with_no_apphost_exits_1() {
    let env = Env::new("d");
    let (out, _) = env.run(&["send", "1", "x"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("no apphost running"), "{}", stderr(&out));
}

#[test]
fn send_usage_error_exits_2() {
    let env = Env::new("e");
    let (out, _) = env.run(&["send", "5"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(stderr(&out).contains("usage: tuiui send"), "{}", stderr(&out));
}

#[test]
fn send_json_reports_bytes() {
    let env = Env::new("f");
    let id = env.app("stty -echo; echo ready; exec cat -v");
    env.wait_capture(id, |c| c.contains("ready"));
    let (out, _) = env.run(&["send", "--json", &id.to_string(), "--enter", "hello"]);
    assert!(out.status.success(), "send failed: {out:?}");
    assert_eq!(stdout(&out), format!(r#"{{"app":{id},"bytes":6}}"#));
}

#[test]
fn flags_after_double_dash_are_sent_as_text() {
    let env = Env::new("g");
    let id = env.app("stty -echo; echo ready; exec cat -v");
    env.wait_capture(id, |c| c.contains("ready"));
    let (out, _) = env.run(&["send", &id.to_string(), "--enter", "--", "--json"]);
    assert!(out.status.success(), "send failed: {out:?}");
    assert_eq!(stdout(&out), "");
    let c = env.wait_capture(id, |c| c.contains("--json"));
    assert!(c.contains("--json"), "capture: {c}");
}

#[test]
fn multiline_to_a_plain_app_has_no_paste_markers() {
    let env = Env::new("h");
    let id = env.app("stty -echo; echo ready; exec cat -v");
    env.wait_capture(id, |c| c.contains("ready"));
    let (out, _) = env.run(&["send", &id.to_string(), "--enter", "one\ntwo"]);
    assert!(out.status.success(), "send failed: {out:?}");
    let c = env.wait_capture(id, |c| c.contains("two"));
    assert!(c.contains("one") && c.contains("two"), "capture: {c}");
    assert!(!c.contains("^[[200~"), "markers leaked: {c}");
}

#[test]
fn multiline_to_a_2004_app_is_bracketed() {
    let env = Env::new("i");
    let id = env.app("printf '\\033[?2004h'; stty -echo; echo ready; exec cat -v");
    env.wait_capture(id, |c| c.contains("ready"));
    let (out, _) = env.run(&["send", &id.to_string(), "--enter", "one\ntwo"]);
    assert!(out.status.success(), "send failed: {out:?}");
    let c = env.wait_capture(id, |c| c.contains("^[[201~"));
    assert!(c.contains("^[[200~"), "expected paste markers: {c}");
}

/// The app's first read must hold only the text and its next one the Enter.
/// Bytes are compared as words: BSD and GNU `od` space them differently.
#[test]
fn send_enter_is_a_separate_write() {
    let env = Env::new("j");
    let id = env.app(
        "stty raw -echo opost onlcr; echo ready; \
         for n in 1 2; do dd bs=4096 count=1 2>/dev/null | od -An -tx1; echo end$n; done; sleep 30",
    );
    env.wait_capture(id, |c| c.contains("ready"));
    let (out, _) = env.run(&["send", &id.to_string(), "--enter", "hello"]);
    assert!(out.status.success(), "send failed: {out:?}");
    let c = env.wait_capture(id, |c| c.contains("end2"));
    let words: Vec<&str> = c.split_whitespace().collect();
    assert_eq!(
        words,
        ["ready", "68", "65", "6c", "6c", "6f", "end1", "0d", "end2"],
        "reads seen by the app: {c}"
    );
}

/// Bad key names and oversized input are usage errors (exit 2), refused before
/// any connection: no daemon or apphost is running in this env.
#[test]
fn send_bad_input_exits_2_before_connecting() {
    let env = Env::new("k");
    let (out, _) = env.run(&["send", "5", "--keys", "NoSuchKey"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(stderr(&out).contains("unknown key"), "{}", stderr(&out));
    // Many args, each under the OS per-argument limit, joined past the cap.
    let words: Vec<String> = (0..tuiui::paste::MAX_PASTE_BYTES / 1000 + 2).map(|_| "Up ".repeat(333)).collect();
    let mut args = vec!["send", "5", "--keys"];
    args.extend(words.iter().map(String::as_str));
    let (out, _) = env.run(&args);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}
