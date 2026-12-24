//! The desktop beside an app server that a real systemd runs, one from before
//! stops needed a confirmed note. It uses the DEFAULT instance and the units of
//! this account, so it runs only where nobody works: with `TUIUI_TEST_SYSTEMD`
//! set to a tuiui 0.4.1, on a machine whose account has a systemd and no tuiui.
#![cfg(target_os = "linux")]

mod common;

use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const UNIT: &str = "tuiui-apphost.service";

/// Seen also when the test passes, or ends the process.
fn say(text: &str) {
    let _ = writeln!(std::io::stderr(), "systemd test: {text}");
}

struct Account {
    old: String,
    home: PathBuf,
    run: PathBuf,
}

impl Account {
    fn command(&self, program: &str, args: &[&str]) -> Output {
        let mut c = Command::new(program);
        c.args(args).env("XDG_RUNTIME_DIR", &self.run).env_remove("TMPDIR").env_remove("XDG_CONFIG_HOME").env_remove("XDG_DATA_HOME");
        c.stdin(Stdio::null()).output().unwrap()
    }

    fn tuiui(&self, args: &[&str]) -> Output {
        // Named, though it is the default one, which only the service serves.
        let dir = self.dir().display().to_string();
        common::stop(args, |a| self.command(env!("CARGO_BIN_EXE_tuiui"), &[&["--instance", &dir], a].concat()))
    }

    fn dir(&self) -> PathBuf {
        tuiui::protocol::socket_dir_of(Some(self.run.clone()), &std::env::temp_dir(), std::env::var("USER").ok())
    }

    fn ok(&self, args: &[&str]) {
        let o = self.tuiui(args);
        assert!(o.status.success(), "{args:?}: {o:?}\n{}", self.log());
    }

    fn systemctl(&self, args: &[&str]) -> String {
        let o = self.command("systemctl", &[&["--user"], args].concat());
        String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).trim().to_string()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.home.join("tuiui-debug.log")).unwrap_or_default()
    }

    fn server(&self) -> Option<UnixStream> {
        UnixStream::connect(self.dir().join("apphost.sock")).ok()
    }

    /// The process of the app server.
    fn pid(&self) -> Option<i32> {
        tuiui::peercred::peer_pid(&self.server()?)
    }

    /// Names of the running apps.
    fn live(&self) -> Vec<String> {
        let v: Value = serde_json::from_slice(&self.tuiui(&["ps", "--json"]).stdout).unwrap_or_default();
        let rows = v["apps"].as_array().cloned().unwrap_or_default();
        let mut all: Vec<_> = rows.iter().filter(|a| a["alive"] == true).map(|a| a["launch_name"].as_str().unwrap().to_string()).collect();
        all.sort();
        all
    }

    fn until(&self, what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(40);
        while !done() {
            assert!(Instant::now() < end, "{what}\n{}\n{}", self.systemctl(&["status", UNIT]), self.log());
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// How often the desktop found the next app server. One that ends before that
    /// is not missed by it.
    fn found(&self) -> usize {
        self.log().matches("daemon: connected to the next app server").count()
    }

    /// Stop it unasked. Until the desktop has found the next one.
    fn comes_back(&self, what: &str) {
        let before = self.found();
        self.stop_unasked();
        self.until(what, || self.found() > before);
    }

    /// A stop as an old copy sends it, to the app server alone. Until it is gone.
    fn stop_unasked(&self) {
        let before = self.pid().expect("no app server");
        let mut s = self.server().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        s.write_all(b"\"Shutdown\"\n").unwrap();
        let _ = s.shutdown(std::net::Shutdown::Write);
        let _ = s.read_to_end(&mut Vec::new());
        self.until("an app server of 0.4.1 ends on any stop", || self.pid() != Some(before));
    }

    fn stays_off(&self, why: &str) {
        let end = Instant::now() + Duration::from_secs(12);
        while Instant::now() < end {
            assert!(self.server().is_none(), "{why}\n{}", self.log());
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Account {
    fn drop(&mut self) {
        let _ = self.tuiui(&["kill"]);
        self.systemctl(&["disable", "--now", UNIT]);
        let _ = std::fs::remove_file(self.home.join(".config/systemd/user").join(UNIT));
        self.systemctl(&["daemon-reload"]);
    }
}

#[test]
fn an_app_server_of_0_4_1_comes_back_after_a_stop_nobody_confirmed() {
    let Some(old) = std::env::var("TUIUI_TEST_SYSTEMD").ok() else {
        say("SKIPPED: TUIUI_TEST_SYSTEMD is not set");
        return;
    };
    let uid = std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m)).unwrap();
    let a = Account { old, home: std::env::var("HOME").unwrap().into(), run: format!("/run/user/{uid}").into() };
    let unit = a.home.join(".config/systemd/user").join(UNIT);
    if a.server().is_some() || unit.exists() {
        // Not `panic!`: that would run `drop`, which ends the tuiui that is there.
        say("this account uses tuiui; the test would end it");
        std::process::exit(1);
    }
    let env = [("HOME", a.home.display().to_string()), ("PATH", std::env::var("PATH").unwrap()), ("USER", std::env::var("USER").unwrap()), ("XDG_RUNTIME_DIR", a.run.display().to_string())];
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    std::fs::write(&unit, tuiui::service::systemd_unit(&a.old, &env.map(|(k, v)| (k.to_string(), v)))).unwrap();
    a.systemctl(&["daemon-reload"]);
    // Enabled, as `service install` does it: systemd forgets at once how a unit
    // ended that nothing refers to.
    let started = a.systemctl(&["enable", "--now", UNIT]);
    a.until(&format!("the service did not start: {started}"), || a.server().is_some());

    a.ok(&["seat", "add", "one", "--cwd", "/", "--", "sleep", "300"]);
    a.ok(&["start"]);
    a.ok(&["launch", "--name", "plain", "sleep", "300"]);
    assert_eq!(a.live(), ["one", "plain"]);
    let runs = std::fs::read_link(format!("/proc/{}/exe", a.pid().unwrap())).unwrap();
    assert_eq!(runs, std::fs::canonicalize(&a.old).unwrap(), "the service runs the old program");

    a.stop_unasked();
    a.until("it did not come back with the seat that ran", || a.live() == ["one"]);

    a.systemctl(&["stop", UNIT]);
    a.stays_off("it was stopped through systemd");
    a.ok(&["start"]);
    a.until("a start by hand opens the seat", || a.live() == ["one"]);

    // Without a seat, so that only the app server counts. The start has set the
    // count back.
    a.ok(&["seat", "remove", "one"]);
    for time in 1..=3 {
        a.comes_back(&format!("it did not come back, time {time}"));
    }
    a.stop_unasked();
    a.stays_off("the fourth time in ten minutes");
    let o = a.tuiui(&["ps"]);
    let said = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(o.status.code() == Some(1) && said.contains(tuiui::comeback::STAYS_OFF), "{o:?}");
    a.ok(&["start"]);
    assert!(a.server().is_some(), "`tuiui start` without a saved seat");
    // Opened by the desktop, so it has found this app server.
    a.ok(&["launch", "--name", "seen", "sleep", "300"]);
    a.comes_back("the count did not start over");

    a.ok(&["kill"]);
    a.stays_off("a confirmed kill");
}
