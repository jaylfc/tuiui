//! An app that stops reading its input must only stall itself (tsk-2dobhp).
//! Runs the real binary against a private instance.

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tuiui::apphost::proto::{send, HostReq};

const DEADLINE: Duration = Duration::from_secs(20);

struct Env {
    root: PathBuf,
    user: String,
}

impl Env {
    fn new(tag: &str) -> Env {
        let user = format!("is{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("stall-{user}"));
        let _ = std::fs::remove_dir_all(&root);
        use std::os::unix::fs::PermissionsExt;
        for d in ["home", "tmp", "inst"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
            std::fs::set_permissions(root.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let env = Env { root, user };
        let o = env.run(&["start"]);
        assert!(o.status.success(), "start: {o:?}");
        env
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

    fn connect(&self) -> std::io::Result<UnixStream> {
        UnixStream::connect(self.root.join("inst/apphost.sock"))
    }

    /// Launch `sh -c script` as `name`; returns (id, pid) once it printed `ready`.
    fn launch(&self, name: &str, script: &str) -> (u64, i32) {
        let o = self.run(&["launch", "--name", name, "sh", "-c", script]);
        assert!(o.status.success(), "launch {name}: {o:?}");
        poll(&format!("{name} ready"), || {
            let doc: serde_json::Value = serde_json::from_slice(&self.run(&["ps", "--json"]).stdout).ok()?;
            let row = doc["apps"].as_array()?.iter().find(|a| a["launch_name"] == name)?.clone();
            let id = row["id"].as_u64()?;
            self.text(id).contains("ready").then_some((id, row["pid"].as_i64()? as i32))
        })
    }

    fn text(&self, id: u64) -> String {
        String::from_utf8_lossy(&self.run(&["capture", &id.to_string()]).stdout).to_string()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.run(&["kill"]);
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn poll<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Ends the stuck app by pid if the test fails, so a frozen app server can
/// still be stopped by `Env`'s drop.
struct EndApp(i32);

impl Drop for EndApp {
    fn drop(&mut self) {
        // SAFETY: plain kill(2) on the pid of an app this test launched.
        unsafe { libc::kill(self.0, libc::SIGKILL) };
    }
}

#[test]
fn an_app_that_never_reads_stalls_only_itself() {
    let env = Env::new("one");
    let (stuck, stuck_pid) = env.launch("stuck", "stty raw -echo; echo ready; exec sleep 300");
    let (other, _) = env.launch("other", "echo ready; exec cat");
    let _end = EndApp(stuck_pid);

    let mut c = env.connect().expect("app server socket");
    let paste = vec![b'a'; tuiui::paste::MAX_PASTE_BYTES];
    send(&mut c, &HostReq::Input { app: stuck, bytes: paste }).expect("send the paste");
    // Same connection, so it is applied after the paste.
    send(&mut c, &HostReq::Input { app: other, bytes: b"still-alive\n".to_vec() }).expect("send to the other app");

    poll("the other app to get its input", || env.text(other).contains("still-alive").then_some(()));
    let o = env.run(&["ps"]);
    assert!(o.status.success(), "ps: {o:?}");

    // `kill` must end the app server while the stuck app still does not read.
    let o = env.run(&["kill"]);
    assert!(o.status.success(), "kill: {o:?}");
    poll("the app server to exit", || env.connect().is_err().then_some(()));
}
