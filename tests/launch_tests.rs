//! `tuiui launch --cwd/--name/--json`: runs the real binary against a private
//! HOME / XDG_RUNTIME_DIR / USER so it never touches a real session.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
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
        std::fs::create_dir_all(root.join("xdg")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("work")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join("xdg"), std::fs::Permissions::from_mode(0o700)).unwrap();
        Env { root, user }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tuiui"))
            .args(args)
            .env("XDG_RUNTIME_DIR", self.root.join("xdg"))
            .env("HOME", self.root.join("home"))
            .env("USER", &self.user)
            .env_remove("TUIUI_DEBUG")
            .stdin(Stdio::null())
            .output()
            .expect("run tuiui")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.run(&["kill"]);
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

/// The `ps --json` document for each app, parsed.
fn ps_json(env: &Env) -> serde_json::Value {
    serde_json::from_str(&stdout(&env.run(&["ps", "--json"]))).expect("ps json")
}

/// Poll until the app row with `id` satisfies `pred` (10 s deadline).
fn poll_ps_row<F>(env: &Env, id: u64, pred: F) -> serde_json::Value
where
    F: Fn(&serde_json::Value) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut row = serde_json::Value::Null;
    loop {
        let apps = ps_json(env)["apps"].as_array().unwrap();
        row = apps
            .iter()
            .find(|a| a["id"] == id)
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if pred(&row) {
            return row;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for ps row id={id}: {row}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Rename the focused window headless via the control socket: `RenameFocused`,
/// one `RenameChar` per character, then `RenameCommit`. This changes the
/// visible label/name without touching the permanent launch name.
fn rename_focused(env: &Env, new_name: &str) {
    assert!(
        env.run(&["msg", "RenameFocused"]).status.success(),
        "RenameFocused failed"
    );
    for c in new_name.chars() {
        let msg = format!("{{\"RenameChar\":\"{c}\"}}");
        assert!(
            env.run(&["msg", &msg]).status.success(),
            "RenameChar({c}) failed"
        );
    }
    assert!(
        env.run(&["msg", "RenameCommit"]).status.success(),
        "RenameCommit failed"
    );
}

/// Poll `capture <target>` until `pred` holds (10 s); returns the last output.
fn wait_capture_by_name(env: &Env, target: &str, pred: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let c = stdout(&env.run(&["capture", target]));
        if pred(&c) {
            return c;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for capture {target}: {c}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn launch_name_stays_a_stable_address_after_rename_and_reload() {
    let env = Env::new("o");
    let o = env.run(&["start"]);
    assert!(o.status.success(), "start failed: {o:?}");

    let o = env.run(&[
        "launch",
        "--json",
        "--name",
        "seat-a",
        "sh",
        "-c",
        "exec cat -v",
    ]);
    assert!(o.status.success(), "launch failed: {o:?}");
    let v: serde_json::Value = serde_json::from_str(&stdout(&o)).expect("launch json");
    let id = v["app"].as_u64().expect("app id");

    // Rename the focused window: the visible name changes to "renamed" but the
    // permanent launch name stays "seat-a".
    rename_focused(&env, "renamed");

    let row = poll_ps_row(&env, id, |r| {
        r.get("name").and_then(|n| n.as_str()) == Some("renamed")
            && r.get("launch_name").and_then(|n| n.as_str()) == Some("seat-a")
    });
    assert_eq!(
        row.get("launch_name").and_then(|n| n.as_str()),
        Some("seat-a"),
        "launch name must not follow the rename: {row}"
    );

    // Addressing by the original launch name keeps working after the rename.
    let out = env.run(&["send", "seat-a", "--enter", "hello"]);
    assert!(out.status.success(), "send by launch name failed: {o:?}", o = out);
    let c = wait_capture_by_name(&env, "seat-a", |c| c.contains("hello"));
    assert!(c.contains("hello"), "capture by launch name: {c}");

    // The launch name survives a reload (apphost keeps the apps).
    let o = env.run(&["reload"]);
    assert!(o.status.success(), "reload failed: {o:?}");
    let row = poll_ps_row(&env, id, |r| r.get("id").and_then(|n| n.as_u64()) == Some(id));
    assert_eq!(
        row.get("launch_name").and_then(|n| n.as_str()),
        Some("seat-a"),
        "launch name must survive reload: {row}"
    );

    let out = env.run(&["send", "seat-a", "--enter", "hello2"]);
    assert!(out.status.success(), "send by launch name after reload failed: {o:?}", o = out);
    let c = wait_capture_by_name(&env, "seat-a", |c| c.contains("hello2"));
    assert!(c.contains("hello2"), "capture by launch name after reload: {c}");
}

#[test]
fn duplicate_launch_name_is_refused() {
    let env = Env::new("p");
    let o = env.run(&["start"]);
    assert!(o.status.success(), "start failed: {o:?}");
    let o = env.run(&["launch", "--name", "seat-a", "sh", "-c", "sleep 30"]);
    assert!(o.status.success(), "first launch failed: {o:?}");
    let o = env.run(&["launch", "--name", "seat-a", "sh", "-c", "sleep 30"]);
    assert!(!o.status.success(), "duplicate launch should be refused: {o:?}");
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(stderr.contains("seat-a"), "stderr: {stderr}");
}
