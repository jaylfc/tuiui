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

/// Wait for `ps --json` and hand back the rows, so a test can see an app
/// that is still alive (the launch answer comes from the daemon, not from
/// the app server).
fn ps_rows(env: &Env) -> Vec<serde_json::Value> {
    let out = env.run(&["ps", "--json"]);
    serde_json::from_str::<serde_json::Value>(&stdout(&out))
        .expect("ps --json")
        .get("apps")
        .cloned()
        .unwrap_or(serde_json::Value::Array(vec![]))
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn row_app_id(a: &serde_json::Value) -> Option<u64> {
    a.get("id").and_then(|v| v.as_u64()).or_else(|| a.get("app").and_then(|v| v.as_u64()))
}

fn row_launch_name(a: &serde_json::Value) -> Option<&str> {
    a.get("launch_name")
        .and_then(|v| v.as_str())
        .or_else(|| a.get("group").and_then(|v| v.as_str()))
        .or_else(|| a.get("name").and_then(|v| v.as_str()))
}

fn app_with_name(env: &Env, name: &str) -> Option<serde_json::Value> {
    ps_rows(env).into_iter().find(|a| row_launch_name(a) == Some(name))
}

/// A program that ends at once (`tuiui launch true`) is gone before the
/// old before/after diff could see it. The launch must still succeed and
/// name the app, quickly.
#[test]
fn a_program_that_ends_at_once_was_launched() {
    let env = Env::new("fast");
    assert!(env.run(&["start"]).status.success(), "start failed");
    let t0 = std::time::Instant::now();
    let o = env.run(&["launch", "--json", "--name", "x", "true"]);
    let took = t0.elapsed();
    assert!(o.status.success(), "launched fast: {o:?}");
    assert!(took < Duration::from_secs(2), "took {took:?}, want < 2s: {o:?}");
    let v: serde_json::Value = serde_json::from_str(&stdout(&o)).expect("launch json");
    let app = v["app"].as_u64().expect("app number");
    // The app is named by the launch name in ps, under the reported id.
    let row = app_with_name(&env, "x").expect("ps has the app named x");
    assert_eq!(row_app_id(&row), Some(app), "{row} vs app {app}");
}

/// Two launches at the same moment report each other's app when they match
/// by command or by "one new app". Each name must own its own app.
#[test]
fn two_launches_get_their_own_app() {
    let env = Env::new("par");
    assert!(env.run(&["start"]).status.success(), "start failed");
    let n = 10;
    let got: Vec<String> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let name = format!("p{i}");
                s.spawn(|| {
                    let o = env.run(&["launch", "--json", "--name", &name, "sh", "-c", "sleep 60"]);
                    (name, o)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                let (name, o) = h.join().expect("join");
                assert!(o.status.success(), "launch {name} failed: {o:?}");
                let v: serde_json::Value = serde_json::from_str(&stdout(&o)).expect("launch json");
                let app = v["app"].as_u64().expect("app");
                let row = app_with_name(&env, &name).unwrap_or_else(|| panic!("ps has no app named {name}"));
                assert_eq!(row_app_id(&row), Some(app), "{name}: launch said app {app}, ps said {}", row_app_id(&row).map(|v| v.to_string()).unwrap_or_else(|| "missing".into()));
                name
            })
            .collect()
    });
    assert_eq!(got.len(), n);
    // All ten still alive and distinct.
    let ps: Vec<_> = ps_rows(&env);
    assert!(ps.len() >= n, "{ps:?}");
    let mut ids: Vec<u64> = ps.iter().filter_map(row_app_id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), n, "ten parallel launches got {ids:?}");
}

/// A command that does not exist: exit 1 and the error of the spawn.
#[test]
fn launch_of_a_missing_command_fails_with_its_error() {
    let env = Env::new("missing");
    assert!(env.run(&["start"]).status.success(), "start failed");
    let o = env.run(&["launch", "--json", "--name", "nope", "definitely-not-a-real-binary-xyz"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(text.contains("definitely-not-a-real-binary-xyz") || text.contains("No such file") || text.contains("no such file"), "{text}");
}

/// A `Launch` line without `token` is still read (serde default).
#[test]
fn a_launch_without_a_token_is_still_read() {
    let msg: tuiui::session::ClientMsg = serde_json::from_str(
        r#"{"Launch":{"name":"n","command":"true","args":[],"cwd":null,"maximized":false,"answers":[],"answer_timeout":0}}"#,
    )
    .expect("a Launch without token");
    match msg {
        tuiui::session::ClientMsg::Launch { name, token, .. } => {
            assert_eq!(name, "n");
            assert_eq!(token, None);
        }
        other => panic!("expected Launch, got {other:?}"),
    }
}
