//! Saved seats: `tuiui seat add|list|remove|start|stop`, started by
//! `tuiui start`. Runs the real binary; every command names its own instance
//! directory and every shared location points inside one private root.

mod common;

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
        let o = common::stop(args, |a| self.run(inst, a));
        assert!(o.status.success(), "{args:?} failed: {}", show(&o));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn path(&self, name: &str) -> String {
        self.dir.join(name).to_string_lossy().into_owned()
    }

    /// A self-explaining dump for a red seat test: the tail of the daemon's
    /// debug log (the instance writes it under its `HOME`, i.e. `<root>/home`)
    /// plus the live seat list. Used in a failure message so a failing run on
    /// CI explains itself without needing the runner's files afterwards.
    fn debug_tail(&self, inst: &str, lines: usize) -> String {
        let log = self.dir.join("home").join("tuiui-debug.log");
        let tail = std::fs::read_to_string(&log)
            .map(|s| {
                let all: Vec<&str> = s.lines().collect();
                let start = all.len().saturating_sub(lines);
                all[start..].join("\n")
            })
            .unwrap_or_else(|e| format!("<no debug log at {}: {e}>", log.display()));
        let seats = match self.run(inst, &["seat", "list", "--json"]) {
            o if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
            o => format!("<seat list failed: {}>", show(&o)),
        };
        format!("--- debug log tail ({inst}) ---\n{tail}\n--- seat list --json ---\n{seats}")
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
            let _ = common::stop(&["kill"], |a| self.run(inst, a));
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
    // The first `start` launches both seats a pause apart. This is the only
    // coverage of `seat_stagger_secs`: 16c9cbe dropped the `>= 4 s` assertion
    // when `kill-app` began disabling seats (a killed seat is no longer
    // started by `seat start --all`), so the pause went untested. Time it here,
    // where a real launch still happens (bus 13039).
    let first = Instant::now();
    r.ok("a", &["start"]);
    assert!(
        first.elapsed() >= Duration::from_secs(4),
        "the two seats must start a pause apart (seat_stagger_secs = 4); the first start took {:?}",
        first.elapsed()
    );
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
    // `kill-app` is a deliberate stop, so it disabled the seats (tsk-cednkh);
    // `seat start <name>` is the documented way back, and it re-enables them.
    r.ok("a", &["seat", "start", "one"]);
    r.ok("a", &["seat", "start", "two"]);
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
            {"name": "one", "cwd": r.path("w1"), "max": false, "command": "sleep", "args": ["300"], "answers": [], "answer_timeout": 60, "enabled": true, "running": running, "restarting": false, "restart_in": null, "failed": false, "exits": 0},
            {"name": "two", "cwd": r.path("w2"), "max": false, "command": "sleep", "args": ["300"], "answers": [], "answer_timeout": 60, "enabled": true, "running": running, "restarting": false, "restart_in": null, "failed": false, "exits": 0},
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

// ── tsk-cednkh: a saved seat that exits by itself is restarted ─────────────
//
// The observable is a marker file the seat's script appends to on every run
// (same pattern as a_saved_answer_is_given_at_every_start): a restart gains a
// line, a seat that is not restarted keeps one. `ps --json` is NOT used: the
// apphost removes an exited app from its list within ~16 ms (collect_frames),
// so a dead app never stays listed there: verified against the running
// binary, see the card's delivery message. Every test names its own instance
// directory; nothing is ever looked for in a shared directory.

/// A seat script that appends one line per run to `marker` (relative to the
/// seat's cwd), stays alive a moment so the launching CLI can confirm the app
/// (it polls the apphost for 5 s; an instant-exit app is reaped before it is
/// seen), then exits with `code`.
fn exit_script(marker: &str, code: u32) -> String {
    format!("echo run >> {marker}; sleep 1; exit {code}")
}

fn marker_lines(r: &Root, file: &str) -> usize {
    std::fs::read_to_string(r.dir.join("w1").join(file)).map(|t| t.lines().count()).unwrap_or(0)
}

/// `start` returns when the app is there, which can be before its script has
/// written its first line.
fn ran_once(r: &Root, file: &str) -> bool {
    wait_until(Duration::from_secs(10), || marker_lines(r, file) == 1)
}

/// Wait until `pred` holds or the deadline passes; returns whether it held.
fn wait_until(deadline: Duration, pred: impl Fn() -> bool) -> bool {
    let end = Instant::now() + deadline;
    while Instant::now() < end {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    pred()
}

/// The card's core case: a seat whose program crashes comes back on its own,
/// with nobody attached. The daemon is started detached and never gets a
/// client; the restart must still happen.
#[test]
fn a_crashed_seat_is_relaunched_while_nobody_is_attached() {
    let r = Root::new("sw1");
    let script = exit_script("crash.marker", 3);
    r.ok("a", &["seat", "add", "crashy", "--cwd", &r.path("w1"), "--", "sh", "-c", &script]);
    r.ok("a", &["start"]);
    assert!(ran_once(&r, "crash.marker"), "the seat ran once to start");
    // First restart delay is 5 s; give it a generous window.
    assert!(
        wait_until(Duration::from_secs(25), || marker_lines(&r, "crash.marker") >= 2),
        "the crashed seat was not relaunched while detached; marker has {}",
        marker_lines(&r, "crash.marker")
    );
}

/// A deliberate stop is never a crash to restart: `kill-app` ends the seat and
/// it stays ended. (The card wants the CLI to disable the seat before killing,
/// so even a racing restart cannot bring it back.)
#[test]
fn a_seat_ended_with_kill_app_is_not_relaunched() {
    let r = Root::new("sw2");
    r.ok("a", &["seat", "add", "sleeper", "--cwd", &r.path("w1"), "--", "sleep", "300"]);
    r.ok("a", &["start"]);
    r.ok("a", &["kill-app", "sleeper"]);
    // Well past the first restart delay: if the kill were read as a crash, a
    // relaunch would show up here. The seat has no marker of its own (sleep
    // writes none), so the check is that it stays dead and `seat list` shows
    // it disabled.
    std::thread::sleep(Duration::from_millis(8000));
    let list: serde_json::Value = serde_json::from_str(&r.ok("a", &["seat", "list", "--json"])).unwrap();
    let row = list.as_array().unwrap().iter().find(|s| s["name"] == "sleeper").expect("seat listed");
    assert_eq!(row["enabled"], false, "kill-app must leave the seat disabled");
    assert_eq!(row["running"], false, "the killed seat must stay down");
}

/// A clean exit (code 0) counts as deliberate: the seat is not restarted.
#[test]
fn a_seat_that_exits_cleanly_is_not_relaunched() {
    let r = Root::new("sw3");
    let script = exit_script("clean.marker", 0);
    r.ok("a", &["seat", "add", "cleany", "--cwd", &r.path("w1"), "--", "sh", "-c", &script]);
    r.ok("a", &["start"]);
    assert!(ran_once(&r, "clean.marker"), "the seat ran once to start");
    std::thread::sleep(Duration::from_millis(8000));
    assert_eq!(marker_lines(&r, "clean.marker"), 1, "a clean exit must not be restarted");
}

/// The same crash, then a client attaches right away: exactly one relaunch,
/// and the restart count stays one. The attach must not make the daemon count
/// or restart the exit a second time. The seat crashes on its FIRST run only;
/// after the relaunch it stays up, so "exactly one" is a real bound (a seat
/// that crashed forever would legitimately restart again on the backoff).
#[test]
fn a_crash_with_an_attach_at_once_relaunches_exactly_once() {
    let r = Root::new("sw4");
    // Crash only when the marker is absent (first run); once relaunched the
    // marker exists and the seat stays up for the rest of the test.
    let script = "n=$(wc -l < once.marker 2>/dev/null || echo 0); echo run >> once.marker; \
                  if [ \"$n\" -eq 0 ]; then sleep 1; exit 3; fi; sleep 300";
    r.ok("a", &["seat", "add", "crashy", "--cwd", &r.path("w1"), "--", "sh", "-c", script]);
    r.ok("a", &["start"]);
    // Attach immediately: the detached restart and the attached path race.
    // The drain thread owns the socket for the rest of the process life (the
    // instance kill in Root::drop ends the daemon); joining it would hang.
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let mut s = UnixStream::connect(r.dir.join("a").join("daemon.sock")).expect("attach");
    s.write_all(b"{\"Resize\":{\"w\":120,\"h\":40}}\n").expect("send the size");
    let _drain = std::thread::spawn(move || {
        let mut s = s;
        let mut buf = [0u8; 4096];
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    assert!(
        wait_until(Duration::from_secs(25), || marker_lines(&r, "once.marker") >= 2),
        "the crashed seat was not relaunched after an attach; marker has {}\n{}",
        marker_lines(&r, "once.marker"),
        r.debug_tail("a", 80)
    );
    // Give a second restart window the chance to fire wrongly, then it must
    // still be exactly one relaunch (two runs), not more.
    std::thread::sleep(Duration::from_millis(8000));
    assert_eq!(marker_lines(&r, "once.marker"), 2, "the exit was handled more than once");
}

/// An ordinary app (not a seat) that exits while detached is left alone: the
/// seat watch must not invent a restart for it. (The apphost still lists exited
/// apps for ~16 ms, then removes them; what matters here is that nothing
/// relaunches it.)
#[test]
fn an_ordinary_app_that_exits_while_detached_is_not_relaunched() {
    let r = Root::new("sw5");
    let script = exit_script("plain.marker", 3);
    r.ok("a", &["start"]);
    // Pin the app's cwd to w1 so the marker lands where marker_lines reads it.
    r.ok("a", &["launch", "--name", "plain", "--cwd", &r.path("w1"), "sh", "-c", &script]);
    assert!(ran_once(&r, "plain.marker"), "the app ran once");
    std::thread::sleep(Duration::from_millis(8000));
    assert_eq!(marker_lines(&r, "plain.marker"), 1, "a non-seat app must never be relaunched");
}

// MUST FIX 2 (review 12750): the watch state is saved on every daemon tick
// regardless of whether it changed, so while a seat lives the daemon writes and
// fsyncs the state file once a second for as long as the seat lives. After the
// fix the state is saved only when it changed: the file stops being replaced
// during a healthy run (mtime and inode stay put), and the seat still restarts
// after a crash.
#[test]
fn a_live_seat_stops_rewriting_the_watch_state() {
    let r = Root::new("w2");
    r.ok("a", &[
        "seat", "add", "sleeper", "--cwd", &r.path("w1"), "--", "sh", "-c", "sleep 100000",
    ]);
    r.ok("a", &["start"]);
    // Wait for the seat to be up, then for the first writes to land.
    assert!(
        wait_until(Duration::from_secs(15), || r.names("a").contains(&"sleeper".to_string())),
        "the seat did not start"
    );
    std::thread::sleep(Duration::from_millis(2500));

    let state = r.dir.join("a").join("seatwatch.toml");
    let first = std::fs::metadata(&state)
        .unwrap_or_else(|e| panic!("seatwatch.toml must exist while the seat lives: {e}"));
    let first_mtime = first.modified().expect("mtime");
    let first_inode = inode_of(&first);

    // The seat lives for 100 s; watch well past the old one-write-a-second rate.
    std::thread::sleep(Duration::from_millis(6000));
    let second = std::fs::metadata(&state).expect("seatwatch.toml still exists");
    let second_mtime = second.modified().expect("mtime");
    let second_inode = inode_of(&second);
    assert_eq!(
        first_inode, second_inode,
        "seatwatch.toml was replaced; the state must be saved only when it changed"
    );
    let drift = second_mtime
        .duration_since(first_mtime)
        .unwrap_or_default()
        .as_millis();
    assert!(
        drift <= 1500,
        "seatwatch.toml was rewritten during the healthy run: mtime drift {drift} ms over ~6 s"
    );

    // The watch still works: a crashing seat restarts (the script writes a
    // marker on every run, so a restart appends a line). `seat add` only saves;
    // `seat start` launches it. The healthy seat keeps running, so the two are
    // watched side by side.
    r.ok("a", &[
        "seat", "add", "crashy", "--cwd", &r.path("w1"), "--", "sh", "-c",
        "echo run >> cr.marker; sleep 1; exit 3; sleep 300",
    ]);
    r.ok("a", &["seat", "start", "crashy"]);
    assert!(
        wait_until(Duration::from_secs(25), || marker_lines(&r, "cr.marker") >= 2),
        "the crashed seat was not relaunched; marker has {}",
        marker_lines(&r, "cr.marker")
    );
}

fn inode_of(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

/// The seatwatch relaunch must not dump the whole `Launch` (args AND answers)
/// into the debug log: `fire_due_restarts` logs the relaunch itself ("seatwatch:
/// seat NAME relaunched" / "... relaunch failed; retrying in Ns", the restart
/// event's outcome half), and the `apply` dump would additionally print the
/// seat's `--answer` rules (secret-ish input) on every restart. The initial
/// `seat start` goes through the control socket and is NOT in scope here, so
/// the check is scoped to the restart: the `apply Launch` dump must not appear
/// anywhere in the restart's log, from the crash line ("exited by itself") to
/// the end, not just after the outcome line (tsk-cednkh final review item F).
#[test]
fn the_seatwatch_relaunch_does_not_log_args_or_answers() {
    let r = Root::new("sl");
    let script = "echo run >> rel.marker; sleep 1; exit 3; sleep 300";
    r.ok("a", &[
        "seat", "add", "secret", "--cwd", &r.path("w1"),
        "--answer", "Trust this? Yes=Down Enter", "--answer-timeout", "30",
        "--", "sh", "-c", script,
    ]);
    r.ok("a", &[ "start" ]);
    // Wait for the crash + the first relaunch (first delay 5 s).
    assert!(
        wait_until(Duration::from_secs(25), || marker_lines(&r, "rel.marker") >= 2),
        "the crashed seat was not relaunched; marker has {}",
        marker_lines(&r, "rel.marker")
    );
    let log = std::fs::read_to_string(r.dir.join("home/tuiui-debug.log")).unwrap_or_default();
    // The relaunch is logged with its outcome (by name only)...
    assert!(
        log.contains("seatwatch: seat secret relaunched"),
        "the relaunch must still be logged; log tail:\n{}",
        r.debug_tail("a", 30)
    );
    // ...and the restart path must not dump the whole Launch via `apply`. The
    // initial start (control socket) also dumps it; scope to the restart's
    // whole log: from the crash line that starts the restart to the end of the
    // log. (`autoanswer: pending` is a separate pre-existing log that fires on
    // every launch, initial and restart; not this item.)
    let restart = log
        .split_once("seatwatch: seat secret exited by itself")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    assert!(
        !restart.contains("apply Launch"),
        "the restart path must not dump the whole Launch (args and answers) via apply, before or after the outcome line; log tail:\n{}",
        r.debug_tail("a", 30)
    );
}

/// tsk-cednkh round-2 item 10: a disabled seat never shows "restarting".
///
/// A seat that was killed or disabled keeps its watch state, and the daemon may
/// still have a restart scheduled for it. But `seat list` must not claim a
/// disabled seat is restarting, a disabled seat is not coming back on its own,
/// so showing "restarting" (or a countdown) is wrong in both the text and the
/// JSON output.
#[test]
fn a_disabled_seat_never_shows_restarting() {
    let r = Root::new("ds1");
    r.ok("a", &["seat", "add", "sleeper", "--cwd", &r.path("w1"), "--", "sleep", "300"]);
    r.ok("a", &["start"]);
    r.ok("a", &["kill-app", "sleeper"]);
    // The seat is now disabled. Plant a pending restart in its watch state to
    // simulate the daemon having scheduled one before the kill landed.
    let mut state = tuiui::seatwatch::SeatWatchState::default();
    state.entry_mut("sleeper").restart_at = Some(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 30,
    );
    tuiui::seatwatch::save(&r.dir.join("a"), &state).unwrap();
    let list: serde_json::Value =
        serde_json::from_str(&r.ok("a", &["seat", "list", "--json"])).unwrap();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "sleeper")
        .expect("seat listed");
    assert_eq!(row["enabled"], false, "the seat is disabled");
    assert_eq!(row["restarting"], false, "a disabled seat never shows restarting");
    assert_eq!(row["restart_in"], serde_json::Value::Null, "no restart countdown");
    // The text table must agree.
    let table = r.ok("a", &["seat", "list"]);
    let line = table.lines().find(|l| l.contains("sleeper")).expect("seat in the table");
    assert!(
        !line.contains("restarting"),
        "the text table must not show a disabled seat as restarting: {line}"
    );
}

/// tsk-cednkh round-2 item 11: when the seats store cannot be written, `kill-app`
/// must refuse the kill and exit non-zero. Killing an enabled seat would have the
/// daemon restart it, so reporting "sent kill" would be claiming a success we did
/// not get. Make the seats dir read-only so the disable's save fails.
#[test]
fn kill_app_refuses_when_the_seat_cannot_be_disabled() {
    let r = Root::new("kd1");
    r.ok("a", &["seat", "add", "sleeper", "--cwd", &r.path("w1"), "--", "sleep", "300"]);
    r.ok("a", &["start"]);
    // The seat app is up. Make the seats dir read-only so `disable`'s save fails.
    let seats_dir = r.dir.join("config/tuiui");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&seats_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let o = common::stop(&["kill-app", "sleeper"], |a| r.run("a", a));
    // Restore so cleanup (and the Drop) works.
    std::fs::set_permissions(&seats_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_ne!(
        o.status.code(),
        Some(0),
        "kill-app must not claim success when the disable fails: {}",
        show(&o)
    );
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("could not disable") || err.contains("could not open"),
        "the failure must be reported on stderr: {}",
        err
    );
    // The kill was refused, so the seat app must still be running.
    assert!(
        r.names("a").contains(&"sleeper".to_string()),
        "the kill was refused, so the seat app stays up"
    );
}
