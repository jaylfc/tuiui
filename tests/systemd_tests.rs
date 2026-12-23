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
const SEATS: &str = "tuiui-seats.service";
const ASKS: &str = "/etc/taos/asks-before-seats";
const ANSWER: &str = "/run/taos/tuiui-seats";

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

    fn unit(&self, name: &str) -> PathBuf {
        self.home.join(".config/systemd/user").join(name)
    }

    fn config(&self) -> PathBuf {
        self.home.join(".config/tuiui/config.toml")
    }

    /// As after a start of the machine: nothing of tuiui runs, taOS has said
    /// `answer`, and systemd starts the unit. Until it is done.
    fn boots(&self, answer: Option<&str>) {
        self.ok(&["kill"]);
        self.until("a confirmed kill", || self.server().is_none());
        match answer {
            Some(seats) => root(&said(seats)),
            None => root(&format!("rm -f {ANSWER}")),
        }
        self.start_unit(&[]);
        let state = self.systemctl(&["show", "-p", "ActiveState,Result", SEATS]);
        assert!(state.contains("ActiveState=active") && state.contains("Result=success"), "{state}\n{}", self.log());
    }

    fn start_unit(&self, how: &[&str]) {
        self.systemctl(&[&["restart"], how, &[SEATS]].concat());
    }

    /// Why the seats are closed, as `ps --json` says it.
    fn closed(&self) -> Option<String> {
        let o = self.tuiui(&["ps", "--json"]);
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("the desktop is up in any case: {o:?}\n{}", self.log()));
        v["seats_closed"].as_str().map(str::to_string)
    }

    fn stays_closed(&self, why: &str) {
        let end = Instant::now() + Duration::from_secs(7);
        while Instant::now() < end {
            assert_eq!(self.live(), Vec::<String>::new(), "{why}\n{}", self.log());
            std::thread::sleep(Duration::from_millis(300));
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

/// What a start program of taOS does. Not for a machine in use.
fn root(script: &str) {
    let o = Command::new("sudo").args(["-n", "sh", "-c", script]).stdin(Stdio::null()).output().unwrap();
    assert!(o.status.success(), "{script}: {o:?}");
}

/// Root's answer for this start.
fn said(seats: &str) -> String {
    let start = tuiui::atstart::this_start().unwrap();
    format!("install -d -m 755 /run/taos && printf 'boot=%s\\nseats=%s\\n' '{start}' '{seats}' > {ANSWER}.new && chmod 644 {ANSWER}.new && mv {ANSWER}.new {ANSWER}")
}

impl Drop for Account {
    fn drop(&mut self) {
        let _ = self.tuiui(&["kill"]);
        let _ = std::fs::remove_file(self.config());
        for unit in [SEATS, UNIT] {
            self.systemctl(&["disable", "--now", unit]);
            let _ = std::fs::remove_file(self.unit(unit));
        }
        self.systemctl(&["daemon-reload"]);
        // Nothing of taOS was there before, see the test.
        root(&format!("rm -f {ASKS} {ANSWER}; rmdir /etc/taos /run/taos 2>/dev/null; true"));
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
    let unit = a.unit(UNIT);
    let in_use = [&unit, &a.unit(SEATS), &a.config(), &PathBuf::from("/etc/taos"), &PathBuf::from("/run/taos")].iter().any(|p| p.exists());
    if a.server().is_some() || in_use {
        // Not `panic!`: that would run `drop`, which ends the tuiui that is there.
        say("this account uses tuiui; the test would end it");
        std::process::exit(1);
    }
    let env = [("HOME", a.home.display().to_string()), ("PATH", std::env::var("PATH").unwrap()), ("USER", std::env::var("USER").unwrap()), ("XDG_RUNTIME_DIR", a.run.display().to_string())];
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
    let env = env.map(|(k, v)| (k.to_string(), v));
    std::fs::write(&unit, tuiui::service::systemd_unit(&a.old, &env)).unwrap();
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

    std::fs::write(a.unit(SEATS), tuiui::service::systemd_seats_unit(env!("CARGO_BIN_EXE_tuiui"), &env)).unwrap();
    a.systemctl(&["daemon-reload"]);
    a.systemctl(&["enable", SEATS]);
    a.ok(&["start"]);
    saved_seats_open_after_a_start_as_taos_says(&a);
}

/// In the same test, for there is only one default instance.
fn saved_seats_open_after_a_start_as_taos_says(a: &Account) {
    let both = ["one", "two"];
    std::fs::create_dir_all(a.config().parent().unwrap()).unwrap();
    std::fs::write(a.config(), "seat_stagger_secs = 0\n").unwrap();
    for name in both {
        a.ok(&["seat", "add", name, "--cwd", "/", "--", "sleep", "300"]);
    }

    say("no taOS");
    a.boots(None);
    assert_eq!((a.live(), a.closed()), (both.map(String::from).to_vec(), None));

    root(&format!("install -d -m 755 /etc/taos && touch {ASKS}"));
    // A seat that crashed just before is due for a restart, which must not open it.
    let pid = |name: &str| -> i64 {
        let v: Value = serde_json::from_slice(&a.tuiui(&["ps", "--json"]).stdout).unwrap();
        v["apps"].as_array().unwrap().iter().find(|r| r["launch_name"] == name && r["alive"] == true).unwrap()["pid"].as_i64().unwrap()
    };
    let one = pid("one");
    // SAFETY: a program that this test has started.
    unsafe { libc::kill(one as i32, libc::SIGKILL) };
    a.until("the desktop has seen the crash", || a.live() == ["two"] && std::fs::read_to_string(a.dir().join("seatwatch.toml")).is_ok_and(|s| s.contains("restart_at")));
    say("a crash");
    a.boots(Some("wait"));
    a.stays_closed("taOS said wait");
    let why = a.closed().expect("`ps` gives no reason");
    assert!(why.contains("`tuiui start`"), "{why}");
    assert!(a.log().contains(&why), "not in the log");
    let journal = a.command("journalctl", &["--user", "-o", "cat", "-n", "50", "-u", SEATS]);
    assert!(String::from_utf8_lossy(&journal.stdout).contains(&why), "{journal:?}");
    a.ok(&["start"]);
    assert_eq!((a.live(), a.closed()), (both.map(String::from).to_vec(), None), "a person's `tuiui start` opens them");

    say("a planned restart, and a seat that is open already");
    a.boots(Some("wait"));
    a.ok(&["seat", "start", "one"]);
    assert_eq!(a.live(), ["one"]);
    assert_eq!(a.closed(), Some(why), "the other one is still closed");
    root(&said("open"));
    a.start_unit(&[]);
    assert_eq!((a.live(), a.closed()), (both.map(String::from).to_vec(), None), "each one once");

    say("a person starts them while the unit waits");
    a.ok(&["kill"]);
    root(&format!("rm {ANSWER}"));
    a.start_unit(&["--no-block"]);
    a.until("the desktop is up while the unit waits", || a.tuiui(&["ps"]).status.success());
    a.stays_closed("there is no answer yet");
    a.ok(&["start"]);
    assert_eq!(a.live(), both);
    root(&said("wait"));
    a.until("the unit is done", || a.systemctl(&["is-active", SEATS]) == "active");
    assert_eq!((a.live(), a.closed()), (both.map(String::from).to_vec(), None), "nothing is closed, so there is no reason");

    say("an answer that this account wrote");
    a.ok(&["kill"]);
    root(&format!("{} && chown $SUDO_UID {ANSWER}", said("open")));
    let began = Instant::now();
    a.start_unit(&[]);
    assert!(began.elapsed() >= tuiui::atstart::LIMIT);
    a.stays_closed("only root's answer counts");
    assert!(a.closed().is_some_and(|why| why.contains("no answer")));

    // Without the other unit the desktop starts the app server itself, so that
    // its apps belong to the seats unit too.
    say("`tuiui start` in an app of that unit");
    a.ok(&["kill"]);
    a.systemctl(&["disable", "--now", UNIT]);
    std::fs::remove_file(a.unit(UNIT)).unwrap();
    a.systemctl(&["daemon-reload"]);
    root(&said("wait"));
    a.start_unit(&[]);
    a.stays_closed("taOS said wait");
    let group = std::fs::read_to_string(format!("/proc/{}/cgroup", a.pid().unwrap())).unwrap();
    assert!(group.contains(SEATS), "this case needs the app server in the unit: {group}");
    a.ok(&["launch", "--name", "shell", "sh", "-c", concat!("'", env!("CARGO_BIN_EXE_tuiui"), "' start; sleep 300")]);
    a.until("it did not open them", || a.live() == ["one", "shell", "two"]);
}
