//! `tuiui wait`: agent-state polling against the real binary. Private HOME /
//! XDG_RUNTIME_DIR / USER like `tests/start_tests.rs`; the daemon is killed in
//! `Drop`.

mod common;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

struct Env {
    root: std::path::PathBuf,
    user: String,
}

impl Env {
    fn new(tag: &str) -> Env {
        let user = format!("wt{}{}", std::process::id(), tag);
        let root = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("wait-{user}"));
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

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.cmd(args).output().expect("run tuiui")
    }

    /// Spawn `tuiui wait` and bound its exit (its default timeout is 600 s).
    fn wait_bounded(&self, args: &[&str]) -> std::process::ExitStatus {
        let mut child = self
            .cmd(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn wait");
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status,
                Ok(None) | Err(_) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    return child.wait().expect("wait for killed wait");
                }
                _ => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    /// Start the daemon.
    fn start(&self) {
        let out = self.run(&["start"]);
        assert!(out.status.success(), "start failed: {out:?}");
    }

    /// Launch `sh -c script` under window `name`; returns (app id, pid).
    fn launched(&self, name: &str, script: &str) -> (u64, u32) {
        let out = self.run(&["launch", "--json", "--name", name, "sh", "-c", script]);
        assert!(out.status.success(), "launch failed: {out:?}");
        let v: Value = serde_json::from_str(&stdout(&out)).expect("launch json");
        (
            v["app"].as_u64().expect("app id"),
            v["pid"].as_u64().expect("pid") as u32,
        )
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = common::stop(&["kill"], |a| self.cmd(a).output().expect("run tuiui"));
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn stderr(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stderr).trim().to_string()
}

/// Write a fake Claude session registry file for `pid` under the test HOME.
fn fake_session(env: &Env, pid: u32, status: &str, waiting_for: Option<&str>, status_updated_at: u64) {
    let d = env.root.join("home").join(".claude/sessions");
    std::fs::create_dir_all(&d).unwrap();
    let mut s = format!(
        "{{\"pid\":{pid},\"sessionId\":\"s-{pid}\",\"name\":\"sess-{pid}\",\"status\":\"{status}\",\"statusUpdatedAt\":{status_updated_at}"
    );
    if let Some(w) = waiting_for {
        s.push_str(&format!(",\"waitingFor\":\"{w}\""));
    }
    s.push('}');
    std::fs::write(d.join(format!("{pid}.json")), s).unwrap();
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[test]
fn wait_for_idle_returns_zero_at_once() {
    let env = Env::new("idle");
    env.start();
    let (app, pid) = env.launched("seat-one", "sleep 30");
    fake_session(&env, pid, "idle", None, 5000);

    let out = env.run(&["wait", &app.to_string(), "--for", "idle"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "idle");

    let out = env.run(&["wait", &app.to_string(), "--for", "idle", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v: Value = serde_json::from_str(&stdout(&out)).expect("json");
    assert_eq!(v["app"], app);
    assert_eq!(v["state"], "idle");
    assert_eq!(v["state_since"], 5000);
}

#[test]
fn wait_by_name_works() {
    let env = Env::new("nm");
    env.start();
    let (app, pid) = env.launched("seat-two", "sleep 30");
    fake_session(&env, pid, "idle", None, 0);

    let out = env.run(&["wait", "seat-two", "--for", "idle"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "idle");
    let _ = app;
}

#[test]
fn wait_for_list_matches_first_reached() {
    let env = Env::new("lst");
    env.start();
    let (app, pid) = env.launched("seat-three", "sleep 30");
    fake_session(&env, pid, "waiting", Some("input needed"), 7000);

    let out = env.run(&["wait", &app.to_string(), "--for", "idle,blocked"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "blocked");
}

#[test]
fn wait_after_stale_state_times_out() {
    let env = Env::new("stale");
    env.start();
    let (app, pid) = env.launched("seat-four", "sleep 30");
    fake_session(&env, pid, "idle", None, 1000);

    // state_since (1000) is not > now: the idle is stale, never counts.
    let out = env.run(&["wait", &app.to_string(), "--for", "idle", "--after", &now_ms().to_string(), "--timeout", "1"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");

    // Without --after the already-idle state returns at once.
    let out = env.run(&["wait", &app.to_string(), "--for", "idle"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

#[test]
fn wait_exited_app_exits_4() {
    let env = Env::new("ex4");
    env.start();
    let (app, pid) = env.launched("seat-five", "sleep 2");
    fake_session(&env, pid, "busy", None, 2000);

    // The app exits on its own after 2s; wait keeps polling and must report
    // exit 4 (idle was asked for, not exited).
    let status = env.wait_bounded(&["wait", &app.to_string(), "--for", "idle"]);
    assert_eq!(status.code(), Some(4), "expected exit 4, got {status:?}");
}

#[test]
fn wait_exited_when_asked_exits_0() {
    let env = Env::new("ex0");
    env.start();
    let (app, pid) = env.launched("seat-six", "sleep 2");
    fake_session(&env, pid, "idle", None, 3000);

    // The app exits on its own; `exited` was asked for.
    let status = env.wait_bounded(&["wait", &app.to_string(), "--for", "exited"]);
    assert_eq!(status.code(), Some(0), "expected exit 0, got {status:?}");
}

#[test]
fn wait_nosuch_exits_1() {
    let env = Env::new("nos");
    env.start();
    let out = env.run(&["wait", "nosuch", "--for", "idle"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("no app named nosuch"), "{}", stderr(&out));
}

#[test]
fn wait_no_apphost_exits_1() {
    let env = Env::new("nah");
    // No daemon/apphost started.
    let out = env.run(&["wait", "1", "--for", "idle"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

#[test]
fn ps_json_has_state_fields() {
    let env = Env::new("ps");
    env.start();
    let (app, pid) = env.launched("seat-seven", "sleep 30");
    fake_session(&env, pid, "waiting", Some("input needed"), 9000);

    let out = env.run(&["ps", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let doc: Value = serde_json::from_str(&stdout(&out)).expect("ps json");
    let row = doc["apps"].as_array().unwrap().iter().find(|a| a["id"] == app).expect("row");
    assert_eq!(row["state"], "blocked");
    assert_eq!(row["state_since"], 9000);
    assert_eq!(row["waiting_for"], "input needed");
}

#[test]
fn wait_bad_state_exits_2() {
    let env = Env::new("bad");
    env.start();
    let out = env.run(&["wait", "1", "--for", "bogus"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

#[test]
fn wait_for_change_reports_the_next_state() {
    let env = Env::new("chg");
    env.start();
    let (app, pid) = env.launched("seat-chg", "sleep 30");
    fake_session(&env, pid, "idle", None, 1000);

    // Flip the session to busy while `wait --for change` is polling.
    let root = env.root.clone();
    let flip = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        let d = root.join("home").join(".claude/sessions");
        let s = format!("{{\"pid\":{pid},\"sessionId\":\"s-{pid}\",\"status\":\"busy\",\"statusUpdatedAt\":2000}}");
        std::fs::write(d.join(format!("{pid}.json")), s).unwrap();
    });
    let out = env
        .cmd(&["wait", &app.to_string(), "--for", "change", "--timeout", "15"])
        .output()
        .expect("run wait");
    flip.join().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "working");
}
