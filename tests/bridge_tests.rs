//! `tuiui bridge --app`: the real binary against a private instance. The far
//! end of the bridge's stdin is untrusted.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tuiui::apphost::proto::{HostEvt, HostReq, InputOutcome};

const DEADLINE: Duration = Duration::from_secs(20);

struct Env {
    root: PathBuf,
    user: String,
}

impl Env {
    fn new(tag: &str) -> Env {
        let env = Env::empty(tag);
        let o = env.run(&["start"]);
        assert!(o.status.success(), "start: {o:?}");
        env
    }

    /// The private directories, with nothing running in them.
    fn empty(tag: &str) -> Env {
        let user = format!("br{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("bridge-{user}"));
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

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        c.arg("--instance")
            .arg(self.root.join("inst"))
            .args(args)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("USER", &self.user)
            .env_remove("TUIUI_DEBUG")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run tuiui")
    }

    /// The `ps --json` row of the app launched as `name`, if it is there.
    fn row(&self, name: &str) -> Option<serde_json::Value> {
        let o = self.run(&["ps", "--json"]);
        let doc: serde_json::Value = serde_json::from_slice(&o.stdout).ok()?;
        doc["apps"].as_array()?.iter().find(|a| a["launch_name"] == name).cloned()
    }

    fn text(&self, id: u64) -> String {
        String::from_utf8_lossy(&self.run(&["capture", &id.to_string()]).stdout).trim_end().to_string()
    }

    /// Launch `sh -c script` as `name`; returns its id once it printed `ready`.
    fn launch(&self, name: &str, script: &str, ready: &str) -> u64 {
        let o = self.run(&["launch", "--name", name, "sh", "-c", script]);
        assert!(o.status.success(), "launch {name}: {o:?}");
        poll(&format!("{name} ready"), || {
            let id = self.row(name)?["id"].as_u64()?;
            self.text(id).contains(ready).then_some(id)
        })
    }

    /// The row once its size stopped moving (the desktop sizes a new window).
    fn settled(&self, name: &str) -> serde_json::Value {
        let size = |v: &serde_json::Value| (v["cols"].clone(), v["rows"].clone());
        let mut last = self.row(name).expect("app");
        let mut same = 0;
        poll("a settled size", || {
            let now = self.row(name)?;
            same = if size(&now) == size(&last) { same + 1 } else { 0 };
            last = now.clone();
            (same >= 5).then_some(now)
        })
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

/// A running bridge; killed by handle on drop.
struct Bridge {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    /// Every stdout line read so far.
    seen: Vec<String>,
}

impl Bridge {
    fn start(env: &Env, args: &[&str]) -> Bridge {
        let mut all = vec!["bridge"];
        all.extend_from_slice(args);
        let mut child = env
            .cmd(&all)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bridge");
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take();
        Bridge { child, stdin, lines, seen: Vec::new() }
    }

    fn send_line(&mut self, line: &str) {
        let w = self.stdin.as_mut().expect("stdin open");
        writeln!(w, "{line}").and_then(|_| w.flush()).expect("write to the bridge");
    }

    fn send(&mut self, req: &HostReq) {
        self.send_line(&serde_json::to_string(req).unwrap());
    }

    /// Read until an event matches; every line must be a `HostEvt`.
    fn expect(&mut self, what: &str, mut want: impl FnMut(&HostEvt) -> bool) -> HostEvt {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).unwrap_or_else(|e| panic!("waiting for {what}: {e}"));
            self.seen.push(line.clone());
            let evt: HostEvt = serde_json::from_str(&line).expect("stdout line is a HostEvt");
            if want(&evt) {
                return evt;
            }
        }
    }

    fn wait_exit(&mut self) -> (Option<i32>, String) {
        let status = poll("the bridge to exit", || self.child.try_wait().expect("try_wait"));
        let mut err = String::new();
        if let Some(mut e) = self.child.stderr.take() {
            let _ = e.read_to_string(&mut err);
        }
        (status.code(), err)
    }

    /// Every line read so far parses and is about `app` alone.
    fn assert_only(&self, app: u64) {
        for line in &self.seen {
            let ids: Vec<u64> = match serde_json::from_str::<HostEvt>(line).expect("stdout line is a HostEvt") {
                HostEvt::Frame { app, .. }
                | HostEvt::Gone { app, .. }
                | HostEvt::Text { app, .. }
                | HostEvt::InputDone { app, .. }
                | HostEvt::Respawned { app, .. } => vec![app],
                HostEvt::Roster { apps, .. } => apps.iter().map(|a| a.app).collect(),
                HostEvt::AppList { apps } => apps.iter().map(|a| a.app).collect(),
                other @ (HostEvt::Spawned { .. } | HostEvt::SpawnFailed { .. } | HostEvt::ReplaceResult { .. }) => panic!("leaked {other:?}"),
            };
            assert!(ids.iter().all(|i| *i == app), "a line names another app than {app}: {ids:?}");
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn is_frame(e: &HostEvt) -> bool {
    matches!(e, HostEvt::Frame { .. })
}

fn is_text(e: &HostEvt, id: u64) -> bool {
    matches!(e, HostEvt::Text { req_id, .. } if *req_id == id)
}

#[test]
fn read_only_bridge_changes_nothing_and_shows_one_app() {
    let env = Env::new("ro");
    let a = env.launch("aaa", "echo ready-A; exec cat", "ready-A");
    let b = env.launch("bbb", "echo ready-B; exec cat", "ready-B");
    let (row_a, row_b) = (env.settled("aaa"), env.settled("bbb"));
    let (text_a, text_b) = (env.text(a), env.text(b));

    let mut br = Bridge::start(&env, &["--app", &a.to_string(), "--read-only"]);
    br.expect("a frame", is_frame);
    for id in [a, b] {
        br.send(&HostReq::Input { app: id, bytes: b"intruder\n".to_vec(), req_id: 0 });
        br.send(&HostReq::Resize { app: id, cols: 33, rows: 7 });
        br.send(&HostReq::Scroll { app: id, lines: 3 });
        br.send(&HostReq::SetMeta { app: id, meta: b"{}".to_vec() });
        br.send(&HostReq::Kill { app: id });
        br.send(&HostReq::Respawn { req_id: 3, app: id, cmd: Some("true".into()), args: None, cwd: None });
    }
    br.send(&HostReq::Spawn { req_id: 4, cmd: "sleep".into(), args: vec!["30".into()], cwd: None, cols: 10, rows: 5 });
    br.send(&HostReq::Watch { apps: vec![b] });
    br.send(&HostReq::ListApps);
    br.send(&HostReq::ReadText { req_id: 98, app: b, from: 0, count: 50 });
    br.send_line("this is not a request");
    br.send(&HostReq::ReplaceIfIdle { req_id: 5 });
    br.send(&HostReq::Shutdown);
    // The requests were processed, not just late: they are applied in order, so
    // this reply comes after all of them; a second one comes a tick later.
    br.send(&HostReq::ReadText { req_id: 99, app: a, from: 0, count: 50 });
    br.expect("the first text reply", |e| is_text(e, 99));
    br.send(&HostReq::ReadText { req_id: 100, app: a, from: 0, count: 50 });
    br.expect("the second text reply", |e| is_text(e, 100));

    br.assert_only(a);
    assert!(env.run(&["ps"]).status.success(), "the app server still answers");
    for (name, id, row, text) in [("aaa", a, &row_a, &text_a), ("bbb", b, &row_b, &text_b)] {
        let now = env.row(name).unwrap_or_else(|| panic!("{name} is gone"));
        for key in ["id", "pid", "cmd", "args", "cols", "rows", "alive", "on_desktop", "label", "minimized"] {
            assert_eq!(now[key], row[key], "{name}: {key} changed");
        }
        assert_eq!(&env.text(id), text, "{name}: text changed");
    }
    let apps: serde_json::Value = serde_json::from_slice(&env.run(&["ps", "--json"]).stdout).unwrap();
    assert_eq!(apps["apps"].as_array().unwrap().len(), 2, "nothing was spawned");
    br.stdin = None;
    assert_eq!(br.wait_exit().0, Some(0));
}

#[test]
fn interactive_bridge_types_resizes_and_puts_the_size_back() {
    let env = Env::new("rw");
    let a = env.launch("aaa", "echo ready-A; exec cat", "ready-A");
    let was = env.settled("aaa");
    let mut br = Bridge::start(&env, &["--app", "aaa"]);
    br.expect("a frame", is_frame);
    br.send(&HostReq::Input { app: a, bytes: b"typed-here\n".to_vec(), req_id: 0 });
    poll("the input to reach the app", || env.text(a).contains("typed-here").then_some(()));
    br.send(&HostReq::Resize { app: a, cols: 41, rows: 11 });
    br.expect("a resized frame", |e| matches!(e, HostEvt::Frame { grid, .. } if grid.width() == 41 && grid.height() == 11));
    br.stdin = None;
    let (code, err) = br.wait_exit();
    assert_eq!(code, Some(0), "{err}");
    poll("the old size", || {
        let now = env.row("aaa")?;
        (now["cols"] == was["cols"] && now["rows"] == was["rows"] && now["alive"] == true).then_some(())
    });
    br.assert_only(a);
}

#[test]
fn the_far_end_learns_that_its_input_was_not_delivered() {
    let env = Env::new("lost");
    let a = env.launch("aaa", "stty raw -echo; echo ready-A; exec sleep 60", "ready-A");
    let b = env.launch("bbb", "echo ready-B; exec cat", "ready-B");
    let mut br = Bridge::start(&env, &["--app", "aaa"]);
    br.expect("a frame", is_frame);
    let answer = |br: &mut Bridge, id: u64, bytes: Vec<u8>| {
        br.send(&HostReq::Input { app: a, bytes, req_id: id });
        match br.expect("the answer", |e| matches!(e, HostEvt::InputDone { req_id, .. } if *req_id == id)) {
            HostEvt::InputDone { outcome, .. } => outcome,
            _ => unreachable!(),
        }
    };
    assert_eq!(answer(&mut br, 1, vec![b'x'; 150_000]), InputOutcome::Queued);
    let full = (2..20).find(|id| answer(&mut br, *id, vec![b'x'; 150_000]) == InputOutcome::Full);
    assert!(full.is_some(), "the queue never filled");
    assert_eq!(answer(&mut br, 20, b"\r".to_vec()), InputOutcome::EnterHeld);
    // Without a `req_id` the far end is told too.
    br.send(&HostReq::Input { app: a, bytes: vec![b'x'; 150_000], req_id: 0 });
    br.expect("the notice", |e| matches!(e, HostEvt::InputDone { req_id: 0, outcome: InputOutcome::Full, .. }));
    br.assert_only(a);
    // Only that app waits.
    assert!(env.run(&["send", "bbb", "--enter", "still-here"]).status.success());
    poll("the other app to read", || env.text(b).contains("still-here").then_some(()));
}

#[test]
fn a_static_app_is_shown_by_name_and_by_id() {
    let env = Env::new("st");
    let b = env.launch("bbb", "echo ready-B; exec sleep 60", "ready-B");
    let a = env.launch("aaa", "echo ready-A; exec sleep 60", "ready-A");
    env.settled("aaa");
    env.settled("bbb");
    for target in ["aaa".to_string(), a.to_string()] {
        let mut br = Bridge::start(&env, &["--app", &target]);
        match br.expect("the first line", |_| true) {
            HostEvt::Roster { apps, proto, .. } => {
                assert_eq!(apps.iter().map(|x| x.app).collect::<Vec<_>>(), [a], "{target}");
                assert!(proto >= 3);
            }
            other => panic!("{target}: first line is {other:?}"),
        }
        br.expect("a frame of an app that prints nothing more", is_frame);
        br.assert_only(a);
    }
    assert!(env.row("bbb").is_some() && b != a);
}

const TICKER: &str = "i=0; while :; do i=$((i+1)); echo tick$i; sleep 0.05; done";

#[test]
fn a_stdout_nobody_reads_stalls_only_that_bridge() {
    let env = Env::new("bp");
    let a = env.launch("aaa", TICKER, "tick");
    env.settled("aaa");
    let id = a.to_string();
    let mut stuck = env
        .cmd(&["bridge", "--app", &id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn bridge");
    let mut br = Bridge::start(&env, &["--app", &id, "--read-only"]);
    // Enough frames that the unread pipe has long been full.
    for _ in 0..60 {
        br.expect("fresh frames", is_frame);
    }
    br.assert_only(a);
    assert_eq!(env.row("aaa").expect("app")["alive"], true);
    // Detaching still works with its stdout full.
    drop(stuck.stdin.take());
    let deadline = Instant::now() + DEADLINE;
    let status = loop {
        if let Some(s) = stuck.try_wait().unwrap() {
            break Some(s);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = stuck.kill();
    let _ = stuck.wait();
    assert_eq!(status.and_then(|s| s.code()), Some(0), "the stuck bridge did not detach");
    br.expect("frames after the other bridge left", is_frame);
}

#[test]
fn app_exit_writes_gone_and_ends_the_bridge() {
    let env = Env::new("go");
    let a = env.launch("aaa", "echo ready-A; read x", "ready-A");
    let mut br = Bridge::start(&env, &["--app", &a.to_string()]);
    br.expect("a frame", is_frame);
    // Stdin stays open: only the app's exit can end the bridge.
    assert!(env.run(&["send", &a.to_string(), "--enter", "bye"]).status.success());
    br.expect("Gone", |e| matches!(e, HostEvt::Gone { app, .. } if *app == a));
    let (code, err) = br.wait_exit();
    assert_eq!(code, Some(0), "{err}");
    br.assert_only(a);
}

#[test]
fn refuses_bad_arguments_and_unknown_apps() {
    let env = Env::new("args");
    for args in [&["bridge"][..], &["bridge", "--desktop"], &["bridge", "--app", "1", "--x"]] {
        let o = env.run(args);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {o:?}");
        assert!(o.stdout.is_empty());
        assert!(String::from_utf8_lossy(&o.stderr).contains("usage: tuiui bridge --app <app>"));
    }
    let o = env.run(&["bridge", "--app", "99999"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(o.stdout.is_empty());
    assert!(String::from_utf8_lossy(&o.stderr).contains("no app 99999"));
}

/// The bridge is a boundary: when the granted app is not there, a gateway that
/// connects again must not end up in another one with a similar name or title.
#[test]
fn a_name_is_the_exact_launch_name_and_never_a_guess() {
    let env = Env::new("exact");
    env.launch("dev-shell", "printf '\\033]0;dev\\007'; echo ready-D; exec sleep 60", "ready-D");
    poll("the title", || (env.row("dev-shell")?["app_title"] == "dev").then_some(()));
    for near in ["dev", "dev-", "DEV-SHELL"] {
        let o = env.run(&["bridge", "--app", near]);
        assert_eq!(o.status.code(), Some(1), "{near}: {o:?}");
        assert!(o.stdout.is_empty(), "{near}: {o:?}");
        assert!(String::from_utf8_lossy(&o.stderr).contains(&format!("no app named {near}")), "{o:?}");
    }
    let mut br = Bridge::start(&env, &["--app", "dev-shell"]);
    br.expect("a frame", is_frame);
}

/// An app server before v12 has no input queue: one app that is not reading
/// would let the far end freeze every app. It gets no interactive bridge.
#[test]
fn an_app_server_without_input_queues_gets_no_interactive_bridge() {
    let env = Env::empty("old");
    let sock = env.root.join("inst").join("apphost.sock");
    let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let _ = c.unwrap().write_all(b"{\"Roster\":{\"apps\":[],\"proto\":11}}\n");
        }
    });
    let o = env.run(&["bridge", "--app", "7"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(o.stdout.is_empty(), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("--read-only works"), "{o:?}");
    // Watching is not refused for its version: it gets as far as the app list.
    let o = env.run(&["bridge", "--app", "7", "--read-only"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("no app 7"), "{o:?}");
}

#[test]
fn an_over_long_request_line_ends_the_bridge() {
    let env = Env::new("long");
    let a = env.launch("aaa", "echo ready-A; exec sleep 60", "ready-A");
    let mut br = Bridge::start(&env, &["--app", &a.to_string()]);
    br.expect("a frame", is_frame);
    let w = br.stdin.as_mut().expect("stdin open");
    // No newline, and stdin stays open. The write may fail once the bridge goes.
    let _ = w.write_all(&vec![b'x'; tuiui::protocol::MAX_HOST_LINE + 2]);
    let (code, err) = br.wait_exit();
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("detaching"), "{err}");
    assert_eq!(env.row("aaa").expect("app")["alive"], true);
}

#[test]
fn a_closed_app_server_ends_the_bridge_with_exit_1() {
    let env = Env::new("dead");
    let a = env.launch("aaa", "echo ready-A; exec sleep 60", "ready-A");
    let mut br = Bridge::start(&env, &["--app", &a.to_string()]);
    br.expect("a frame", is_frame);
    assert!(env.run(&["kill"]).status.success());
    let (code, err) = br.wait_exit();
    // `kill` stops the app first or closes the socket first.
    let gone = br.lines.try_iter().any(|l| l.starts_with("{\"Gone\""));
    assert!((code == Some(1) && err.contains("connection closed")) || (code == Some(0) && gone), "{code:?} {err}");
}

/// Asked to stop by a signal, the bridge leaves like after a closed stdin.
#[test]
fn a_signal_to_stop_puts_the_size_back() {
    let env = Env::new("sig");
    let a = env.launch("aaa", "echo ready-A; exec cat", "ready-A");
    let was = env.settled("aaa");
    for signal in ["-TERM", "-HUP", "-INT"] {
        let mut br = Bridge::start(&env, &["--app", "aaa"]);
        br.expect("a frame", is_frame);
        br.send(&HostReq::Resize { app: a, cols: 41, rows: 11 });
        br.expect("a resized frame", |e| matches!(e, HostEvt::Frame { grid, .. } if grid.width() == 41 && grid.height() == 11));
        let pid = br.child.id().to_string();
        assert!(Command::new("kill").args([signal, &pid]).status().unwrap().success());
        let (code, err) = br.wait_exit();
        assert_eq!(code, Some(0), "{signal}: {err}");
        poll("the old size", || {
            let now = env.row("aaa")?;
            (now["cols"] == was["cols"] && now["rows"] == was["rows"] && now["alive"] == true).then_some(())
        });
    }
}

/// A far end that sends as fast as it can: other apps stay usable, and the
/// bridge still detaches and puts the size back.
#[test]
fn a_flood_of_requests_leaves_the_other_apps_usable() {
    let env = Env::new("flood");
    let a = env.launch("aaa", "echo ready-A; exec cat", "ready-A");
    let b = env.launch("bbb", "echo ready-B; exec cat", "ready-B");
    let was = env.settled("aaa");
    let mut br = Bridge::start(&env, &["--app", "aaa"]);
    br.expect("a frame", is_frame);
    let mut w = br.stdin.take().unwrap();
    let flood = {
        let lines: String = [
            HostReq::Resize { app: a, cols: 500, rows: 100 },
            HostReq::Scroll { app: a, lines: 10_000 },
            HostReq::Input { app: a, bytes: b"x\n".to_vec(), req_id: 0 },
            HostReq::Watch { apps: vec![b] },
            HostReq::Resize { app: a, cols: 2, rows: 1 },
        ]
        .iter()
        .map(|r| serde_json::to_string(r).unwrap() + "\n")
        .collect();
        std::thread::spawn(move || while w.write_all(lines.as_bytes()).is_ok() {})
    };
    for n in 0..5 {
        let word = format!("still-here-{n}");
        let start = Instant::now();
        let o = env.run(&["send", "bbb", "--enter", &word]);
        let took = start.elapsed();
        println!("send {n} took {took:?}");
        assert!(o.status.success(), "send {n} after {took:?}: {}", String::from_utf8_lossy(&o.stderr));
        poll("the other app to read", || env.text(b).contains(&word).then_some(()));
    }
    // Stopped in the middle of it: what still waits in the pipe is not sent.
    assert!(Command::new("kill").arg(br.child.id().to_string()).status().unwrap().success());
    let (code, err) = br.wait_exit();
    flood.join().unwrap();
    assert_eq!(code, Some(0), "{err}");
    poll("the old size", || {
        let now = env.row("aaa")?;
        (now["cols"] == was["cols"] && now["rows"] == was["rows"] && now["alive"] == true).then_some(())
    });
}

/// The same with requests that get an answer, which the far end reads as fast
/// as they come. Two of them pass a read-only bridge too.
#[test]
fn a_flood_of_answered_requests_leaves_the_other_apps_usable() {
    let env = Env::new("asked");
    let a = env.launch("aaa", "seq 1 9000; echo ready-A; exec cat", "ready-A");
    let b = env.launch("bbb", "echo ready-B; exec cat", "ready-B");
    let send = |what: &str, n: usize| {
        let word = format!("{what}-{n}");
        let start = Instant::now();
        let o = env.run(&["send", "bbb", "--enter", &word]);
        let took = start.elapsed();
        println!("{what} {n} took {took:?}");
        assert!(o.status.success(), "{what} {n} after {took:?}: {}", String::from_utf8_lossy(&o.stderr));
        poll("the other app to read", || env.text(b).contains(&word).then_some(()));
    };
    for n in 0..5 {
        send("quiet", n);
    }
    for (what, args) in [("read-only", &["--app", "aaa", "--read-only"][..]), ("typing", &["--app", "aaa"][..])] {
        let mut br = Bridge::start(&env, args);
        br.expect("a frame", is_frame);
        let mut w = br.stdin.take().unwrap();
        let mut reqs = vec![HostReq::ReadText { req_id: 1, app: a, from: 0, count: 5000 }, HostReq::ListApps];
        if what == "typing" {
            reqs.push(HostReq::Input { app: a, bytes: b"x\n".to_vec(), req_id: 1 });
        }
        let lines: String = reqs.iter().map(|r| serde_json::to_string(r).unwrap() + "\n").collect();
        let flood = std::thread::spawn(move || while w.write_all(lines.as_bytes()).is_ok() {});
        for n in 0..5 {
            send(what, n);
        }
        assert!(Command::new("kill").arg(br.child.id().to_string()).status().unwrap().success());
        let (code, err) = br.wait_exit();
        flood.join().unwrap();
        assert_eq!(code, Some(0), "{what}: {err}");
    }
}

fn say(s: &mut std::os::unix::net::UnixStream, evt: &HostEvt) {
    writeln!(s, "{}", serde_json::to_string(evt).unwrap()).unwrap();
}

/// A bridge attached to app 7 of a stand-in app server, the server's end of
/// the connection, and the requests that arrive there.
fn fake_apphost(env: &Env) -> (Bridge, std::os::unix::net::UnixStream, impl Iterator<Item = HostReq> + Send) {
    let l = std::os::unix::net::UnixListener::bind(env.root.join("inst").join("apphost.sock")).unwrap();
    let mut br = Bridge::start(env, &["--app", "7"]);
    let (mut s, _) = l.accept().unwrap();
    let mut got = BufReader::new(s.try_clone().unwrap())
        .lines()
        .map_while(Result::ok)
        .map(|l| serde_json::from_str::<HostReq>(&l).unwrap());
    let roster = r#"{"Roster":{"apps":[{"app":7,"meta":[],"pid":null}],"proto":12}}"#;
    say(&mut s, &serde_json::from_str(roster).unwrap());
    assert!(matches!(got.next(), Some(HostReq::Watch { .. })));
    say(&mut s, &HostEvt::Frame {
        app: 7, grid: tuiui::buffer::CellBuffer::new(80, 24), placements: vec![], images: vec![], alive: true,
        mouse: Default::default(), bells: 0, clip: None, title: None, cursor: None, bracketed_paste: false, scroll_offset: 0,
    });
    br.expect("the frame", is_frame);
    (br, s, got)
}

/// An app server that does not get round to the requests has only a few of them
/// waiting, however many the far end sends.
#[test]
fn a_busy_app_server_gets_few_requests_at_once() {
    let env = Env::empty("busy");
    let (mut br, mut s, got) = fake_apphost(&env);
    let mut w = br.stdin.take().unwrap();
    let line = serde_json::to_string(&HostReq::Scroll { app: 7, lines: 1 }).unwrap() + "\n";
    std::thread::spawn(move || while w.write_all(line.as_bytes()).is_ok() {});
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || got.for_each(|r| tx.send(r).unwrap_or(())));
    for round in 0..3 {
        let mut n = 0;
        loop {
            match rx.recv_timeout(DEADLINE).expect("a request") {
                HostReq::Scroll { .. } => n += 1,
                HostReq::ListApps => break,
                other => panic!("{other:?}"),
            }
        }
        assert!(n <= 64, "round {round}: {n} requests");
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "round {round}: it waits for the answer");
        say(&mut s, &HostEvt::AppList { apps: vec![] });
    }
}

/// The answer to a check shows how long the app server needed. The bridge then
/// leaves it alone for a multiple of that, so the other apps get their turn.
#[test]
fn after_a_slow_request_the_bridge_leaves_the_app_server_alone() {
    let env = Env::empty("pause");
    let (mut br, mut s, got) = fake_apphost(&env);
    let mut w = br.stdin.take().unwrap();
    let line = serde_json::to_string(&HostReq::Resize { app: 7, cols: 90, rows: 30 }).unwrap() + "\n";
    std::thread::spawn(move || while w.write_all(line.as_bytes()).is_ok() {});
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || got.for_each(|r| tx.send(r).unwrap_or(())));
    for round in 0..3 {
        assert!(matches!(rx.recv_timeout(DEADLINE), Ok(HostReq::Resize { .. })), "round {round}");
        assert!(matches!(rx.recv_timeout(DEADLINE), Ok(HostReq::ListApps)), "round {round}");
        std::thread::sleep(Duration::from_millis(200));
        say(&mut s, &HostEvt::AppList { apps: vec![] });
        let early = rx.recv_timeout(Duration::from_millis(500));
        assert!(early.is_err(), "round {round}: {early:?} too soon after a request that took 200 ms");
    }
}
