//! Help never runs a command, a mistyped command does nothing, and every
//! command that ends an app asks first. Runs the real binary against its own
//! instance: a private root, `--instance` on every call but `service`, which
//! takes none and gets the same directory as its default. The service managers
//! are stand-ins that only note their calls.

mod common;

use common::{code, confirmed, EXIT_ASK};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tuiui::session::ClientMsg;

const BIN: &str = env!("CARGO_BIN_EXE_tuiui");

struct Env {
    root: PathBuf,
}

impl Env {
    fn new(tag: &str) -> Env {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cs{tag}{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["home", "xdg", "xdg/tuiui-it", "bin", "w"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
            std::fs::set_permissions(root.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        for name in ["systemctl", "launchctl", "loginctl"] {
            let p = root.join("bin").join(name);
            std::fs::write(&p, format!("#!/bin/sh\necho \"{name} $*\" >> '{}'\n", root.join("calls").display())).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Env { root }
    }

    fn inst(&self) -> PathBuf {
        self.root.join("xdg/tuiui-it")
    }

    fn vars(&self) -> Vec<(&'static str, String)> {
        let at = |p: &str| self.root.join(p).display().to_string();
        vec![
            ("HOME", at("home")),
            ("XDG_CONFIG_HOME", at("home/config")),
            ("XDG_DATA_HOME", at("home/data")),
            ("XDG_RUNTIME_DIR", at("xdg")),
            ("TMPDIR", at("xdg")),
            ("USER", "it".into()),
            ("TERM", "xterm-256color".into()),
            ("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", at("bin"))),
        ]
    }

    /// Ends by itself after 20 s: a command that should only have printed its
    /// help could be a server that stays.
    fn run(&self, args: &[&str]) -> Output {
        self.run_with(args, &[])
    }

    /// [`Env::run`] with other values for some variables.
    fn run_with(&self, args: &[&str], vars: &[(&str, &Path)]) -> Output {
        let mut c = Command::new(BIN);
        if args[0] != "service" {
            c.arg("--instance").arg(self.inst());
        }
        c.args(args).env_clear().envs(self.vars()).current_dir(self.root.join("w"));
        c.envs(vars.iter().copied());
        let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("run tuiui");
        let end = Instant::now() + Duration::from_secs(20);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > end {
                let _ = child.kill();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        child.wait_with_output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "{args:?}: {}", show(&o));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// The processes behind the desktop's control socket and the app server's.
    fn servers(&self) -> [Option<i32>; 2] {
        ["daemon-ctl.sock", "apphost.sock"].map(|sock| {
            let s = std::os::unix::net::UnixStream::connect(self.inst().join(sock)).ok()?;
            tuiui::peercred::peer_pid(&s)
        })
    }

    /// `"Shutdown"` as an old copy or another program sends it, without asking.
    /// Returns once the other side has read it and hung up, or after a second.
    fn raw_stop(&self, sock: &str) {
        let mut s = std::os::unix::net::UnixStream::connect(self.inst().join(sock)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        s.write_all(b"\"Shutdown\"\n").unwrap();
        let _ = s.shutdown(std::net::Shutdown::Write);
        let _ = s.read_to_end(&mut Vec::new());
    }

    /// Write `text` as the note that says a stop was confirmed.
    fn note(&self, text: &str) {
        std::fs::write(self.inst().join("stop-confirmed"), text).unwrap();
    }

    fn launch(&self, name: &str) -> u64 {
        let v: Value = serde_json::from_str(&self.ok(&["launch", "--json", "--name", name, "sleep", "300"])).unwrap();
        // The desktop writes the name down just after the start.
        self.until("the app has no name", || self.live().iter().any(|(n, _)| n == name));
        v["app"].as_u64().unwrap()
    }

    /// The running apps: name and pid. Empty as well when no app server answers.
    fn live(&self) -> Vec<(String, u64)> {
        let o = self.run(&["ps", "--json"]);
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
        let rows = v["apps"].as_array().cloned().unwrap_or_default();
        rows.iter()
            .filter(|a| a["alive"] == true)
            .map(|a| (a["launch_name"].as_str().unwrap().to_string(), a["pid"].as_u64().unwrap()))
            .collect()
    }

    /// `args` is refused with the question, and nothing changes.
    fn refused(&self, args: &[&str]) -> Output {
        let before = self.live();
        let o = self.run(args);
        assert_eq!(o.status.code(), Some(EXIT_ASK), "{args:?}: {}", show(&o));
        assert!(show(&o).contains("nothing was stopped") || args.contains(&"--json"), "{args:?}: {}", show(&o));
        assert_eq!(self.live(), before, "{args:?}");
        o
    }

    fn confirm(&self, args: &[&str], refusal: &Output) -> Output {
        let all = confirmed(args, &code(refusal).expect("a code"));
        self.run(&all.iter().map(String::as_str).collect::<Vec<_>>())
    }

    fn until(&self, what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(15);
        while !done() {
            assert!(Instant::now() < end, "{what}\n{}", self.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("home/tuiui-debug.log")).unwrap_or_default()
    }

    /// Run `args` in a terminal, type `keys` once it has asked, and give the
    /// exit code and what it showed.
    fn in_a_terminal(&self, args: &[&str], keys: &str) -> (u32, String) {
        let pty = native_pty_system().openpty(PtySize { rows: 40, cols: 160, pixel_width: 0, pixel_height: 0 }).unwrap();
        let mut c = CommandBuilder::new(BIN);
        c.env_clear();
        self.vars().into_iter().for_each(|(k, v)| c.env(k, v));
        c.arg("--instance");
        c.arg(self.inst());
        c.args(args);
        let mut out = pty.master.try_clone_reader().unwrap();
        let mut keyboard = pty.master.take_writer().unwrap();
        let mut child = pty.slave.spawn_command(c).unwrap();
        drop(pty.slave);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = out.read(&mut buf) {
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
            }
        });
        let mut shown = String::new();
        while !shown.contains("[y/N]") {
            shown += &rx.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("it did not ask: {shown}"));
        }
        keyboard.write_all(keys.as_bytes()).unwrap();
        let code = child.wait().unwrap().exit_code();
        while let Ok(more) = rx.recv_timeout(Duration::from_millis(300)) {
            shown += &more;
        }
        (code, shown)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let servers = self.servers();
        let _ = common::stop(&["kill"], |a| self.run(a));
        std::thread::sleep(Duration::from_millis(300));
        // A guard that refuses too much must not leave them behind.
        for pid in servers.into_iter().flatten().filter(|p| ours(*p, &self.inst())) {
            // SAFETY: a plain signal to a process that names our own instance.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Whether `pid` still is a server of the instance `inst`.
fn ours(pid: i32, inst: &Path) -> bool {
    tuiui::procs::argv(pid as u32).iter().any(|a| Path::new(a) == inst)
}

fn show(o: &Output) -> String {
    format!("{:?}\n{}{}", o.status.code(), String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

/// Every command there is. The test below fails when `--help` names another.
const COMMANDS: &[&str] = &[
    "open", "attach", "start", "ps", "launch", "send", "text", "capture", "wait", "view", "restart", "kill-app", "kill", "reload",
    "seat", "store", "service", "places", "tile", "theme", "msg", "version",
];

/// Run each of `lines` with an app running, and collect every one that did not
/// exit with `code` or that changed what runs.
fn each_leaves_the_app(tag: &str, lines: &[Vec<&str>], code: i32, says: &str) {
    let e = Env::new(tag);
    e.ok(&["start"]);
    e.ok(&["seat", "add", "keep", "--cwd", "/", "--", "sleep", "300"]);
    e.ok(&["seat", "start", "keep"]);
    // A reload replaces the first server.
    let mut before = (e.live(), e.servers());
    assert!(before.0.len() == 1 && before.1.iter().all(Option::is_some), "{before:?}");
    let mut faults = Vec::new();
    for line in lines {
        let o = e.run(line);
        if o.status.code() != Some(code) || !show(&o).contains(says) {
            faults.push(format!("{line:?} gave {}", show(&o)));
        }
        // An app server that was told to end may need a moment for it.
        if matches!(line[0], "kill" | "kill-app" | "reload" | "restart" | "seat" | "service") {
            std::thread::sleep(Duration::from_millis(150));
        }
        let now = (e.live(), e.servers());
        if now != before {
            faults.push(format!("{line:?} CHANGED WHAT RUNS: {before:?} -> {now:?}"));
            e.run(&["start"]);
            e.run(&["seat", "start", "keep"]);
            before = (e.live(), e.servers());
        }
    }
    let seats: Value = serde_json::from_str(&e.ok(&["seat", "list", "--json"])).unwrap();
    assert!(faults.is_empty(), "{} faults in {} command lines:\n{}", faults.len(), lines.len(), faults.join("\n"));
    assert_eq!((seats.as_array().unwrap().len(), &seats[0]["enabled"]), (1, &Value::Bool(true)), "{seats}");
    let calls = std::fs::read_to_string(e.root.join("calls")).unwrap_or_default();
    assert!(!calls.lines().any(|c| c.contains("enable") || c.contains("load") || c.contains("boot")), "{calls}");
}

#[test]
fn help_never_runs_a_command() {
    let mut lines: Vec<Vec<&str>> = Vec::new();
    for c in COMMANDS.iter().chain(&["--daemon", "--apphost"]) {
        lines.extend([vec![*c, "--help"], vec![*c, "-h"]]);
    }
    for line in [
        "kill-app keep --help", "kill-app all -h", "restart keep --help", "seat stop --help", "seat stop keep --help",
        "seat stop --all -h", "seat remove keep --help", "seat start keep -h", "seat list --help", "seat add x --help",
        "store list --help", "store install --help", "service install --help", "service uninstall --help", "service status -h",
        "send keep --help", "view keep --help", "launch --name x --help",
    ] {
        lines.push(line.split(' ').collect());
    }
    each_leaves_the_app("h", &lines, 0, "usage: tuiui");
}

#[test]
fn a_mistyped_command_does_nothing() {
    let mut lines: Vec<Vec<&str>> = Vec::new();
    for c in COMMANDS.iter().chain(&["--daemon", "--apphost"]) {
        lines.push(vec![*c, "--no-such-flag"]);
    }
    for line in [
        "kill now", "kill all", "kill --instance", "kill --confirm", "kill --force", "kill -y", "reload now", "tile now", "start now",
        "open now", "attach now", "ps now", "places now", "version now", "theme dark now", "msg \"TileAll\" now", "text keep now",
        "capture keep now", "kill-app keep now", "kill-app keep --force", "kill-app --confirm", "restart keep now", "seat stop keep now",
        "seat stop keep --force", "seat stop --confirm", "seat list now", "seat remove keep now", "seat start keep now", "store list now",
        "service now", "service status now", "service install now", "service uninstall now", "service uninstall --force",
        "msg \"Shutdown\"", "msg \"ConfirmCloseYes\"", "--daemon now", "--apphost now", "no-such-command",
    ] {
        lines.push(line.split(' ').collect());
    }
    each_leaves_the_app("m", &lines, 2, "tuiui");
}

/// `tuiui tmux` answers `--help` and a wrong flag as tmux does, with its usage
/// and exit code 1, and stops nothing.
#[test]
fn the_tmux_command_line_stops_nothing() {
    let lines: Vec<Vec<&str>> = ["--help", "-h", "--no-such-flag", "-Z"].iter().map(|a| vec!["tmux", *a]).collect();
    each_leaves_the_app("t", &lines, 1, "usage: tmux");
    each_leaves_the_app("u", &[vec!["tmux", "kill-server"], vec!["tmux", "kill-session"]], 1, "is not built yet");
}

#[test]
fn the_help_names_every_command() {
    let e = Env::new("l");
    let text = e.ok(&["--help"]);
    let named: Vec<&str> = text.lines().filter(|l| l.starts_with("  ")).filter_map(|l| l.split_whitespace().next()).collect();
    // `tmux` has a test of its own below: what follows it is a tmux command line.
    let ours: Vec<&str> = named.iter().copied().filter(|c| *c != "tmux").collect();
    assert_eq!(ours, COMMANDS, "a new command belongs into the lists of these tests too");
    assert_eq!(named.len(), COMMANDS.len() + 1, "{named:?}");
}

#[test]
fn kill_asks_and_the_code_is_only_for_that_list() {
    let e = Env::new("k");
    e.ok(&["start"]);
    e.launch("one");
    e.launch("two");
    let o = e.refused(&["kill"]);
    let text = show(&o);
    for want in ["2 running sessions", "  one  ", "  two  ", "run exactly:", " kill --confirm "] {
        assert!(text.contains(want), "{want:?} is missing: {text}");
    }
    assert!(o.stdout.is_empty(), "{text}");

    let json: Value = serde_json::from_slice(&e.refused(&["kill", "--json"]).stdout).unwrap();
    assert_eq!((&json["stopped"], &json["reason"], &json["app_server"]), (&false.into(), &"confirm".into(), &true.into()), "{json}");
    assert_eq!(json["sessions"].as_array().unwrap().len(), 2, "{json}");
    assert_eq!(json["confirm"], code(&o).unwrap(), "the same list has the same code");

    // One more session: whoever has the old code never saw it.
    e.launch("three");
    let before = e.live();
    let late = e.confirm(&["kill"], &o);
    assert_eq!(late.status.code(), Some(EXIT_ASK), "{}", show(&late));
    assert!(show(&late).contains("nothing was stopped") && show(&late).contains("  three  "), "{}", show(&late));
    assert_eq!(e.live(), before);
    assert_eq!(e.run(&["kill-app", "--confirm", &code(&late).unwrap(), "one"]).status.code(), Some(EXIT_ASK), "a code of another command");
    assert_eq!(e.live(), before);
    assert!(!e.log().contains("stop: "), "a refusal is no stop: {}", e.log());

    let done = e.confirm(&["kill"], &late);
    assert!(done.status.success(), "{}", show(&done));
    e.until("the app server did not end", || e.live().is_empty());
    let log = e.log();
    let line = log.lines().find(|l| l.contains("stop: ")).unwrap_or_else(|| panic!("no line about the stop: {log}"));
    for want in ["`tuiui kill` by pid ", "confirmed by its code", ":one ", ":three"] {
        assert!(line.contains(want), "{want:?} is missing: {line}");
    }
    let o = e.run(&["kill"]);
    assert!(o.status.success(), "nothing runs, nothing to ask: {}", show(&o));
}

/// The case it was made for: an agent in a session runs `tuiui kill`. It has a
/// terminal, but nobody sits at it, and its own session is on the list.
#[test]
fn a_kill_from_inside_a_session_is_refused_and_says_so() {
    let e = Env::new("i");
    e.ok(&["start"]);
    e.launch("other");
    // It waits for `go`, until the app has its name.
    let script = format!("until [ -e go ]; do sleep 0.05; done; '{BIN}' --instance '{}' kill 2>out; echo code=$? >>out; '{BIN}' --instance '{0}' kill; echo code=$?; exec sleep 300", e.inst().display());
    let cwd = e.root.join("w").display().to_string();
    e.ok(&["launch", "--name", "agent", "--cwd", &cwd, "sh", "-c", &script]);
    e.until("the app has no name", || e.live().iter().any(|(n, _)| n == "agent"));
    std::fs::write(e.root.join("w/go"), "").unwrap();
    let out = || std::fs::read_to_string(e.root.join("w/out")).unwrap_or_default();
    e.until("the command did not end", || out().contains("code="));
    let text = out();
    assert!(text.contains(&format!("code={EXIT_ASK}")), "{text}");
    let own: Vec<&str> = text.lines().filter(|l| l.contains("THIS COMMAND RUNS INSIDE IT")).collect();
    assert!(own.len() == 1 && own[0].contains("  agent  "), "{text}");
    assert!(text.contains("Your own session is one of them"), "{text}");
    e.until("in the terminal it waits for an answer", || e.ok(&["capture", "agent"]).contains(&format!("code={EXIT_ASK}")));
    assert_eq!(e.live().len(), 2);
}

#[test]
fn kill_app_restart_and_seat_stop_ask_too() {
    let e = Env::new("a");
    e.ok(&["start"]);
    e.ok(&["seat", "add", "seat", "--cwd", "/", "--", "sleep", "300"]);
    e.ok(&["seat", "start", "seat"]);
    e.launch("plain");
    let enabled = || serde_json::from_str::<Value>(&e.ok(&["seat", "list", "--json"])).unwrap()[0]["enabled"] == true;
    let has = |name: &str| e.live().iter().any(|(n, _)| n == name);

    let o = e.refused(&["kill-app", "plain"]);
    assert!(show(&o).contains("  plain  ") && !show(&o).contains("  seat  "), "{}", show(&o));
    assert!(e.confirm(&["kill-app", "plain"], &o).status.success());
    e.until("the app did not end", || !has("plain"));

    let o = e.refused(&["restart", "seat", "--", "sleep", "301"]);
    let old = e.live();
    let again = e.confirm(&["restart", "seat", "--", "sleep", "301"], &o);
    assert!(again.status.success(), "{}", show(&again));
    assert!(has("seat") && e.live() != old, "a new process in the same window: {:?}", e.live());

    e.refused(&["kill-app", "seat"]);
    assert!(enabled(), "a refused kill-app switched the seat off");
    e.refused(&["seat", "stop", "--all"]);
    let o = e.refused(&["seat", "stop", "seat"]);
    assert!(enabled(), "a refused stop switched the seat off");
    // As the scripts do it.
    let json: Value = serde_json::from_slice(&e.refused(&["seat", "stop", "seat", "--json"]).stdout).unwrap();
    assert_eq!(json["confirm"], code(&o).unwrap());
    let done = e.run(&["seat", "stop", "--confirm", json["confirm"].as_str().unwrap(), "seat"]);
    assert!(done.status.success(), "{}", show(&done));
    e.until("the seat did not end", || !has("seat"));
    assert!(!enabled());
    let o = e.run(&["seat", "stop", "seat"]);
    assert!(o.status.success(), "it is stopped already, nothing to ask: {}", show(&o));
    assert_eq!(e.log().lines().filter(|l| l.contains("stop: `tuiui ")).count(), 3, "{}", e.log());
}

/// An app server that takes connections and says nothing has sessions, as far
/// as anybody knows.
#[test]
fn a_silent_app_server_is_not_taken_for_an_empty_one() {
    let e = Env::new("q");
    let server = std::os::unix::net::UnixListener::bind(e.inst().join("apphost.sock")).unwrap();
    let heard = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let ears = heard.clone();
    std::thread::spawn(move || {
        for mut c in server.incoming().map_while(Result::ok) {
            let ears = ears.clone();
            std::thread::spawn(move || {
                let mut buf = [0; 512];
                while let Ok(n) = std::io::Read::read(&mut c, &mut buf) {
                    if n == 0 {
                        break;
                    }
                    ears.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
        }
    });
    let t = Instant::now();
    let o = e.run(&["kill"]);
    assert_eq!(o.status.code(), Some(EXIT_ASK), "{}", show(&o));
    assert!(show(&o).contains("EVERY session in it") && show(&o).contains("cannot be listed"), "{}", show(&o));
    assert!(t.elapsed() < Duration::from_secs(8), "it took {:?}", t.elapsed());
    assert!(!String::from_utf8_lossy(&heard.lock().unwrap()).contains("Shutdown"), "asked to stop before the yes");
    // The same server, so the same code: the confirmed stop reaches it. It is
    // this test, which does not end, and `kill` says so.
    let o = e.confirm(&["kill"], &o);
    assert!(String::from_utf8_lossy(&heard.lock().unwrap()).contains("Shutdown"), "the confirmed kill never reached it");
    assert_eq!(o.status.code(), Some(1), "{}", show(&o));
    assert!(show(&o).contains(&std::process::id().to_string()), "{}", show(&o));
}

/// A copy from before the question, or any other program: it sends the stop,
/// but nobody has confirmed it.
#[test]
fn a_stop_that_nobody_confirmed_ends_nothing() {
    let e = Env::new("u");
    e.ok(&["start"]);
    e.launch("one");
    let before = (e.live(), e.servers());
    let me = format!("pid {} (", std::process::id());
    let mut faults = Vec::new();
    for (n, sock) in ["daemon-ctl.sock", "daemon.sock", "apphost.sock"].iter().enumerate() {
        e.raw_stop(sock);
        std::thread::sleep(Duration::from_millis(700));
        let now = (e.live(), e.servers());
        if now != before {
            faults.push(format!("{sock} CHANGED WHAT RUNS: {before:?} -> {now:?}"));
            break;
        }
        // The main socket opens the dialog, as for `Ctrl+Q`: nothing to log.
        let said = e.log().lines().filter(|l| l.contains("without a confirmation") && l.contains(&me)).count();
        if said != [1, 1, 2][n] {
            faults.push(format!("{sock}: {said} lines name the sender: {}", e.log()));
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

/// The note names the processes it is for, and is good for a minute.
#[test]
fn only_a_fresh_note_for_this_very_process_counts() {
    let e = Env::new("n");
    e.ok(&["start"]);
    e.launch("one");
    let before = (e.live(), e.servers());
    let run = |i: usize| {
        let pid = before.1[i].unwrap() as u32;
        (pid, tuiui::procs::proc(pid).unwrap().started)
    };
    let (d, a) = (run(0), run(1));
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let text = |time: u64, of: &[(u32, u64)]| {
        let of: Vec<Value> = of.iter().map(|(pid, started)| serde_json::json!({"pid": pid, "started": started})).collect();
        serde_json::json!({"time": time, "processes": of}).to_string()
    };
    let good = text(now(), &[d, a]);
    for (why, note) in [
        ("another process", text(now(), &[(std::process::id(), 1)])),
        ("the pid of today, the start of another", text(now(), &[(d.0, d.1 + 1), (a.0, a.1 + 1)])),
        ("too old", text(now() - 61, &[d, a])),
        ("from tomorrow", text(now() + 86_400, &[d, a])),
        ("half written", good[..good.len() - 3].to_string()),
        ("empty", String::new()),
    ] {
        e.note(&note);
        e.raw_stop("daemon-ctl.sock");
        e.raw_stop("apphost.sock");
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!((e.live(), e.servers()), before, "{why}");
    }
    e.note(&text(now(), &[d, a]));
    e.raw_stop("daemon-ctl.sock");
    e.until("the confirmed stop did not end them", || e.servers() == [None, None]);
}

/// The stop is there before the desktop has its app server.
#[test]
fn a_stop_during_the_start_needs_a_confirmation_too() {
    let e = Env::new("b");
    // It takes the connection and says nothing, so the start has to wait.
    let silent = std::os::unix::net::UnixListener::bind(e.inst().join("apphost.sock")).unwrap();
    std::thread::scope(|s| {
        let start = s.spawn(|| e.run(&["start"]));
        e.until("no desktop process", || e.servers()[0].is_some());
        let daemon = e.servers()[0];
        e.raw_stop("daemon-ctl.sock");
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(e.servers()[0], daemon, "it was stopped while starting");
        let _ = start.join();
    });
    drop(silent);
}

#[test]
fn a_confirmed_kill_is_done_when_it_returns() {
    let e = Env::new("r");
    e.ok(&["start"]);
    e.launch("one");
    let o = e.refused(&["kill"]);
    assert!(!e.inst().join("stop-confirmed").exists(), "a question writes no note");

    // The question was about that desktop process, too.
    e.ok(&["reload"]);
    let before = (e.live(), e.servers());
    let late = e.confirm(&["kill"], &o);
    assert_eq!(late.status.code(), Some(EXIT_ASK), "another desktop process: {}", show(&late));
    assert_eq!((e.live(), e.servers()), before);

    let done = e.confirm(&["kill", "--json"], &late);
    assert_eq!(String::from_utf8_lossy(&done.stdout).trim(), "{\"stopped\":true}", "{}", show(&done));
    let left: Vec<i32> = before.1.into_iter().flatten().filter(|p| ours(*p, &e.inst())).collect();
    assert!(left.is_empty(), "it said stopped, but {left:?} still run");
    let mode = std::fs::metadata(e.inst().join("stop-confirmed")).expect("no note").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// The process that opened the socket is gone and its child serves on, so the
/// system names one that nobody can look up. Without a note for it the server
/// refuses the stop.
#[cfg(target_os = "linux")]
#[test]
fn kill_does_not_say_stopped_while_a_server_it_cannot_name_answers() {
    let e = Env::new("nn");
    let sock = e.inst().join("apphost.sock");
    let serve = "import os, socket, sys
s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen(16)
pid = os.fork()
if pid:
    print(pid, flush=True); os._exit(0)
os.close(1); os.close(2)
while True:
    c, _ = s.accept(); c.settimeout(0.2)
    try:
        while c.recv(4096): pass
    except OSError: pass
    c.close()";
    let o = Command::new("python3").args(["-c", serve]).arg(&sock).output().expect("python3");
    let server: i32 = String::from_utf8_lossy(&o.stdout).trim().parse().expect("its pid");
    let asked = e.refused(&["kill"]);
    let text = e.confirm(&["kill"], &asked);
    let json = e.confirm(&["kill", "--json"], &asked);
    // SAFETY: the child that this test started, still running or not yet reused.
    unsafe { libc::kill(server, libc::SIGKILL) };
    let said = String::from_utf8_lossy(&text.stderr);
    assert!(text.status.code() == Some(1) && said.contains("the app server still answers"), "{}", show(&text));
    let v: Value = serde_json::from_slice(&json.stdout).expect("json");
    assert!(json.status.code() == Some(1) && v["stopped"] == false && v["answering"] == serde_json::json!(["the app server"]), "{}", show(&json));
}

/// Whether these tests run inside a tuiui app: then nobody is asked `[y/N]`.
fn inside_tuiui() -> bool {
    let mut at = tuiui::procs::proc(std::process::id());
    while let Some(p) = at {
        if tuiui::procs::argv(p.pid).get(1).is_some_and(|a| a == "--apphost") {
            return true;
        }
        at = tuiui::procs::proc(p.ppid);
    }
    false
}

#[test]
fn a_person_in_a_terminal_is_asked_and_enter_keeps_everything() {
    if inside_tuiui() {
        eprintln!("not tested: this runs inside a tuiui app");
        return;
    }
    let e = Env::new("t");
    e.ok(&["start"]);
    e.launch("one");
    let before = e.live();
    for keys in ["\n", "n\n", "\u{4}"] {
        let (code, shown) = e.in_a_terminal(&["kill"], keys);
        assert_eq!(code, EXIT_ASK as u32, "{keys:?}: {shown}");
        assert!(shown.contains("  one  ") && shown.contains("nothing was stopped"), "{keys:?}: {shown}");
        assert_eq!(e.live(), before, "{keys:?}");
    }
    let (code, shown) = e.in_a_terminal(&["kill"], "y\n");
    assert_eq!(code, 0, "{shown}");
    e.until("the app server did not end", || e.live().is_empty());
    assert!(e.log().contains("confirmed by a person in a terminal"), "{}", e.log());
}

/// launchd ends the app server with its agent.
#[cfg(target_os = "macos")]
#[test]
fn removing_the_service_asks_first() {
    let e = Env::new("s");
    e.ok(&["start"]);
    e.launch("one");
    let agents = e.root.join("home/Library/LaunchAgents");
    std::fs::create_dir_all(&agents).unwrap();
    let plist = agents.join("co.uk.janlabs.tuiui-apphost.plist");
    std::fs::write(&plist, "").unwrap();
    for what in ["uninstall", "install"] {
        let o = e.refused(&["service", what]);
        assert!(show(&o).contains(&format!("tuiui service {what} --confirm ")) || show(&o).contains(&format!(" service {what} --confirm ")), "{}", show(&o));
    }
    assert!(plist.exists());
    assert!(!e.root.join("calls").exists(), "launchctl was called");
}

/// While the question is open or another command holds the seats, a seat can
/// come up again as another process. Nobody was asked about that one.
#[test]
fn seat_stop_ends_only_what_was_confirmed() {
    let e = Env::new("sc");
    e.ok(&["start"]);
    e.ok(&["seat", "add", "seat", "--cwd", "/", "--", "sleep", "300"]);
    e.ok(&["seat", "start", "seat"]);
    let (stop, restart) = (["seat", "stop", "seat"], ["restart", "seat", "--", "sleep", "301"]);
    let (yes, again) = (e.refused(&stop), e.refused(&restart));
    let old = e.live();
    let held = std::fs::File::open(e.root.join("home/config/tuiui/seats.lock")).unwrap();
    held.lock().unwrap();
    let o = std::thread::scope(|s| {
        let stopping = s.spawn(|| e.confirm(&stop, &yes));
        e.until("the stop was not confirmed", || e.log().contains("stop: `tuiui seat stop`"));
        assert!(e.confirm(&restart, &again).status.success());
        held.unlock().unwrap();
        stopping.join().unwrap()
    });
    assert_eq!(o.status.code(), Some(EXIT_ASK), "{}", show(&o));
    let now = e.live();
    assert!(now.len() == 1 && now != old, "the new process stays: {old:?} -> {now:?}");
    let seats: Value = serde_json::from_str(&e.ok(&["seat", "list", "--json"])).unwrap();
    assert_eq!(seats[0]["enabled"], true, "nothing was stopped, so nothing is switched off: {seats}");
}

/// Nothing ends when the list cannot be had, but the seat is switched off: it
/// must not open again later, after somebody has asked for its end.
#[test]
fn seat_stop_switches_the_seat_off_also_when_the_app_server_is_silent() {
    let e = Env::new("o");
    e.ok(&["seat", "add", "seat", "--cwd", "/", "--", "sleep", "300"]);
    let server = std::os::unix::net::UnixListener::bind(e.inst().join("apphost.sock")).unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        server.incoming().for_each(|c| held.push(c));
    });
    let o = e.run(&["seat", "stop", "seat"]);
    assert_eq!(o.status.code(), Some(1), "{}", show(&o));
    assert!(show(&o).contains("off"), "it says what it did: {}", show(&o));
    let file = std::fs::read_to_string(e.root.join("home/config/tuiui/seats.toml")).unwrap();
    assert!(file.contains("enabled = false"), "{file}");
}

/// `"stopped": true` is a fact, not a request that was sent.
#[test]
fn kill_app_says_stopped_once_the_app_is_gone() {
    let e = Env::new("g");
    e.ok(&["start"]);
    // It takes no notice of the first signal.
    e.ok(&["launch", "--name", "slow", "sh", "-c", "trap '' HUP; while :; do sleep 0.2; done"]);
    e.until("the app has no name", || e.live().iter().any(|(n, _)| n == "slow"));
    let pid = e.live()[0].1 as u32;
    let o = e.refused(&["kill-app", "slow"]);
    let o = e.confirm(&["kill-app", "slow", "--json"], &o);
    let there = tuiui::procs::proc(pid).is_some_and(|p| !p.zombie);
    assert!(o.status.success() && show(&o).contains("\"stopped\":true"), "{}", show(&o));
    assert!(!there, "it said stopped, and pid {pid} still ran");
}

/// Between the yes and the restart the app may have become another process.
#[test]
fn restart_ends_only_the_process_that_was_confirmed() {
    use tuiui::apphost::proto::{recv, send, AppListEntry, HostEvt, HostReq, PROTO_VERSION};
    let e = Env::new("p");
    let server = std::os::unix::net::UnixListener::bind(e.inst().join("apphost.sock")).unwrap();
    // Two connections ask and two confirm; from the fifth on, the one that
    // would restart it, the app is another process.
    let (me, parent) = (std::process::id(), tuiui::procs::proc(std::process::id()).unwrap().ppid);
    let restarted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = restarted.clone();
    std::thread::spawn(move || {
        for (n, c) in server.incoming().map_while(Result::ok).enumerate() {
            let (seen, pid) = (seen.clone(), if n < 4 { me } else { parent });
            std::thread::spawn(move || {
                let mut w = c.try_clone().unwrap();
                let mut r = std::io::BufReader::new(c);
                let _ = send(&mut w, &HostEvt::Roster { apps: vec![], proto: PROTO_VERSION, build: None });
                while let Ok(Some(req)) = recv::<HostReq, _>(&mut r) {
                    let answer = match req {
                        HostReq::ListApps => HostEvt::AppList {
                            apps: vec![AppListEntry {
                                app: 1,
                                cmd: "sleep".into(),
                                args: vec![],
                                pid: Some(pid),
                                cols: 80,
                                rows: 24,
                                age_secs: 1,
                                alive: true,
                                meta: vec![],
                                title: None,
                                cwd: None,
                            }],
                        },
                        HostReq::Respawn { req_id, app, .. } => {
                            seen.store(true, std::sync::atomic::Ordering::SeqCst);
                            HostEvt::Respawned { req_id, app, pid: Some(pid) }
                        }
                        _ => continue,
                    };
                    let _ = send(&mut w, &answer);
                }
            });
        }
    });
    let o = e.run(&["restart", "1"]);
    assert_eq!(o.status.code(), Some(EXIT_ASK), "{}", show(&o));
    let o = e.confirm(&["restart", "1"], &o);
    assert!(!restarted.load(std::sync::atomic::Ordering::SeqCst), "it restarted a process nobody was asked about: {}", show(&o));
    assert_eq!(o.status.code(), Some(EXIT_ASK), "{}", show(&o));
}

/// The service may have been installed from a shell with another runtime
/// folder. Its app server is the one that ends, so its sessions are listed.
#[test]
fn removing_the_service_asks_about_the_app_server_it_runs() {
    let e = Env::new("v");
    e.ok(&["start"]);
    e.launch("one");
    let elsewhere = e.root.join("other");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
    let vars = [("XDG_RUNTIME_DIR", elsewhere.as_path()), ("TMPDIR", elsewhere.as_path())];
    let env: Vec<(String, String)> =
        e.vars().into_iter().filter(|(k, _)| ["USER", "XDG_RUNTIME_DIR"].contains(k)).map(|(k, v)| (k.to_string(), v)).collect();
    let mac = cfg!(target_os = "macos");
    let (file, text) = if mac {
        ("home/Library/LaunchAgents/co.uk.janlabs.tuiui-apphost.plist", tuiui::service::launchd_plist("co.uk.janlabs.tuiui-apphost", BIN, &env))
    } else {
        ("home/config/systemd/user/tuiui-apphost.service", tuiui::service::systemd_unit(BIN, &env))
    };
    let file = e.root.join(file);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, text).unwrap();
    // Which process the unit runs, as systemd says it.
    let says = |pid: u32| {
        let p = e.root.join("bin/systemctl");
        let text = format!("#!/bin/sh\necho \"systemctl $*\" >> '{}'\ncase \"$*\" in *MainPID*) echo MainPID={pid};; esac\n", e.root.join("calls").display());
        std::fs::write(p, text).unwrap();
    };
    let calls = || std::fs::read_to_string(e.root.join("calls")).unwrap_or_default();
    let ended = || calls().contains("disable") || calls().contains("bootout");
    says(e.servers()[1].unwrap() as u32);
    let o = e.run_with(&["service", "uninstall"], &vars);
    assert_eq!(o.status.code(), Some(EXIT_ASK), "{}", show(&o));
    assert!(show(&o).contains("  one  ") && show(&o).contains(&e.inst().display().to_string()), "{}", show(&o));
    assert!(!ended() && file.exists(), "{}", calls());
    if !mac {
        // It runs something that is no app server this command can reach.
        says(std::process::id());
        let o = e.run_with(&["service", "uninstall"], &vars);
        assert_eq!(o.status.code(), Some(EXIT_ASK), "{}", show(&o));
        assert!(show(&o).contains("cannot be listed"), "{}", show(&o));
        assert!(!ended() && file.exists(), "{}", calls());
        // Nothing runs, so nothing would end.
        says(0);
    }
    let all = if mac { confirmed(&["service", "uninstall"], &code(&o).unwrap()) } else { vec!["service".into(), "uninstall".into()] };
    let o = e.run_with(&all.iter().map(String::as_str).collect::<Vec<_>>(), &vars);
    assert!(o.status.success() && ended() && !file.exists(), "{}\n{}", show(&o), calls());
}

/// An attached desktop without a terminal. It keeps the newest flags.
struct Desktop {
    s: std::os::unix::net::UnixStream,
    asks: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Desktop {
    fn attach(e: &Env) -> Desktop {
        let s = std::os::unix::net::UnixStream::connect(e.inst().join("daemon.sock")).unwrap();
        let (frames, asks) = (std::io::BufReader::new(s.try_clone().unwrap()), std::sync::Arc::<std::sync::atomic::AtomicBool>::default());
        let seen = asks.clone();
        std::thread::spawn(move || {
            for line in std::io::BufRead::split(frames, b'\n').map_while(Result::ok) {
                let f: tuiui::protocol::FrameMsg = serde_json::from_slice(&line).expect("a frame");
                seen.store(f.flags.confirm_close_nav, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let mut d = Desktop { s, asks };
        d.send(&[ClientMsg::Resize { w: 120, h: 40 }]);
        d
    }

    fn send(&mut self, msgs: &[ClientMsg]) {
        for m in msgs {
            tuiui::apphost::proto::send(&mut self.s, m).unwrap();
        }
    }

    fn dialog(&self, e: &Env, open: bool) {
        e.until(if open { "no dialog" } else { "the dialog stays" }, || self.asks.load(std::sync::atomic::Ordering::SeqCst) == open);
    }
}

/// The dialog has "Cancel" selected. The other button ends everything, and an
/// app server that asks for the note finds one.
#[test]
fn the_shut_down_dialog_ends_the_desktop_and_the_app_server() {
    let e = Env::new("w");
    e.ok(&["start"]);
    e.launch("one");
    let before = (e.live(), e.servers());
    let mut d = Desktop::attach(&e);
    d.send(&[ClientMsg::AskShutdown]);
    d.dialog(&e, true);
    d.send(&[ClientMsg::ConfirmCloseYes]);
    d.dialog(&e, false);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!((e.live(), e.servers()), before, "Enter alone keeps everything");
    d.send(&[ClientMsg::AskShutdown]);
    d.dialog(&e, true);
    d.send(&[ClientMsg::Key(b"\t".to_vec()), ClientMsg::ConfirmCloseYes]);
    e.until("the confirmed dialog did not end them", || !before.1.into_iter().flatten().any(|p| ours(p, &e.inst())));
    e.until("the app stays", || tuiui::procs::proc(before.0[0].1 as u32).is_none_or(|p| p.zombie));
    assert!(!e.log().contains("without a confirmation"), "{}", e.log());
}

/// Settings show the row only for an app server of another build. This one is
/// the test itself, and it decides about a stop as the real one does.
#[test]
fn restarting_the_app_server_from_settings_reaches_it_with_a_note() {
    use tuiui::apphost::proto::{recv, send, HostEvt, HostReq, RosterEntry};
    let e = Env::new("x");
    let sock = e.inst().join("apphost.sock");
    let server = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    // What it found at each stop: a note for this process, or none.
    let stops = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (heard, inst) = (stops.clone(), e.inst());
    std::thread::spawn(move || {
        for c in server.incoming().map_while(Result::ok) {
            let (heard, inst) = (heard.clone(), inst.clone());
            std::thread::spawn(move || {
                let mut w = c.try_clone().unwrap();
                let mut r = std::io::BufReader::new(c);
                let apps = vec![RosterEntry { app: 1, meta: vec![], pid: Some(std::process::id()) }];
                let _ = send(&mut w, &HostEvt::Roster { apps, proto: 11, build: Some("0.0.0-old".into()) });
                while let Ok(Some(req)) = recv::<HostReq, _>(&mut r) {
                    match req {
                        HostReq::ReplaceIfIdle { req_id } => {
                            let _ = send(&mut w, &HostEvt::ReplaceResult { req_id, replaced: false, reason: Some("running app".into()) });
                        }
                        HostReq::Shutdown => heard.lock().unwrap().push(tuiui::stopnote::allows_me(&inst)),
                        _ => {}
                    }
                }
            });
        }
    });
    e.ok(&["start"]);
    let daemon = e.servers()[0].expect("no desktop process");
    let mut d = Desktop::attach(&e);
    d.send(&[ClientMsg::OpenSettings, ClientMsg::SettingsNextSection, ClientMsg::SettingsNextSection]);
    d.send(&[ClientMsg::SettingsDown, ClientMsg::SettingsDown, ClientMsg::SettingsDown, ClientMsg::SettingsToggle]);
    d.dialog(&e, true);
    d.send(&[ClientMsg::ConfirmCloseYes]);
    d.dialog(&e, false);
    std::thread::sleep(Duration::from_millis(700));
    assert!(stops.lock().unwrap().is_empty() && e.servers()[0] == Some(daemon), "Enter alone keeps the apps");
    d.send(&[ClientMsg::SettingsToggle]);
    d.dialog(&e, true);
    d.send(&[ClientMsg::Key(b"\t".to_vec()), ClientMsg::ConfirmCloseYes]);
    e.until("the app server was never told", || !stops.lock().unwrap().is_empty());
    assert_eq!(*stops.lock().unwrap(), [true], "it would have refused the confirmed stop");
    e.until("the desktop did not reload", || !ours(daemon, &e.inst()));
    std::fs::remove_file(&sock).unwrap();
}

/// The supervisor ends the app server. The desktop process is left over, and
/// `service` ends it with a note of its own.
#[test]
fn removing_the_service_ends_the_desktop_that_used_it() {
    let e = Env::new("z");
    e.ok(&["start"]);
    let [Some(daemon), Some(server)] = e.servers() else { panic!("nothing runs") };
    let mac = cfg!(target_os = "macos");
    let env: Vec<(String, String)> =
        e.vars().into_iter().filter(|(k, _)| ["USER", "XDG_RUNTIME_DIR", "TMPDIR"].contains(k)).map(|(k, v)| (k.to_string(), v)).collect();
    let (file, text) = if mac {
        ("home/Library/LaunchAgents/co.uk.janlabs.tuiui-apphost.plist", tuiui::service::launchd_plist("co.uk.janlabs.tuiui-apphost", BIN, &env))
    } else {
        ("home/config/systemd/user/tuiui-apphost.service", tuiui::service::systemd_unit(BIN, &env))
    };
    std::fs::create_dir_all(e.root.join(file).parent().unwrap()).unwrap();
    std::fs::write(e.root.join(file), text).unwrap();
    // The folder in place of the socket keeps the desktop from starting the next
    // app server, as it would for one that no service ran. Stopped first, or the
    // server would bind its path again.
    let sock = e.inst().join("apphost.sock").display().to_string();
    let end = format!("kill -STOP {server}; rm -f '{sock}'; mkdir -p '{sock}/taken'; kill -KILL {server}");
    for name in ["systemctl", "launchctl"] {
        let text = format!("#!/bin/sh\ncase \"$*\" in *MainPID*) echo MainPID={server};; *disable*|bootout*) {end};; esac 2>/dev/null\nexit 0\n");
        std::fs::write(e.root.join("bin").join(name), text).unwrap();
    }
    let o = e.run(&["service", "uninstall"]);
    assert_eq!(o.status.code(), Some(EXIT_ASK), "{}", show(&o));
    assert!(ours(daemon, &e.inst()) && ours(server, &e.inst()), "it asked, and ended something");
    let o = e.confirm(&["service", "uninstall"], &o);
    assert!(o.status.success() && !show(&o).contains("did not exit") && !show(&o).contains("can not be stopped"), "{}", show(&o));
    e.until("the desktop process is left over", || !ours(daemon, &e.inst()));
    assert!(!e.log().contains("without a confirmation"), "{}", e.log());
}

/// Each `Env::new` with a tag names its own folder. Two tests on one tag
/// remove it from under each other.
#[test]
fn every_test_has_a_folder_of_its_own() {
    let src = include_str!("confirm_stop_tests.rs");
    // Built in parts so this search does not find the text of this test.
    let open = concat!("Env::new", "(\"");
    let mut seen = Vec::new();
    for part in src.split(open).skip(1) {
        let name = part.split('"').next().unwrap();
        assert!(!seen.contains(&name), "{name}");
        seen.push(name);
    }
}
