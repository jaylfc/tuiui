//! The app server ends without the daemon asking for it (killed, crashed, out
//! of memory). The daemon connects to the next one, opens the saved seats that
//! ran and takes launches again, without being restarted. Runs the real binary
//! in a private instance; the only processes signalled are that instance's own.

mod common;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Root {
    dir: PathBuf,
}

impl Root {
    fn new(tag: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{tag}{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["home", "tmp", "xdg", "config/tuiui", "w"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        for d in ["home", "tmp", "xdg"] {
            std::fs::set_permissions(dir.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(dir.join("config/tuiui/config.toml"), "seat_stagger_secs = 0\n").unwrap();
        Root { dir }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tuiui"))
            .arg("--instance")
            .arg(self.dir.join("a"))
            .args(args)
            .env("HOME", self.dir.join("home"))
            .env("TMPDIR", self.dir.join("tmp"))
            .env("XDG_RUNTIME_DIR", self.dir.join("xdg"))
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("USER", "it")
            .stdin(Stdio::null())
            .output()
            .expect("run tuiui")
    }

    fn ok(&self, args: &[&str]) {
        let o = common::stop(args, |a| self.run(a));
        assert!(o.status.success(), "{args:?} failed: {o:?}\n{}", self.log());
    }

    /// Save a seat that notes each run in `<root>/w/<name>`, then sleeps.
    fn seat(&self, name: &str) {
        let cwd = self.dir.join("w");
        let script = format!("echo run >> {name}; exec sleep 300");
        self.ok(&["seat", "add", name, "--cwd", cwd.to_str().unwrap(), "--", "sh", "-c", &script]);
    }

    fn runs(&self, name: &str) -> usize {
        std::fs::read_to_string(self.dir.join("w").join(name)).map_or(0, |t| t.lines().count())
    }

    /// The live apps as (launch name, pid); empty when no app server answers.
    fn live(&self) -> Vec<(String, u64)> {
        let o = self.run(&["ps", "--json"]);
        let Ok(v) = serde_json::from_slice::<Value>(&o.stdout) else { return Vec::new() };
        let mut all: Vec<(String, u64)> = v["apps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| a["alive"] == true)
            .map(|a| (a["launch_name"].as_str().unwrap_or("?").to_string(), a["pid"].as_u64().unwrap()))
            .collect();
        all.sort();
        all
    }

    fn names(&self) -> Vec<String> {
        self.live().into_iter().map(|(n, _)| n).collect()
    }

    /// Kill the app server, the parent of every app, the way the kernel does
    /// when memory runs out.
    fn kill_app_server(&self) {
        let app = self.live().first().expect("an app runs").1;
        let o = Command::new("ps").args(["-o", "ppid=", "-p", &app.to_string()]).output().unwrap();
        let server = String::from_utf8_lossy(&o.stdout).trim().to_string();
        assert!(server.parse::<u32>().is_ok_and(|p| p > 1), "the app server's pid: {server:?}");
        assert!(Command::new("kill").args(["-9", &server]).status().unwrap().success());
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("home/tuiui-debug.log")).unwrap_or_default()
    }

    fn wait(&self, what: &str, limit: u64, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(limit);
        while !done() {
            assert!(Instant::now() < end, "{what}; live: {:?}\n{}", self.live(), self.log());
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = common::stop(&["kill"], |a| self.run(a));
    }
}

/// Seats that ran come back once. One that was stopped, and an app nobody
/// saved, do not.
#[test]
fn seats_that_ran_come_back_once_after_the_app_server_died() {
    let r = Root::new("lost1");
    r.seat("one");
    r.seat("two");
    r.seat("off");
    r.ok(&["start"]);
    r.ok(&["seat", "stop", "off"]);
    r.ok(&["launch", "--name", "plain", "sleep", "300"]);
    assert_eq!(r.names(), ["one", "plain", "two"]);

    r.kill_app_server();
    r.wait("the seats did not come back", 40, || r.names() == ["one", "two"]);
    // In the order they were saved in.
    let log = r.log();
    let back = |name: &str| log.rfind(&format!("seat {name} ended with the app server")).unwrap();
    assert!(back("one") < back("two"), "{log}");
    // Longer than the first restart delay: nothing is opened a second time.
    std::thread::sleep(Duration::from_secs(7));
    assert_eq!(r.names(), ["one", "two"], "{}", r.log());
    assert_eq!((r.runs("one"), r.runs("two"), r.runs("off")), (2, 2, 1), "{}", r.log());
}

/// The daemon that lost its app server takes a launch, and `tuiui start` finds
/// the seats running or opens them, but never twice.
#[test]
fn a_launch_and_a_start_work_right_after_the_app_server_died() {
    let r = Root::new("lost2");
    r.seat("one");
    r.ok(&["start"]);
    r.kill_app_server();
    let o = r.run(&["launch", "--json", "--name", "after", "sleep", "300"]);
    assert!(o.status.success(), "{o:?}\n{}", r.log());
    // The seat comes back at the same time: the answer names the right app.
    let told: Value = serde_json::from_slice(&o.stdout).unwrap();
    let live = r.live();
    assert!(live.contains(&("after".to_string(), told["pid"].as_u64().unwrap())), "{told} {live:?}");
    r.ok(&["start"]);
    std::thread::sleep(Duration::from_secs(7));
    assert_eq!(r.names(), ["after", "one"], "{}", r.log());
    assert_eq!(r.runs("one"), 2, "{}", r.log());
}

/// `tuiui kill` right after the loss: nothing comes back.
#[test]
fn nothing_comes_back_after_a_kill() {
    let r = Root::new("lost3");
    r.seat("one");
    r.ok(&["start"]);
    r.kill_app_server();
    let _ = common::stop(&["kill"], |a| r.run(a));
    std::thread::sleep(Duration::from_secs(9));
    assert_eq!(r.runs("one"), 1, "{}", r.log());
    for sock in ["daemon.sock", "apphost.sock"] {
        let answers = std::os::unix::net::UnixStream::connect(r.dir.join("a").join(sock)).is_ok();
        assert!(!answers, "{sock} still answers\n{}", r.log());
    }
}
