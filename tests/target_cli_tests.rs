//! App targets by name on the scripting CLI. Each test runs the real binary
//! against a private HOME / XDG_RUNTIME_DIR / USER.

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
        let _ = common::stop(&["kill"], |a| self.cmd(a).output().expect("run tuiui"));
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
    let out = common::stop(&["restart", "foo-bar", "--", "sh", "-c", "echo two; sleep 30"], |a| env.run(a));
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
    let out = common::stop(&["kill-app", "foo-bar"], |a| env.run(a));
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

/// A private root whose one instance directory is named on every command, so
/// nothing here can look anywhere shared. Window titles follow app titles.
struct Inst {
    root: PathBuf,
}

impl Inst {
    fn new(tag: &str) -> Inst {
        use std::os::unix::fs::PermissionsExt;
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{tag}{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["tmp", "xdg", "home/.config/tuiui"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::set_permissions(root.join("xdg"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(root.join("home/.config/tuiui/config.toml"), "follow_app_titles = true\n").unwrap();
        let i = Inst { root };
        let out = i.run(&["start"]);
        assert!(out.status.success(), "start failed: {out:?}");
        i
    }

    /// Run `tuiui --instance <root>/i <args>`.
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tuiui"))
            .arg("--instance")
            .arg(self.root.join("i"))
            .args(args)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("XDG_RUNTIME_DIR", self.root.join("xdg"))
            .env("XDG_CONFIG_HOME", self.root.join("home/.config"))
            .env("USER", "tg")
            .env_remove("TUIUI_DEBUG")
            .stdin(Stdio::null())
            .output()
            .expect("run tuiui")
    }

    /// Attach a client and drain its frames: window names only follow app
    /// titles while one is attached. It stays attached until the daemon goes.
    fn attach(&self) {
        use std::io::Write;
        let mut s = std::os::unix::net::UnixStream::connect(self.root.join("i/daemon.sock")).expect("attach");
        s.write_all(b"{\"Resize\":{\"w\":120,\"h\":40}}\n").expect("send the size");
        std::thread::spawn(move || std::io::copy(&mut s, &mut std::io::sink()));
    }

    /// `launch --json <args>`; returns the app id.
    fn launch(&self, args: &[&str]) -> u64 {
        let out = self.run(&[&["launch", "--json"], args].concat());
        assert!(out.status.success(), "launch failed: {out:?}");
        let v: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("launch json");
        v["app"].as_u64().expect("app id")
    }

    /// Wait until `ps --json` shows app `id` under the name `name`.
    fn wait_name(&self, id: u64, name: &str) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let ps = stdout(&self.run(&["ps", "--json"]));
            let v: serde_json::Value = serde_json::from_str(&ps).unwrap_or_default();
            let hit = v["apps"].as_array().is_some_and(|a| a.iter().any(|a| a["id"] == id && a["name"] == name));
            if hit {
                return;
            }
            assert!(Instant::now() < deadline, "app {id} never showed the name {name}: {ps}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Type `text` into `target`, then read it back through `target`.
    fn round_trip(&self, target: &str, text: &str) {
        let out = self.run(&["send", target, "--enter", text]);
        assert!(out.status.success(), "send {target} failed: {}", stderr(&out));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let out = self.run(&["capture", target]);
            assert!(out.status.success(), "capture {target} failed: {}", stderr(&out));
            if stdout(&out).contains(text) {
                return;
            }
            assert!(Instant::now() < deadline, "{text} never reached {target}: {}", stdout(&out));
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Inst {
    fn drop(&mut self) {
        let _ = common::stop(&["kill"], |a| self.run(a));
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A shell script that sets the window title to `title`, then echoes input.
fn titled(title: &str) -> String {
    format!("stty -echo; printf '\\033]2;{title}\\007'; exec cat -v")
}

#[test]
fn launch_name_survives_a_title_change_and_a_reload() {
    let i = Inst::new("tn");
    i.attach();
    let id = i.launch(&["--name", "seat-a", "sh", "-c", &titled("Other title")]);
    i.wait_name(id, "Other title");
    i.round_trip("seat-a", "first");
    let out = i.run(&["reload"]);
    assert!(out.status.success(), "reload failed: {out:?}");
    i.attach();
    i.wait_name(id, "Other title");
    i.round_trip("seat-a", "second");
    // The current name still works too.
    i.round_trip("Other title", "third");
}

#[test]
fn a_title_never_captures_another_apps_launch_name() {
    let i = Inst::new("th");
    i.attach();
    let a = i.launch(&["--name", "seat-a", "sh", "-c", &titled("Elsewhere")]);
    let b = i.launch(&["--name", "seat-b", "sh", "-c", &titled("seat-a")]);
    i.wait_name(a, "Elsewhere");
    i.wait_name(b, "seat-a");
    let out = common::stop(&["kill-app", "seat-a"], |a| i.run(a));
    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains(&format!("app {a}")), "the title captured the address: {}", stdout(&out));
    i.round_trip("seat-b", "still here");
}

#[test]
fn a_taken_launch_name_is_refused() {
    let i = Inst::new("td");
    let id = i.launch(&["--name", "seat-a", "cat"]);
    let out = i.run(&["launch", "--name", "seat-a", "cat"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains(&format!("app {id}")), "{}", stderr(&out));
    // Without --name the same command may run as often as you like.
    let x = i.launch(&["cat"]);
    let y = i.launch(&["cat"]);
    assert_ne!(x, y);
    // Names that could never be used as a target are usage errors.
    for bad in ["", " ", "42"] {
        let out = i.run(&["launch", "--name", bad, "cat"]);
        assert_eq!(out.status.code(), Some(2), "--name {bad:?}: {out:?}");
    }
}
