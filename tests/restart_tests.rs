//! `tuiui restart`: the real binary against a private HOME / XDG_RUNTIME_DIR /
//! USER, so it never touches a real session.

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
        let user = format!("rs{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("restart-{user}"));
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

    fn ps(&self) -> serde_json::Value {
        let out = self.run(&["ps", "--json"]);
        serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap_or(serde_json::Value::Null)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = common::stop(&["kill"], |a| self.run(a));
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().to_string()
}

/// Poll `capture` until the screen contains `want`.
fn wait_capture(env: &Env, id: &str, want: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let out = env.run(&["capture", id]);
        let t = text(&out.stdout);
        if t.lines().any(|l| l.trim() == want) {
            return t;
        }
        assert!(Instant::now() < deadline, "capture never showed {want:?}; last: {t:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn restart_replaces_the_program_keeping_the_app_id() {
    let env = Env::new("a");
    assert!(env.run(&["start"]).status.success());
    let out = env.run(&["launch", "--json", "sh", "-c", "echo one; sleep 30"]);
    assert!(out.status.success(), "launch: {out:?}");
    let launched: serde_json::Value = serde_json::from_str(&text(&out.stdout)).unwrap();
    let id = launched["app"].as_u64().unwrap();
    let id_s = id.to_string();
    let old_pid = launched["pid"].as_u64();
    wait_capture(&env, &id_s, "one");

    let out = common::stop(&["restart", "--json", &id_s, "--", "sh", "-c", "echo two; sleep 30", "--json"], |a| env.run(a));
    assert!(out.status.success(), "restart: {out:?}");
    let v: serde_json::Value = serde_json::from_str(&text(&out.stdout)).expect("json on stdout");
    assert_eq!(v["app"], id);
    let new_pid = v["pid"].as_u64().expect("pid");
    if let Some(old) = old_pid {
        assert_ne!(old, new_pid, "restart must start a new child");
    }

    let screen = wait_capture(&env, &id_s, "two");
    assert!(!screen.lines().any(|l| l.trim() == "one"), "old output survived: {screen}");

    // Look the app up by id rather than counting apps: `tuiui launch` can
    // (rarely, under load) spawn a duplicate, which is not this test's concern.
    let ps = env.ps();
    let mine: Vec<&serde_json::Value> =
        ps["apps"].as_array().unwrap().iter().filter(|a| a["id"] == id).collect();
    assert_eq!(mine.len(), 1, "app id unchanged and unique: {ps}");
    assert_eq!(mine[0]["pid"].as_u64(), Some(new_pid));
    assert_eq!(mine[0]["alive"], true);
    assert!(mine[0]["args"].to_string().contains("echo two"), "ps shows the new command: {ps}");

    // Plain output, and a bare `--` relaunches the stored command.
    let out = common::stop(&["restart", &id_s, "--"], |a| env.run(a));
    assert!(out.status.success(), "{out:?}");
    assert!(text(&out.stdout).starts_with(&format!("restarted app {id} (pid ")), "{}", text(&out.stdout));
    wait_capture(&env, &id_s, "two");
}

#[test]
fn restart_unknown_app_exits_1() {
    let env = Env::new("b");
    assert!(env.run(&["start"]).status.success());
    let out = env.run(&["restart", "99999"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = text(&out.stderr);
    assert!(err.contains("no app 99999"), "{err}");
}

#[test]
fn restart_with_no_apphost_exits_1() {
    let env = Env::new("c");
    let out = env.run(&["restart", "1"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(text(&out.stderr).contains("no apphost running"), "{}", text(&out.stderr));
}

#[test]
fn restart_usage_error_exits_2() {
    let env = Env::new("d");
    let out = env.run(&["restart"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(text(&out.stderr).contains("usage: tuiui restart"), "{}", text(&out.stderr));
}

/// A fake apphost: accepts one connection, writes `first` (if any), then
/// holds the connection open for `hold`.
fn fake_apphost(env: &Env, first: Option<&'static str>, hold: Duration) -> std::thread::JoinHandle<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let dir = env.root.join("inst");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(dir.join("apphost.sock")).unwrap();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            if let Some(line) = first {
                let _ = s.write_all(line.as_bytes());
                let _ = s.flush();
            }
            std::thread::sleep(hold);
        }
    })
}

#[test]
fn restart_does_not_hang_on_a_peer_that_never_sends_a_roster() {
    let env = Env::new("e");
    let peer = fake_apphost(&env, None, Duration::from_secs(12));
    let t = Instant::now();
    let out = env.run(&["restart", "1"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(t.elapsed() < Duration::from_secs(8), "took {:?}", t.elapsed());
    drop(peer);
}

#[test]
fn restart_non_roster_first_event_is_a_connection_error_not_too_old() {
    let env = Env::new("f");
    let _peer = fake_apphost(&env, Some("{\"Gone\":{\"app\":1}}\n"), Duration::from_secs(1));
    let out = env.run(&["restart", "1"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = text(&out.stderr);
    assert!(err.contains("roster"), "{err}");
    assert!(!err.contains("too old"), "{err}");
}

#[test]
fn restart_refuses_an_old_apphost_with_the_exact_message() {
    let env = Env::new("g");
    let _peer = fake_apphost(&env, Some("{\"Roster\":{\"apps\":[],\"proto\":6}}\n"), Duration::from_secs(1));
    let out = env.run(&["restart", "1", "--", "true"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(
        text(&out.stderr),
        "tuiui: the running app server is too old for restart (proto 6, needs 7). It updates the next time the app server starts, for example after `tuiui kill`, which closes ALL apps and asks first."
    );
}
