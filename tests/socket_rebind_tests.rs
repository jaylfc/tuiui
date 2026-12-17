//! `tuiui` daemon and apphost re-bind their sockets when the socket path
//! disappears (e.g. systemd removed /run/user/<uid> on PAM session close), so
//! running apps stay reachable. No client attach is needed; `tuiui ps` and
//! `tuiui kill` drive everything over the sockets.

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Env {
    root: PathBuf,
    user: String,
}

impl Env {
    fn new(tag: &str) -> Env {
        let user = format!("cp{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("socket-rebind-{user}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("xdg")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join("xdg"), std::fs::Permissions::from_mode(0o700)).unwrap();
        Env { root, user }
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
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

fn out(o: &std::process::Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim_end().to_string()
}

/// The socket directory mirrors `socket_dir()`: `$XDG_RUNTIME_DIR/tuiui-<user>`
/// ($USER is set in this env and no legacy `tuiui-user` dir exists).
fn socket_dir(env: &Env) -> PathBuf {
    env.root.join("xdg").join(format!("tuiui-{}", env.user))
}

/// The id and pid of the first app listed by `tuiui ps --json`, or None while
/// the apphost socket is unreachable.
fn first_app(env: &Env) -> Option<(String, u64)> {
    let o = env.run(&["ps", "--json"]);
    if !o.status.success() {
        return None;
    }
    let v: Value = serde_json::from_str(&out(&o)).ok()?;
    let app = v["apps"].as_array()?.first()?;
    let id = app["id"].as_str()?.to_string();
    let pid = app["pid"].as_u64()?;
    Some((id, pid))
}

#[test]
fn socket_rebind_survives_socket_dir_removal() {
    let env = Env::new("rebind");
    let start = env.run(&["start"]);
    assert!(start.status.success(), "daemon start: {:?}", start);
    assert!(
        env.run(&["launch", "sh", "-c", "sleep 30"]).status.success(),
        "launch app"
    );

    let (id, pid) = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some((id, pid)) = first_app(&env) {
                break (id, pid);
            }
            assert!(Instant::now() < deadline, "app never appeared in `tuiui ps`");
            std::thread::sleep(Duration::from_millis(200));
        }
    };

    let dir = socket_dir(&env);
    assert!(dir.is_dir(), "socket directory {dir:?} exists before removal");
    std::fs::remove_dir_all(&dir).expect("remove socket directory");
    assert!(!dir.exists(), "socket directory {dir:?} removed");

    // The daemon and apphost re-bind within ~5 s. Poll `tuiui ps` until the
    // same app is reachable again with the same id and pid.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some((got_id, got_pid)) = first_app(&env) {
            assert_eq!(got_id, id, "app id changed after socket re-bind");
            assert_eq!(got_pid, pid, "app pid changed after socket re-bind");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "socket path was not re-bound; app became unreachable"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    // `tuiui kill` still works after the re-bind.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "`tuiui kill` did not work after socket re-bind"
        );
        if env.run(&["kill"]).status.success() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}
