//! `tuiui capture`: the last N lines of an app's screen. Runs the real binary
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
        let user = format!("cp{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("capture-{user}"));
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
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = common::stop(&["kill"], |a| self.run(a));
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim_end().to_string()
}

/// Start a daemon, launch a 100-line printer, return its app id once line100
/// shows on its screen.
fn setup(env: &Env) -> String {
    assert!(env.run(&["start"]).status.success());
    let script = "i=1; while [ $i -le 100 ]; do echo line$i; i=$((i+1)); done; sleep 30";
    assert!(env.run(&["launch", "sh", "-c", script]).status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let ps = env.run(&["ps", "--json"]);
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&out(&ps)) {
            if let Some(id) = v["apps"].as_array().and_then(|a| a.first()).map(|a| a["id"].to_string()) {
                if out(&env.run(&["capture", &id])).ends_with("line100") {
                    return id;
                }
            }
        }
        assert!(Instant::now() < deadline, "line100 never appeared");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn capture_lines_json_default_and_errors() {
    let env = Env::new("a");
    let id = setup(&env);

    let o = env.run(&["capture", &id, "--lines", "5"]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(out(&o), "line96\nline97\nline98\nline99\nline100");

    let o = env.run(&["capture", &id, "--lines", "5", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out(&o)).expect("json");
    assert_eq!(v["app"].to_string(), id);
    assert_eq!(v["lines"].as_array().unwrap().len(), 5);

    let rows = {
        let ps = env.run(&["ps", "--json"]);
        let v: serde_json::Value = serde_json::from_str(&out(&ps)).unwrap();
        v["apps"][0]["rows"].as_u64().unwrap() as usize
    };
    let o = env.run(&["capture", &id]);
    let text = out(&o);
    assert!(text.lines().count() <= rows, "{} lines > {rows} rows", text.lines().count());
    assert!(text.ends_with("line100"));

    let o = env.run(&["capture", "99999"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("no app 99999"));

    let o = env.run(&["capture"]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("usage: tuiui capture <app> [--lines N] [--json]"));
}

#[test]
fn capture_without_apphost_exits_1() {
    let env = Env::new("b");
    let o = env.run(&["capture", "1"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("no apphost running"));
}
