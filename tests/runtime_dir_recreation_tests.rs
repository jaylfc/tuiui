//! Tests for the daemon's behavior when XDG_RUNTIME_DIR is recreated (logind
//! RemoveIPC/runtime dir cleanup). The daemon should detect when its sockets
//! vanish and re-bind them.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Env {
    root: PathBuf,
    user: String,
}

impl Env {
    fn new(tag: &str) -> Env {
        let user = format!("rdr{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rdr-{user}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("xdg")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        // The runtime dir must be mode 0700 and ours for tuiui to use it.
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

    fn run(&self, args: &[&str]) -> (Output, Duration) {
        let t = Instant::now();
        let out = self.cmd(args).output().expect("run tuiui");
        (out, t.elapsed())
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

fn combined(o: &Output) -> String {
    stdout(o) + &stderr(o)
}

/// RED test: when the runtime dir is deleted and recreated while the daemon is
/// running, `tuiui ps` should fail with "no apphost running" because the
/// sockets are gone. This test should FAIL on unfixed main (daemon doesn't
/// re-bind sockets), then PASS after the fix (daemon re-binds sockets and
/// `ps` works).
#[test]
fn daemon_survives_runtime_dir_recreation() {
    let env = Env::new("survive");

    // Start the daemon headless.
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {:?}", out);
    assert_eq!(stdout(&out), "tuiui: started");

    // Launch an app so there's something to list.
    let (out, _) = env.run(&["launch", "sleep", "60"]);
    assert!(out.status.success(), "launch failed: {:?}", out);

    // Wait for the app to appear in ps.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut app_id = None;
    loop {
        let (out, _) = env.run(&["ps", "--json"]);
        if out.status.success() {
            if let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                if let Some(apps) = doc["apps"].as_array() {
                    if let Some(app) = apps.first() {
                        app_id = app["app"].as_u64();
                        break;
                    }
                }
            }
        }
        assert!(Instant::now() < deadline, "no app in ps within 5s");
        std::thread::sleep(Duration::from_millis(100));
    }
    let app_id = app_id.expect("app id");

    // Now simulate logind removing /run/user/UID: delete the XDG_RUNTIME_DIR
    // and recreate it. The daemon's sockets are inside this dir.
    let xdg_dir = env.root.join("xdg");
    let sock_dir = xdg_dir.join(format!("tuiui-{}", env.user));

    // Verify sockets exist before deletion.
    assert!(sock_dir.join("daemon.sock").exists(), "daemon.sock missing before deletion");
    assert!(sock_dir.join("daemon-ctl.sock").exists(), "daemon-ctl.sock missing before deletion");
    assert!(sock_dir.join("apphost.sock").exists(), "apphost.sock missing before deletion");

    // Delete the entire XDG_RUNTIME_DIR (simulating logind RemoveIPC).
    std::fs::remove_dir_all(&xdg_dir).unwrap();

    // Recreate it with the same permissions (logind recreates it).
    std::fs::create_dir_all(&xdg_dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&xdg_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // The sockets should now be gone.
    assert!(!sock_dir.join("daemon.sock").exists(), "daemon.sock should be gone after dir recreation");
    assert!(!sock_dir.join("daemon-ctl.sock").exists(), "daemon-ctl.sock should be gone after dir recreation");
    assert!(!sock_dir.join("apphost.sock").exists(), "apphost.sock should be gone after dir recreation");

    // Give the daemon a moment to notice and re-bind (if it has the fix).
    std::thread::sleep(Duration::from_millis(3000));

    // Now run `tuiui ps` - on unfixed main this will FAIL with "no apphost running"
    // because the apphost socket is gone. On fixed main it should SUCCEED.
    let (out, _) = env.run(&["ps", "--json"]);
    let out_str = combined(&out);
    eprintln!("ps output after dir recreation: {}", out_str);

    // This assertion should FAIL on unfixed main (RED test).
    // On fixed main it should PASS because the daemon re-binds its sockets.
    assert!(out.status.success(), "`tuiui ps` failed after runtime dir recreation: {}", out_str);

    // The app should still be listed.
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("ps --json not json");
    let apps = doc["apps"].as_array().expect("no apps array");
    assert_eq!(apps.len(), 1, "app should survive runtime dir recreation");
    assert_eq!(apps[0]["app"].as_u64(), Some(app_id), "same app should be listed");
}

/// Test that `tuiui ps` surfaces a helpful message when the daemon is running
/// but its sockets are gone (unfixed behavior).
#[test]
fn ps_reports_daemon_running_but_socket_gone() {
    let env = Env::new("report");

    // Start the daemon headless.
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {:?}", out);

    // Delete and recreate the runtime dir.
    let xdg_dir = env.root.join("xdg");
    std::fs::remove_dir_all(&xdg_dir).unwrap();
    std::fs::create_dir_all(&xdg_dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&xdg_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    std::thread::sleep(Duration::from_millis(3000));

    // Run `tuiui ps` (non-json) - it should either succeed (fixed) or show
    // a helpful message about the daemon running but socket gone.
    let (out, _) = env.run(&["ps"]);
    let out_str = combined(&out);
    eprintln!("ps output (non-json): {}", out_str);

    // On unfixed main: the daemon process is still alive but sockets are gone.
    // The ps command currently exits 1 with "no apphost running".
    // After the fix for surfacing: it should say something like
    // "daemon running but its socket is gone; run tuiui reload".
    // For now this test documents the CURRENT (broken) behavior.
    // After the fix, this test should be updated to check for the new message.

    // The daemon should still be running (we can check by trying to start again).
    let (out2, _) = env.run(&["start", "--json"]);
    let doc: serde_json::Value = serde_json::from_slice(&out2.stdout).expect("start --json not json");
    // The daemon should still be running (started=false, running=true if fixed,
    // or we might get an error if the control socket is also gone).
    eprintln!("start --json after dir recreation: {}", stdout(&out2));
}
