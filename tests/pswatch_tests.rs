//! `tuiui ps --watch --json` against the real binary: a private instance,
//! stand-in tools typed into a real shell. The daemon is killed in `Drop`.

mod common;

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Generous: CI machines stall. The product's own promise is a few seconds.
const LONG: Duration = Duration::from_secs(20);

struct Env {
    root: PathBuf,
}

impl Env {
    fn new(tag: &str) -> Env {
        use std::os::unix::fs::PermissionsExt;
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("psw{}{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["home", "tmp", "inst", "bin", "project"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
            std::fs::set_permissions(root.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let e = Env { root };
        // A tool that reads its terminal, as real ones do.
        e.script("grok", "#!/bin/sh\nwhile read -r l; do :; done\n");
        e.script("hermes", "#!/usr/bin/env python3\nimport sys\nfor l in sys.stdin: pass\n");
        // Another name around a tool.
        e.script("work", "#!/bin/sh\ngrok\n:\n");
        let out = e.cmd(&["start"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        e
    }

    fn script(&self, name: &str, text: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = self.root.join("bin").join(name);
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let path = format!("{}:{}", self.root.join("bin").display(), std::env::var("PATH").unwrap());
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        c.arg("--instance")
            .arg(self.root.join("inst"))
            .args(args)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("USER", format!("psw{}", std::process::id()))
            .env("PATH", path)
            .env_remove("TUIUI_DEBUG")
            .env_remove("CLAUDE_CONFIG_DIR")
            .stdin(Stdio::null());
        c
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.cmd(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Open a plain shell; returns its app id.
    fn shell(&self) -> String {
        self.json(&["launch", "--json", "--name", "sh1", "bash", "--norc", "-i"])["app"].to_string()
    }

    fn type_line(&self, app: &str, line: &str) {
        let out = self.cmd(&["send", app, "--enter", "--", line]).output().unwrap();
        assert!(out.status.success(), "{line}: {out:?}");
    }

    fn watch(&self) -> Stream {
        Self::read(self.cmd(&["ps", "--watch", "--json"]).stdout(Stdio::piped()).spawn().unwrap())
    }

    fn read(mut child: Child) -> Stream {
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for l in out.lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&l).expect("one JSON object per line"));
            }
        });
        Stream { child, lines }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = common::stop(&["kill"], |a| self.cmd(a).output().expect("run tuiui"));
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Stream {
    child: Child,
    lines: Receiver<Value>,
}

impl Stream {
    /// The next line for which `want` holds; others are skipped.
    fn until(&self, what: &str, want: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + LONG;
        let mut seen = Vec::new();
        while let Ok(v) = self.lines.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if want(&v) {
                return v;
            }
            seen.push(v.to_string());
        }
        panic!("no line for {what}; got\n{}", seen.join("\n"));
    }

    fn tool(&self, tool: Option<&str>, state: &str) -> Value {
        let v = self.until(&format!("{tool:?} {state}"), |v| {
            v["event"] == "app" && v["app"]["tool"].as_str() == tool && v["app"]["state"] == state
        });
        v["app"].clone()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn kill(row: &Value, signal: &str) {
    let ok = Command::new("kill").args([signal, &row["tool_pid"].to_string()]).status().unwrap().success();
    assert!(ok, "kill {signal} {row}");
}

/// An app server that is stopped, and runs again when this is dropped.
struct Silent(String);

impl Silent {
    fn new(hello: &Value) -> Silent {
        let pid = hello["server"]["pid"].to_string();
        assert!(Command::new("kill").args(["-STOP", &pid]).status().unwrap().success());
        Silent(pid)
    }
}

impl Drop for Silent {
    fn drop(&mut self) {
        let _ = Command::new("kill").args(["-CONT", &self.0]).status();
    }
}

/// A tool typed by hand into a plain shell appears, follows `Ctrl+Z` and `fg`,
/// and disappears when it is killed, in front or paused.
#[test]
fn a_tool_typed_into_a_shell_is_followed() {
    let e = Env::new("tool");
    let s = e.watch();
    let hello = s.until("hello", |_| true);
    assert_eq!(hello["event"], "hello", "the first line");
    assert_eq!(hello["instance"], e.root.join("inst").to_str().unwrap());
    assert!(hello["server"]["pid"].is_u64() && hello["server"]["started"].is_u64(), "{hello}");
    s.until("ready", |v| v["event"] == "ready");

    let app = e.shell();
    let row = s.tool(None, "unknown");
    assert_eq!(row["id"].to_string(), app);
    assert!(row["started"].is_u64(), "{row}");

    let project = e.root.join("project").canonicalize().unwrap();
    e.type_line(&app, &format!("cd '{}'", project.display()));
    e.type_line(&app, "grok");
    let first = s.tool(Some("grok"), "unknown");
    assert_eq!(first["tool_cwd"], project.to_str().unwrap(), "the tool's folder, not the shell's first one");
    assert_ne!(first["cwd"], first["tool_cwd"]);
    assert_eq!(e.json(&["ps", "--json"])["apps"][0]["tool"], "grok", "plain ps says the same");

    let out = e.cmd(&["send", &app, "--keys", "C-z"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let paused = s.tool(Some("grok"), "paused");
    assert_eq!(paused["tool_pid"], first["tool_pid"]);
    assert_eq!(paused["state_since"], 0);
    e.type_line(&app, "fg");
    let again = s.tool(Some("grok"), "unknown");
    assert_eq!((&again["tool_pid"], &again["tool_started"]), (&first["tool_pid"], &first["tool_started"]));
    kill(&again, "-KILL");
    s.tool(None, "unknown");

    // Under python, stopped by a signal from outside, killed while stopped.
    e.type_line(&app, "hermes");
    let h = s.tool(Some("hermes"), "unknown");
    kill(&h, "-STOP");
    let row = s.tool(Some("hermes"), "paused");
    assert!(row.get("args").is_none(), "{row}");
    kill(&row, "-KILL");
    s.tool(None, "unknown");

    // Inside a wrapper script with another name.
    e.type_line(&app, "work");
    s.tool(Some("grok"), "unknown");
}

/// Why saved seats were left closed: before `ready`, and a line when none of
/// them is closed any more, whether a person opened, stopped or removed it.
#[cfg(target_os = "linux")]
#[test]
fn the_stream_says_as_long_as_seats_are_kept_closed() {
    let e = Env::new("kept");
    let names = ["one", "two", "three", "four"];
    let ok = |args: &[&str]| assert!(e.cmd(args).output().unwrap().status.success(), "{args:?}");
    for n in names {
        ok(&["seat", "add", n, "--cwd", "/", "--", "sleep", "300"]);
    }
    let inst = e.root.join("inst");
    let s = e.watch();
    s.until("hello", |v| v["event"] == "hello");
    let first = s.until("the next line", |_| true);
    assert_eq!(first.to_string(), r#"{"closed":null,"event":"seats"}"#);
    s.until("ready", |v| v["event"] == "ready");

    tuiui::atstart::keep(&inst, "closed for a test", names.map(String::from).to_vec()).unwrap();
    let why = s.until("the reason", |v| v["event"] == "seats");
    assert_eq!(why["closed"], "closed for a test");
    let again = e.watch();
    assert_eq!(again.until("the reason at once", |v| v["event"] == "seats")["closed"], "closed for a test");

    let closed = || e.json(&["ps", "--json"])["seats_closed"].clone();
    ok(&["seat", "start", "one"]);
    ok(&["seat", "remove", "two"]);
    assert!(common::stop(&["seat", "stop", "three"], |a| e.cmd(a).output().unwrap()).status.success());
    assert_eq!(closed(), "closed for a test", "four is still closed");
    ok(&["seat", "start", "four"]);
    assert_eq!(closed(), Value::Null);
    let open = s.until("nothing is closed", |v| v["event"] == "seats");
    assert_eq!(open["closed"], Value::Null, "no line while one was still closed");

    // A seat that ends later was not left closed by the start.
    assert!(common::stop(&["kill-app", "one"], |a| e.cmd(a).output().unwrap()).status.success());
    ok(&["seat", "add", "five", "--cwd", "/", "--", "sleep", "300"]);
    assert_eq!(closed(), Value::Null);
}

/// Apps come and go with a line each, and the end of the app server ends the
/// stream with its own line and exit code.
#[test]
fn apps_and_the_app_server_leave_with_a_line() {
    let e = Env::new("gone");
    let app = e.shell();
    let mut s = e.watch();
    s.until("hello", |v| v["event"] == "hello");
    let row = s.until("the shell", |v| v["event"] != "seats")["app"].clone();
    assert_eq!(row["id"].to_string(), app, "listed before ready");
    s.until("ready", |v| v["event"] == "ready");

    assert!(common::stop(&["kill-app", &app], |a| e.cmd(a).output().unwrap()).status.success());
    let gone = s.until("gone", |v| v["event"] == "gone");
    assert_eq!((&gone["id"], &gone["pid"], &gone["started"]), (&row["id"], &row["pid"], &row["started"]));

    // Another desktop start does not end it; the app server's end does.
    assert!(common::stop(&["kill"], |a| e.cmd(a).output().unwrap()).status.success());
    s.until("server_gone", |v| v["event"] == "server_gone");
    assert_eq!(s.child.wait().unwrap().code(), Some(5));

    let out = e.cmd(&["ps", "--watch", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "no app server at the start: {out:?}");
    assert!(out.stdout.is_empty());
}

/// An app server that gives no answer for a while is waited for; one that stays
/// silent ends the stream with exit 1, and is not called gone.
#[test]
fn a_silent_app_server_is_waited_for_then_given_up() {
    let e = Env::new("silent");
    let mut s = e.watch();
    let hello = s.until("hello", |v| v["event"] == "hello");
    s.until("ready", |v| v["event"] == "ready");

    let silent = Silent::new(&hello);
    std::thread::sleep(Duration::from_secs(5));
    drop(silent);
    let app: u64 = e.shell().parse().unwrap();
    s.until("the shell", |v| v["event"] == "app" && v["app"]["id"] == app);

    let _silent = Silent::new(&hello);
    let end = Instant::now() + 2 * LONG;
    let code = loop {
        if let Some(status) = s.child.try_wait().unwrap() {
            break status.code();
        }
        assert!(Instant::now() < end, "still waiting for a silent app server");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(code, Some(1));
    let rest: Vec<_> = s.lines.iter().filter(|v| v["event"] != "ping").collect();
    assert!(!rest.iter().any(|v| v["event"] == "server_gone"), "{rest:?}");
}

/// A reader that stops reading holds up nobody else, and gets the present state
/// when it reads again. Its pause does not count as silence of the app server.
#[test]
fn a_reader_that_stops_holds_up_only_itself() {
    let e = Env::new("reader");
    let app = e.shell();
    // More than a pipe holds, so that the first list already blocks.
    let pad = "x".repeat(12 * 1024);
    for i in 0..8 {
        let name = format!("pad{i}");
        let out = e.cmd(&["launch", "--json", "--name", &name, "sh", "-c", "read -r l", &pad]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let mut child = e.cmd(&["ps", "--watch", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_secs(16));
    assert!(child.try_wait().unwrap().is_none(), "it waits for its reader");
    let list = e.json(&["ps", "--json"]);
    assert_eq!(list["apps"].as_array().unwrap().len(), 9, "others are served");
    assert!(common::stop(&["kill-app", &app], |a| e.cmd(a).output().unwrap()).status.success());

    // The app server is slow just as the reader is back.
    let silent = Silent::new(&serde_json::json!({ "server": { "pid": server_pid(&e) } }));
    let s = Env::read(child);
    s.until("ready", |v| v["event"] == "ready");
    std::thread::sleep(Duration::from_secs(5));
    drop(silent);
    let app: u64 = app.parse().unwrap();
    s.until("gone", |v| v["event"] == "gone" && v["id"] == app);
}

/// The app server's pid, from a watch of its own.
fn server_pid(e: &Env) -> u64 {
    e.watch().until("hello", |v| v["event"] == "hello")["server"]["pid"].as_u64().unwrap()
}

/// Looking at the list writes no line to the debug log, which is emptied when
/// it is full: a watcher that looks every second would push the rest out.
#[test]
fn looking_at_the_list_writes_no_log() {
    let e = Env::new("log");
    let app = e.shell();
    let lines = || {
        // The app server writes the line after the command has ended.
        std::thread::sleep(Duration::from_secs(1));
        let log = std::fs::read_to_string(e.root.join("home/tuiui-debug.log")).unwrap();
        log.matches("frontend detached").count()
    };
    let before = lines();
    for _ in 0..5 {
        e.json(&["ps", "--json"]);
    }
    assert_eq!(lines(), before);
    // A command that asks for an app's screen still leaves its line, as this
    // one does: it looks whether the app takes pasted text.
    e.type_line(&app, ":\n:");
    assert_eq!(lines(), before + 1);
}

#[test]
fn watch_needs_json() {
    for args in [&["ps", "--watch"][..], &["ps", "--watch", "--json", "x"]] {
        let dir = std::env::temp_dir().join(format!("psw-usage-{}", std::process::id()));
        let out = Command::new(env!("CARGO_BIN_EXE_tuiui")).arg("--instance").arg(&dir).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
    }
}
