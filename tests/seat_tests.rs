//! Saved seats: `tuiui seat add|list|remove|start|stop`, started by
//! `tuiui start`. Runs the real binary; every command names its own instance
//! directory and every shared location points inside one private root.

use serde_json::{json, Value};
use std::collections::BTreeMap;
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
        for d in ["home", "tmp", "xdg", "config/tuiui", "w1", "w2"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        for d in ["home", "tmp", "xdg"] {
            std::fs::set_permissions(dir.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        // No pause between seats, or every test would wait for it.
        std::fs::write(dir.join("config/tuiui/config.toml"), "seat_stagger_secs = 0\n").unwrap();
        Root { dir }
    }

    /// `tuiui --instance <root>/<inst> <args>`.
    fn command(&self, inst: &str, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        c.arg("--instance")
            .arg(self.dir.join(inst))
            .args(args)
            .env("HOME", self.dir.join("home"))
            .env("TMPDIR", self.dir.join("tmp"))
            .env("XDG_RUNTIME_DIR", self.dir.join("xdg"))
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("USER", "it")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, inst: &str, args: &[&str]) -> Output {
        self.command(inst, args).output().expect("run tuiui")
    }

    /// Run a command that has to succeed; returns its trimmed stdout.
    fn ok(&self, inst: &str, args: &[&str]) -> String {
        let o = self.run(inst, args);
        assert!(o.status.success(), "{args:?} failed: {}", show(&o));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn path(&self, name: &str) -> String {
        self.dir.join(name).to_string_lossy().into_owned()
    }

    fn file(&self) -> PathBuf {
        self.dir.join("config/tuiui/seats.toml")
    }

    /// Save a seat that just sleeps in `<root>/<cwd>`.
    fn add(&self, inst: &str, name: &str, cwd: &str) {
        self.ok(inst, &["seat", "add", name, "--cwd", &self.path(cwd), "--", "sleep", "300"]);
    }

    /// The live apps as `ps --json` rows, or `None` when no host answers.
    fn live(&self, inst: &str) -> Option<Vec<Value>> {
        let o = self.run(inst, &["ps", "--json"]);
        if !o.status.success() {
            return None;
        }
        let v: Value = serde_json::from_slice(&o.stdout).ok()?;
        Some(v["apps"].as_array()?.iter().filter(|a| a["alive"] == true).cloned().collect())
    }

    /// Live apps by launch name. Fails if two share one.
    fn seats(&self, inst: &str) -> BTreeMap<String, Value> {
        let rows = self.live(inst).expect("a host answers");
        let n = rows.len();
        let by: BTreeMap<String, Value> =
            rows.into_iter().map(|a| (a["launch_name"].as_str().unwrap().to_string(), a)).collect();
        assert_eq!(by.len(), n, "two live apps share a launch name: {by:?}");
        by
    }

    fn names(&self, inst: &str) -> Vec<String> {
        self.seats(inst).into_keys().collect()
    }

    /// Stop the host of `inst` and wait until it is gone.
    fn kill(&self, inst: &str) {
        self.ok(inst, &["kill"]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.live(inst).is_some() {
            assert!(Instant::now() < deadline, "the host outlived `kill`");
            std::thread::sleep(Duration::from_millis(50));
        }
        // The daemon goes after the app server; `start` must not find it.
        std::thread::sleep(Duration::from_millis(500));
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        for inst in ["a", "b"] {
            let _ = self.run(inst, &["kill"]);
        }
    }
}

fn show(o: &Output) -> String {
    format!("{} stdout={:?} stderr={:?}", o.status, text(&o.stdout), text(&o.stderr))
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// The point of it all: after the host is gone, `start` brings back each seat
/// once, with its name, directory and arguments, and doing it again adds none.
#[test]
fn start_brings_every_seat_back_exactly_once() {
    let r = Root::new("sa");
    let script = "sleep 300 # two  words";
    r.ok("a", &["seat", "add", "one", "--cwd", &r.path("w1"), "--", "sh", "-c", script, "--json"]);
    r.ok("a", &["seat", "add", "two", "--cwd", &r.path("w2"), "--max", "--", "sleep", "300"]);
    r.ok("a", &["start"]);
    let first = r.seats("a");
    assert_eq!(first.keys().collect::<Vec<_>>(), ["one", "two"]);

    r.kill("a");
    r.ok("a", &["start"]);
    let back = r.seats("a");
    assert_eq!(back.keys().collect::<Vec<_>>(), ["one", "two"]);
    assert_ne!(back["one"]["pid"], first["one"]["pid"]);
    let dir = |n: &str| r.dir.join(n).canonicalize().unwrap();
    let cwd = |n: &str| Path::new(back[n]["cwd"].as_str().unwrap()).canonicalize().unwrap();
    assert_eq!((cwd("one"), cwd("two")), (dir("w1"), dir("w2")));
    assert_eq!(back["one"]["args"], json!(["-c", script, "--json"]));
    assert_eq!(back["two"]["args"], json!(["300"]));

    // Both commands again: the same processes, nothing new.
    r.ok("a", &["seat", "start", "--all"]);
    r.ok("a", &["start"]);
    let again = r.seats("a");
    for n in ["one", "two"] {
        assert_eq!(again[n]["pid"], back[n]["pid"], "{n} was started a second time");
    }
}

/// Seats start `seat_stagger_secs` apart, and only real launches cost a pause.
#[test]
fn seats_start_a_pause_apart() {
    let r = Root::new("sj");
    std::fs::write(r.dir.join("config/tuiui/config.toml"), "seat_stagger_secs = 4\n").unwrap();
    r.add("a", "one", "w1");
    r.add("a", "two", "w2");
    r.ok("a", &["start"]);
    let timed = || {
        let t = Instant::now();
        r.ok("a", &["seat", "start", "--all"]);
        t.elapsed()
    };
    // Both run already: no launch, no pause.
    assert!(timed() < Duration::from_secs(4));
    r.ok("a", &["kill-app", "one"]);
    r.ok("a", &["kill-app", "two"]);
    while !r.names("a").is_empty() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(timed() >= Duration::from_secs(4));
    assert_eq!(r.names("a"), ["one", "two"]);
}

/// Two starters at the same moment still start each seat once.
#[test]
fn racing_starters_do_not_double_a_seat() {
    let r = Root::new("sb");
    r.ok("a", &["start"]);
    r.add("a", "one", "w1");
    r.add("a", "two", "w2");
    let spawn = || {
        let mut c = r.command("a", &["seat", "start", "--all"]);
        c.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
    };
    let mut both = [spawn(), spawn()];
    for c in &mut both {
        assert!(c.wait().unwrap().success());
    }
    // `seats` fails on two live apps with one name.
    assert_eq!(r.names("a"), ["one", "two"]);
}

#[test]
fn a_stopped_seat_stays_stopped_until_started_by_name() {
    let r = Root::new("sc");
    r.add("a", "one", "w1");
    r.add("a", "two", "w2");
    r.ok("a", &["start"]);
    assert_eq!(r.names("a"), ["one", "two"]);

    r.ok("a", &["seat", "stop", "one"]);
    assert_eq!(r.names("a"), ["two"]);
    r.ok("a", &["seat", "start", "--all"]);
    assert_eq!(r.names("a"), ["two"]);
    r.kill("a");
    r.ok("a", &["start"]);
    assert_eq!(r.names("a"), ["two"]);

    r.ok("a", &["seat", "start", "one"]);
    assert_eq!(r.names("a"), ["one", "two"]);
    r.kill("a");
    r.ok("a", &["start"]);
    assert_eq!(r.names("a"), ["one", "two"]);

    r.ok("a", &["seat", "stop", "--all"]);
    assert!(r.names("a").is_empty());
}

/// `seat stop` ends the seat's own app, never one whose name only looks like it.
#[test]
fn stop_only_ends_the_exact_launch_name() {
    let r = Root::new("sd");
    r.add("a", "one", "w1");
    r.ok("a", &["start"]);
    r.ok("a", &["launch", "--name", "one-more", "sleep", "300"]);
    r.ok("a", &["seat", "stop", "one"]);
    assert_eq!(r.names("a"), ["one-more"]);
    // Already stopped: a prefix match would now hit `one-more`.
    r.ok("a", &["seat", "stop", "one"]);
    assert_eq!(r.names("a"), ["one-more"]);
    // A name that is no seat is refused, even when an app has it.
    let o = r.run("a", &["seat", "stop", "one-more"]);
    assert_eq!(o.status.code(), Some(1), "{}", show(&o));
    assert!(text(&o.stderr).contains("no saved seat named one-more"), "{}", show(&o));
    assert_eq!(r.names("a"), ["one-more"]);
}

#[test]
fn a_broken_seats_file_is_reported_and_left_alone() {
    let r = Root::new("se");
    for bad in ["[[seat]\nname = ", "[[seat]]\nname = \"one\"\nsurprise = 1\n"] {
        std::fs::write(r.file(), bad).unwrap();
        for args in [
            vec!["start"],
            vec!["seat", "list"],
            vec!["seat", "start", "--all"],
            vec!["seat", "stop", "one"],
            vec!["seat", "add", "two", "--cwd", "/", "--", "true"],
        ] {
            let o = r.run("a", &args);
            assert_eq!(o.status.code(), Some(1), "{args:?}: {}", show(&o));
            let path = r.file().to_string_lossy().into_owned();
            assert!(text(&o.stderr).contains(&path), "{args:?} does not name the file: {}", show(&o));
            assert!(o.stdout.is_empty(), "{args:?}: {}", show(&o));
        }
        assert!(r.live("a").is_none(), "a host was started anyway");
        assert_eq!(std::fs::read_to_string(r.file()).unwrap(), bad);
    }
}

#[test]
fn a_credential_is_refused_and_never_repeated() {
    let r = Root::new("sf");
    let value = "hunter2hunter2";
    for (args, what) in [
        (vec!["tool".to_string(), "--api-key".into(), value.into()], "--api-key"),
        (vec!["tool".into(), format!("--Token={value}")], "--Token"),
        (vec!["tool".into(), "--password".into(), value.into()], "--password"),
        (vec!["env".into(), format!("MY_API_KEY={value}"), "tool".into()], "MY_API_KEY"),
        (vec!["sh".into(), "-c".into(), format!("DB_PASSWORD={value} tool")], "DB_PASSWORD"),
    ] {
        let mut cmd = vec!["seat", "add", "one", "--cwd", "/", "--"];
        cmd.extend(args.iter().map(String::as_str));
        let o = r.run("a", &cmd);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {}", show(&o));
        assert!(text(&o.stderr).contains(&format!("{what} looks like a credential")), "{args:?}: {}", show(&o));
        assert!(!show(&o).contains(value), "the value was printed: {}", show(&o));
        assert!(!r.file().exists(), "{args:?} was saved");
    }
    // Positive control: these only look a little like one.
    r.ok("a", &["seat", "add", "one", "--cwd", "/", "--", "tool", "--max-tokens", "5", "--token-file", "/x"]);
}

#[test]
fn the_seats_file_is_private_and_lists_what_was_saved() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |r: &Root| std::fs::metadata(r.file()).unwrap().permissions().mode() & 0o777;
    let r = Root::new("sg");
    r.add("a", "one", "w1");
    assert_eq!(mode(&r), 0o600);
    // One left readable by a hand edit is tightened by the next change.
    std::fs::set_permissions(r.file(), std::fs::Permissions::from_mode(0o644)).unwrap();
    r.add("a", "two", "w2");
    assert_eq!(mode(&r), 0o600);

    let list = |r: &Root| -> Value { serde_json::from_str(&r.ok("a", &["seat", "list", "--json"])).unwrap() };
    let want = |running: bool| {
        json!([
            {"name": "one", "cwd": r.path("w1"), "max": false, "command": "sleep", "args": ["300"], "answers": [], "answer_timeout": 60, "enabled": true, "running": running},
            {"name": "two", "cwd": r.path("w2"), "max": false, "command": "sleep", "args": ["300"], "answers": [], "answer_timeout": 60, "enabled": true, "running": running},
        ])
    };
    // No host is not an error: nothing is running, that is all.
    assert_eq!(list(&r), want(false));
    r.ok("a", &["start"]);
    assert_eq!(list(&r), want(true));

    // The same name twice, and names that could never be an address.
    for (name, code) in [("one", 1), ("7", 2), ("", 2)] {
        let o = r.run("a", &["seat", "add", name, "--cwd", "/", "--", "true"]);
        assert_eq!(o.status.code(), Some(code), "{name:?}: {}", show(&o));
    }
    // Removing a seat forgets it and leaves its app alone.
    r.ok("a", &["seat", "remove", "one"]);
    assert_eq!(list(&r).as_array().unwrap().len(), 1);
    assert_eq!(r.names("a"), ["one", "two"]);
}

/// The file is shared by all instances of a user, the seats are not: a scratch
/// instance must never start a second copy of someone's real seats.
#[test]
fn a_seat_belongs_to_the_instance_it_was_saved_in() {
    let r = Root::new("sh");
    r.add("a", "one", "w1");
    r.ok("b", &["start"]);
    r.ok("b", &["seat", "start", "--all"]);
    assert!(r.names("b").is_empty());
    assert_eq!(r.ok("b", &["seat", "list", "--json"]), "[]");
    let o = r.run("b", &["seat", "remove", "one"]);
    assert_eq!(o.status.code(), Some(1), "{}", show(&o));

    // The name is free in b, and each host runs its own.
    r.add("b", "one", "w2");
    r.ok("a", &["start"]);
    r.ok("b", &["start"]);
    assert_eq!((r.names("a"), r.names("b")), (vec!["one".to_string()], vec!["one".to_string()]));
    assert_ne!(r.seats("a")["one"]["pid"], r.seats("b")["one"]["pid"]);
}

/// One seat that cannot start does not hold back the others, and `start` still
/// prints its usual line; only the exit code and stderr tell.
#[test]
fn a_seat_that_cannot_start_fails_alone() {
    let r = Root::new("si");
    std::fs::create_dir(r.dir.join("gone")).unwrap();
    r.add("a", "lost", "gone");
    r.add("a", "one", "w1");
    std::fs::remove_dir(r.dir.join("gone")).unwrap();
    let o = r.run("a", &["start", "--json"]);
    assert_eq!(o.status.code(), Some(1), "{}", show(&o));
    assert_eq!(text(&o.stdout).trim(), r#"{"started":true,"running":true}"#);
    assert!(text(&o.stderr).contains("lost"), "{}", show(&o));
    assert!(text(&o.stderr).contains(&r.path("gone")), "{}", show(&o));
    assert_eq!(r.names("a"), ["one"]);
}

/// A saved `--answer` rule has to work at every start: the reason to save one is
/// that nobody is there after a reboot.
#[test]
fn a_saved_answer_is_given_at_every_start() {
    let r = Root::new("sk");
    // Prints a prompt, then writes the four bytes it reads as hex.
    let script = "stty -icanon -icrnl -echo; echo 'Trust this? Yes'; \
                  dd bs=1 count=4 2>/dev/null | od -An -tx1 | tr -d ' \\n' > answer.new; mv answer.new answer.hex; sleep 300";
    let file = r.dir.join("w1/answer.hex");
    r.ok("a", &[
        "seat", "add", "one", "--cwd", &r.path("w1"), "--answer", "Trust this? Yes=Down Enter", "--answer-timeout", "30",
        "--", "sh", "-c", script,
    ]);
    for round in ["first start", "start after the host was gone"] {
        let _ = std::fs::remove_file(&file);
        r.ok("a", &["start"]);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap_or_default(), "1b5b420d", "{round}: the prompt was not answered");
        r.kill("a");
    }
}
