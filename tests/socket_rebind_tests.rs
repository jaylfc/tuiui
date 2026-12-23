//! The daemon and the apphost bind their sockets again when the socket path
//! disappears (systemd removes /run/user/<uid> at the last logout), so running
//! apps stay reachable. Runs the real binary against a private HOME /
//! XDG_RUNTIME_DIR / USER.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Env {
    root: PathBuf,
    user: String,
}

impl Env {
    /// The root sits directly in the temp dir, not in CARGO_TARGET_TMPDIR: a
    /// socket path over 104 bytes (macOS; 108 on Linux) cannot be bound. The
    /// root is this test's own scratch dir (unique name, removed on Drop); the
    /// daemon only ever reaches it through the explicit --instance tag, never
    /// by looking in a shared directory.
    fn new(tag: &str) -> Env {
        let user = format!("r{}{tag}", std::process::id());
        let root = std::env::temp_dir().join(format!("trb-{user}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        std::fs::create_dir_all(root.join("inst")).unwrap();
        chmod(&root.join("inst"), 0o700);
        Env { root, user }
    }

    fn socket_dir(&self) -> PathBuf {
        self.root.join("inst")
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

    /// Start a daemon with one app; returns the app's id and pid.
    fn start_with_app(&self) -> (u64, u64) {
        let o = self.run(&["start"]);
        assert!(o.status.success(), "start: {o:?}");
        let o = self.run(&["launch", "sh", "-c", "sleep 60"]);
        assert!(o.status.success(), "launch: {o:?}");
        self.wait_for_app(Duration::from_secs(5)).expect("the app never appeared in `tuiui ps`")
    }

    /// Id and pid of the only app, or None while the apphost is unreachable.
    fn app(&self) -> Option<(u64, u64)> {
        let o = self.run(&["ps", "--json"]);
        let doc: serde_json::Value = serde_json::from_slice(&o.stdout).ok()?;
        let app = doc["apps"].as_array()?.first()?;
        Some((app["id"].as_u64()?, app["pid"].as_u64()?))
    }

    fn wait_for_app(&self, max: Duration) -> Option<(u64, u64)> {
        let deadline = Instant::now() + max;
        loop {
            let app = self.app();
            if app.is_some() || Instant::now() >= deadline {
                return app;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// `tuiui kill` reaches the daemon and takes the app with it.
    fn assert_kill_works(&self, pid: u64) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.socket_dir().join("daemon-ctl.sock").exists() || !self.socket_dir().join("daemon.sock").exists() {
            assert!(Instant::now() < deadline, "the daemon sockets were not re-bound");
            std::thread::sleep(Duration::from_millis(100));
        }
        let o = common::stop(&["kill"], |a| self.run(a));
        assert!(o.status.success(), "kill: {o:?}");
        while alive(pid) {
            assert!(Instant::now() < deadline, "app {pid} survived `tuiui kill`");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // A failed rebind test may have left the root read-only; make it
        // removable before `kill` and the cleanup.
        chmod(&self.root, 0o700);
        let _ = common::stop(&["kill"], |a| self.run(a));
        std::thread::sleep(Duration::from_millis(300));
        // If a test failed because the sockets are gone, `kill` reached nobody.
        // Match the whole command line with this test's own instance dir.
        let servers = format!(".*/tuiui --(daemon|apphost) --instance {}", self.socket_dir().display());
        let _ = Command::new("pkill").args(["-x", "-f", "--", &servers]).status();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn chmod(path: &Path, mode: u32) {
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

fn alive(pid: u64) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[test]
fn apps_stay_reachable_after_the_socket_dir_is_removed() {
    let env = Env::new("a");
    let before = env.start_with_app();
    std::fs::remove_dir_all(env.socket_dir()).expect("remove the socket dir");
    let after = env.wait_for_app(Duration::from_secs(10));
    assert_eq!(after, Some(before), "socket not re-bound: the app must come back with the same id and pid");
    env.assert_kill_works(before.1);
}

/// The instance dir goes and its parent turns read-only (the shape of a
/// logout removing the runtime dir), so the first re-bind attempts fail. The
/// app must survive until the parent is usable again.
#[test]
fn rebind_is_retried_until_the_runtime_dir_is_usable() {
    let env = Env::new("b");
    let before = env.start_with_app();
    std::fs::remove_dir_all(env.socket_dir()).expect("remove the socket dir");
    chmod(&env.root, 0o500);
    // Longer than the 5 s check interval, so at least one attempt fails.
    std::thread::sleep(Duration::from_millis(6500));
    assert!(alive(before.1), "a failed re-bind must not end the app");
    assert!(!env.socket_dir().exists());
    chmod(&env.root, 0o700);
    let after = env.wait_for_app(Duration::from_secs(10));
    assert_eq!(after, Some(before), "socket not re-bound after the runtime dir came back");
    env.assert_kill_works(before.1);
}
