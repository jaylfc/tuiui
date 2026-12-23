//! Scriptability: no CLI subcommand may wait on a terminal or hang when run
//! from a script (stdin = /dev/null), and bare attach modes refuse politely.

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
        let user = format!("nt{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("notty-{user}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        std::fs::create_dir_all(root.join("inst")).unwrap();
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
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

#[test]
fn subcommands_fail_fast_without_a_daemon() {
    let env = Env::new("a");
    let cases: &[&[&str]] = &[
        &["ps"],
        &["ps", "--json"],
        &["text", "1"],
        &["kill-app", "1"],
        &["launch", "true"],
        &["tile"],
        &["msg", "\"TileAll\""],
        &["theme", "dark"],
        &["reload"],
    ];
    for args in cases {
        let (out, took) = env.run(args);
        assert!(!out.status.success(), "{args:?} should fail with no daemon: {out:?}");
        assert!(took < Duration::from_secs(5), "{args:?} took {took:?}");
        let err = stderr(&out);
        assert!(!err.contains("Os {"), "{args:?} leaked a debug dump: {err}");
        assert!(err.contains("tuiui"), "{args:?} printed no clear line: {err:?}");
        assert!(err.trim().lines().count() == 1, "{args:?} should print one line: {err:?}");
    }
}

#[test]
fn bare_modes_need_a_terminal() {
    let env = Env::new("b");
    for args in [&["attach"][..], &["open"][..], &[][..]] {
        let (out, took) = env.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(took < Duration::from_secs(2), "{args:?} took {took:?}");
        assert!(stderr(&out).contains("needs a terminal (stdin is not a TTY)"), "{args:?}: {}", stderr(&out));
    }
    let sock = env.root.join("inst");
    let entries: Vec<_> = std::fs::read_dir(&sock).unwrap().collect();
    assert!(entries.is_empty(), "no daemon socket may be created: {entries:?}");
}

#[test]
fn view_without_a_terminal_exits_2() {
    let env = Env::new("v");
    let (out, took) = env.run(&["view", "1"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(took < Duration::from_secs(5), "took {took:?}");
    assert!(!stderr(&out).contains("Os {"), "{}", stderr(&out));
}

#[test]
fn ps_json_rows_have_name_and_cwd() {
    let env = Env::new("c");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "{out:?}");
    let (out, _) = env.run(&["launch", "sh", "-c", "sleep 30"]);
    assert!(out.status.success(), "{out:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (out, _) = env.run(&["ps", "--json"]);
        if out.status.success() {
            let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
            if let Some(row) = v["apps"].as_array().and_then(|a| a.first()) {
                assert!(row["name"].as_str().is_some_and(|n| !n.is_empty()), "{row}");
                assert!(row.get("cwd").is_some(), "{row}");
                assert!(row["cwd"].is_string(), "apphost knows its cwd: {row}");
                return;
            }
        }
        assert!(Instant::now() < deadline, "no app in ps within 5s");
        std::thread::sleep(Duration::from_millis(100));
    }
}
