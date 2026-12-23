//! `tuiui launch --cwd/--name/--json`: runs the real binary against a private
//! HOME / XDG_RUNTIME_DIR / USER so it never touches a real session.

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
        let user = format!("ln{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("launch-{user}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        std::fs::create_dir_all(root.join("work")).unwrap();
        std::fs::create_dir_all(root.join("inst")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        for d in ["home", "tmp", "work", "inst"] {
            std::fs::set_permissions(root.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Env { root, user }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tuiui"))
            .arg("--instance")
            .arg(self.root.join("inst"))
            .args(args)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("USER", &self.user)
            .env_remove("TUIUI_DEBUG")
            .stdin(Stdio::null())
            .output()
            .expect("run tuiui")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = common::stop(&["kill"], |a| self.run(a));
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn launch_with_cwd_and_name_reports_id_and_lands_in_cwd() {
    let env = Env::new("a");
    let o = env.run(&["start"]);
    assert!(o.status.success(), "start failed: {o:?}");
    // Canonicalise: $TMPDIR may be a symlink and pwd prints the real path.
    let work = env.root.join("work").canonicalize().unwrap();
    let w = work.to_str().unwrap();

    let o = env.run(&["launch", "--cwd", w, "--name", "probe", "--json", "sh", "-c", "pwd; sleep 30"]);
    assert!(o.status.success(), "launch failed: {o:?}");
    let v: serde_json::Value = serde_json::from_str(&stdout(&o)).expect("launch json");
    let id = v["app"].as_u64().expect("app id");
    assert_eq!(v["name"], "probe");
    assert!(v["pid"].as_u64().is_some(), "{v}");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut row = serde_json::Value::Null;
    loop {
        let ps: serde_json::Value = serde_json::from_str(&stdout(&env.run(&["ps", "--json"]))).unwrap();
        row = ps["apps"].as_array().unwrap().iter().find(|a| a["id"] == id).cloned().unwrap_or(row);
        let text = stdout(&env.run(&["text", &id.to_string()]));
        if row["name"] == "probe" && row["cwd"] == w && text.contains(w) {
            break;
        }
        assert!(Instant::now() < deadline, "row={row} text={text:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn plain_output_and_flags_after_command_pass_through() {
    let env = Env::new("b");
    assert!(env.run(&["start"]).status.success());
    // `--json` after the command belongs to the command, not to launch.
    let o = env.run(&["launch", "sh", "-c", "sleep 30", "--json"]);
    assert!(o.status.success(), "{o:?}");
    let out = stdout(&o);
    let id: u64 = out.strip_prefix("launched app ").expect(&out).parse().expect(&out);
    let ps: serde_json::Value = serde_json::from_str(&stdout(&env.run(&["ps", "--json"]))).unwrap();
    let row = ps["apps"].as_array().unwrap().iter().find(|a| a["id"] == id).expect("row");
    assert_eq!(row["args"], serde_json::json!(["-c", "sleep 30", "--json"]));
}

#[test]
fn launch_with_bad_cwd_exits_2() {
    let env = Env::new("c");
    let o = env.run(&["launch", "--cwd", "/definitely/not/here", "true"]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
}

#[test]
fn launch_without_daemon_exits_1() {
    let env = Env::new("d");
    let o = env.run(&["launch", "--name", "x", "sh", "-c", "true"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("no daemon running"), "{o:?}");
}
