//! `tuiui start`: headless, idempotent daemon start (like `tmux new -d`).
//! Each test runs the real binary against a private HOME / XDG_RUNTIME_DIR /
//! USER so it never touches a real session.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Env {
    root: PathBuf,
    user: String,
    inst: PathBuf,
}

impl Env {
    fn new(tag: &str) -> Env {
        let user = format!("st{}{}", std::process::id(), tag);
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("start-{user}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        std::fs::create_dir_all(root.join("inst")).unwrap();
        // The runtime dir must be mode 0700 and ours for tuiui to use it.
        use std::os::unix::fs::PermissionsExt;
        for d in ["home", "tmp", "inst"] {
            std::fs::set_permissions(root.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let inst = root.join("inst");
        Env { root, user, inst }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        c.arg("--instance")
            .arg(&self.inst)
            .args(args)
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("USER", &self.user)
            .env_remove("TUIUI_DEBUG")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> (Output, Duration) {
        let t = Instant::now();
        let out = self.cmd(args).output().expect("run tuiui");
        (out, t.elapsed())
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = common::stop(&["kill"], |a| self.cmd(a).output().expect("run tuiui"));
        std::thread::sleep(Duration::from_millis(300));
        // If `kill` is what broke, stop this test's own servers anyway: match
        // the whole command line with its private instance dir.
        let dir = &self.inst;
        let servers = format!(".*/tuiui --(daemon|apphost) --instance {}", dir.display());
        let _ = Command::new("pkill").args(["-x", "-f", "--", &servers]).status();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn start_is_headless_and_idempotent() {
    let env = Env::new("a");
    let (out, took) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {out:?}");
    assert_eq!(stdout(&out), "tuiui: started");
    assert!(took < Duration::from_secs(6), "start took {took:?}");

    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "second start failed: {out:?}");
    assert_eq!(stdout(&out), "tuiui: already running");
}

#[test]
fn launch_works_with_no_client_attached() {
    let env = Env::new("c");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {out:?}");
    let (out, _) = env.run(&["launch", "sh", "-c", "sleep 30"]);
    assert!(out.status.success(), "launch failed: {out:?}");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (out, _) = env.run(&["ps", "--json"]);
        let last = stdout(&out);
        if out.status.success() && last.contains("sleep") {
            return;
        }
        assert!(Instant::now() < deadline, "no sleep app in ps within 5s; last: {last}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn start_json_reports_started_then_running() {
    let env = Env::new("d");
    let (out, _) = env.run(&["start", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("json");
    assert_eq!(v["started"], true);
    assert_eq!(v["running"], true);

    let (out, _) = env.run(&["start", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("json");
    assert_eq!(v["started"], false);
    assert_eq!(v["running"], true);
}

/// The desktop gave up bringing the app server back: `ps` says why there is
/// none, and `start` counts from the beginning.
#[test]
fn ps_says_that_the_app_server_stays_off_until_a_start() {
    let env = Env::new("off");
    let (out, _) = env.run(&["ps"]);
    let said = |o: &Output| String::from_utf8_lossy(&o.stderr).contains(tuiui::comeback::STAYS_OFF);
    assert!(out.status.code() == Some(1) && !said(&out), "nothing was started yet: {out:?}");

    let file = env.inst.join("comebacks");
    std::fs::write(&file, r#"{"times":[1,2,3],"off":true}"#).unwrap();
    for args in [&["ps"][..], &["ps", "--json"]] {
        let (out, _) = env.run(args);
        assert!(out.status.code() == Some(1) && said(&out) && out.stdout.is_empty(), "{args:?}: {out:?}");
    }
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!file.exists(), "the count is still there");
    let (out, _) = env.run(&["ps"]);
    assert!(out.status.success(), "{out:?}");
}

/// A headless control message is applied exactly once. The wake poke on the
/// main socket used to carry the message itself, and the unattached daemon
/// served that poke as a client, re-applying it: 5 launches gave 6 apps.
#[test]
fn headless_launch_is_applied_exactly_once() {
    let env = Env::new("once");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {out:?}");
    for _ in 0..5 {
        let (out, _) = env.run(&["launch", "sleep", "60"]);
        assert!(out.status.success(), "launch failed: {out:?}");
    }
    let count = || {
        let (out, _) = env.run(&["ps", "--json"]);
        let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("ps --json");
        (doc["apps"].as_array().map(|a| a.len()).unwrap_or(0), doc)
    };
    // Poll until all five launches show up.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (n, doc) = count();
        if n >= 5 {
            break;
        }
        assert!(Instant::now() < deadline, "5 headless launches did not give 5 apps, got {n}: {doc}");
        std::thread::sleep(Duration::from_millis(100));
    }
    // A duplicate can only show up late, so "exactly once" needs a fixed settle
    // window: no readiness signal exists for an app that must not appear.
    std::thread::sleep(Duration::from_millis(1500));
    let (n, doc) = count();
    assert_eq!(n, 5, "5 headless launches must give 5 apps, got {n}: {doc}");
}

fn first_app(env: &Env) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (out, _) = env.run(&["ps", "--json"]);
        if let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
            if let Some(a) = doc["apps"].as_array().and_then(|a| a.first()) {
                return a.clone();
            }
        }
        assert!(Instant::now() < deadline, "no app in ps within 5s");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn start_size_and_launch_max_give_a_big_pty() {
    let env = Env::new("sz");
    let (out, _) = env.run(&["start", "--size", "180x50"]);
    assert!(out.status.success(), "start failed: {out:?}");
    let (out, _) = env.run(&["launch", "--max", "sh", "-c", "sleep 30"]);
    assert!(out.status.success(), "launch failed: {out:?}");
    // Resizes reach the apphost asynchronously: poll until the size settles.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let app = first_app(&env);
        let (c, r) = (app["cols"].as_i64().unwrap_or(0), app["rows"].as_i64().unwrap_or(0));
        if c >= 170 && r >= 40 {
            return;
        }
        assert!(Instant::now() < deadline, "app stayed {c}x{r}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn start_size_on_running_daemon_notes_and_exits_zero() {
    let env = Env::new("sz2");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success());
    let (out, _) = env.run(&["start", "--size", "180x50"]);
    assert!(out.status.success(), "{out:?}");
    let s = stdout(&out) + &String::from_utf8_lossy(&out.stderr);
    assert!(s.contains("already running"), "{s}");
    assert!(s.contains("--size"), "{s}");
}

#[test]
fn start_size_rejects_bad_values_with_exit_2() {
    let env = Env::new("sz3");
    let (out, _) = env.run(&["start", "--size", "5x5"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

/// A headless `tuiui reload` must leave a daemon running (it used to exit for
/// the reload with no client to respawn it), and the apps must survive.
#[test]
fn headless_reload_respawns_the_daemon_and_keeps_apps() {
    let env = Env::new("rl");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {out:?}");
    let (out, _) = env.run(&["launch", "sleep", "60"]);
    assert!(out.status.success(), "launch failed: {out:?}");
    let (out, _) = env.run(&["reload"]);
    assert!(out.status.success(), "reload failed: {out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "tuiui: reloaded");
    let (out, _) = env.run(&["start", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("start --json");
    assert_eq!(v["started"], false, "a daemon must already be running after a headless reload: {v}");
    let (out, _) = env.run(&["ps", "--json"]);
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("ps --json");
    assert_eq!(doc["apps"].as_array().map(|a| a.len()), Some(1), "the app survives the reload: {doc}");
}

/// Run tuiui with nothing reading its stdout and wait for its write to error
/// (EPIPE), instead of relying on the timing of a `head -c0` close. The
/// process must exit quietly: no panic, status 0 or 141 (SIGPIPE).
fn exits_quietly_on_closed_pipe(env: &Env, args: &[&str]) {
    let mut child = env
        .cmd(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn tuiui {args:?}: {e}"));
    // No reader for stdout: tuiui's first write hits EPIPE.
    drop(child.stdout.take());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("tuiui {args:?} did not exit within 5s");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("waiting for tuiui {args:?} to exit: {e}"),
        }
    }
    let out = child.wait_with_output().expect("read tuiui output");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("panicked"), "{err}");
    assert!(
        out.status.code() == Some(0) || out.status.code() == Some(141),
        "{:?}",
        out.status
    );
}

#[test]
fn ps_json_piped_to_closed_reader_exits_quietly() {
    let env = Env::new("p");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "{out:?}");
    exits_quietly_on_closed_pipe(&env, &["ps", "--json"]);
}

/// Two `start`s racing must not spawn two daemons. The spawn is serialised, so
/// exactly one daemon owns the socket dir, exactly one start reports "started"
/// and the loser reports "already running". (The race uses two `start`s, not a
/// start and a bare `tuiui`: a bare `tuiui` needs a TTY and exits 2 with "needs
/// a terminal" under test. `Env`'s Drop runs `tuiui kill`, so no daemon leaks.)
#[test]
fn concurrent_starts_spawn_one_daemon() {
    let env = Env::new("conc");
    let inst = env.root.join("inst");
    let home = env.root.join("home");
    let user = env.user.clone();
    let bin = env!("CARGO_BIN_EXE_tuiui").to_string();
    let (bin_t, inst_t, home_t, user_t) = (bin.clone(), inst.clone(), home.clone(), user.clone());
    let handle = std::thread::spawn(move || start_concurrent(&bin_t, &inst_t, &home_t, &user_t));
    let second = start_concurrent(&bin, &inst, &home, &user);
    let first = handle.join().expect("start thread");
    let mut lines = vec![];
    for out in [&first, &second] {
        assert!(out.status.success(), "start failed: {out:?}");
        let line = stdout(out);
        assert!(
            line == "tuiui: started" || line == "tuiui: already running",
            "unexpected start output: {line:?}"
        );
        lines.push(line);
    }
    let started = lines.iter().filter(|l| *l == "tuiui: started").count();
    assert_eq!(started, 1, "exactly one start may claim to have started: {lines:?}");
    let (out, _) = env.run(&["ps", "--json"]);
    assert!(out.status.success(), "ps against the single daemon failed: {out:?}");
    // The daemon runs in this test's instance dir and nowhere else; count its
    // sockets there. No process env is changed, since tests run in parallel.
    let daemon_socks: Vec<_> = std::fs::read_dir(&inst)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name() == "daemon.sock")
        .collect();
    assert_eq!(daemon_socks.len(), 1, "exactly one daemon.sock, got {daemon_socks:?}");
}

/// `tuiui capture <id> | head -c0` must exit quietly: no panic, exit 0.
#[test]
fn capture_piped_to_closed_reader_exits_quietly() {
    let env = Env::new("cap");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "{out:?}");
    let (out, _) = env.run(&["launch", "sh", "-c", "sleep 30"]);
    assert!(out.status.success(), "launch failed: {out:?}");
    let app = first_app(&env);
    let id = app["id"].to_string();
    exits_quietly_on_closed_pipe(&env, &["capture", &id]);
}

/// `tuiui kill | head -c0` exits quietly and still stops the app server, also
/// when no daemon is left to pass the shutdown on.
#[test]
fn kill_piped_to_closed_reader_still_stops_the_app_server() {
    let env = Env::new("kp");
    let (out, _) = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {out:?}");
    let dir = env.root.join("inst");
    let daemon = format!(".*/tuiui --daemon --instance {}", dir.display());
    assert!(Command::new("pkill").args(["-x", "-f", "--", &daemon]).status().unwrap().success(), "stop the daemon");
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::os::unix::net::UnixStream::connect(dir.join("daemon-ctl.sock")).is_ok() {
        assert!(Instant::now() < deadline, "the daemon did not stop");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(env.run(&["ps"]).0.status.success(), "the app server must outlive its daemon");
    let code = common::code(&env.run(&["kill"]).0).expect("the question");
    exits_quietly_on_closed_pipe(&env, &["kill", "--confirm", &code]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while env.run(&["ps"]).0.status.success() {
        assert!(Instant::now() < deadline, "the app server survived `tuiui kill`");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// An unparseable TUIUI_HEADLESS_SIZE must be logged (naming the bad value and
/// the fallback size) rather than silently ignored.
#[test]
fn invalid_headless_size_is_logged() {
    let env = Env::new("headsiz");
    let mut c = env.cmd(&["start"]);
    c.env("TUIUI_HEADLESS_SIZE", "not-a-size");
    let out = c.output().expect("run tuiui start");
    assert!(out.status.success(), "start failed: {out:?}");
    let log = std::fs::read_to_string(env.root.join("home").join("tuiui-debug.log")).unwrap_or_default();
    assert!(
        log.contains("TUIUI_HEADLESS_SIZE") && log.contains("not-a-size") && log.contains("instead"),
        "debug log did not mention the bad size: {log}"
    );
}

fn start_concurrent(bin: &str, inst: &Path, home: &Path, user: &str) -> std::process::Output {
    let mut c = Command::new(bin);
    c.arg("--instance")
        .arg(inst)
        .arg("start")
        .env("HOME", home)
        .env("USER", user)
        .env_remove("TUIUI_DEBUG")
        .stdin(Stdio::null())
        .output()
        .expect("run tuiui start")
}

/// The debug log is kept and pasted into bug reports: nothing typed and no
/// launch argument may be in it, and only its owner may read it. A log that an
/// older version wrote to is emptied at the next start.
#[test]
fn the_debug_log_holds_no_typed_text_and_no_launch_arguments() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new("log");
    let path = env.root.join("home").join("tuiui-debug.log");
    let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    let read = || std::fs::read_to_string(&path).unwrap();
    // `kill` returns before the servers are gone; a `start` would still find them.
    let stop = || {
        let _ = common::stop(&["kill"], |a| env.run(a).0);
        let deadline = Instant::now() + Duration::from_secs(10);
        for sock in ["daemon-ctl.sock", "apphost.sock"] {
            while std::os::unix::net::UnixStream::connect(env.root.join("inst").join(sock)).is_ok() {
                assert!(Instant::now() < deadline, "{sock} still answers:\n{}", read());
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    std::fs::write(&path, "1 === tuiui session start (v0.3.2) ===\n2 apply PowerFormChar('q')\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert!(env.run(&["start"]).0.status.success());
    let log = read();
    assert!(!log.contains("v0.3.2)") && !log.contains("PowerFormChar"), "the old log is emptied:\n{log}");
    assert_eq!(mode(), 0o600, "{:o}", mode());

    let forms = ["Launcher", "Store", "Settings", "FileManager", "DirPicker", "Desktop", "Rename", "PowerForm"];
    let mut msgs: Vec<String> = forms.iter().map(|f| format!("{{\"{f}Char\":\"\u{29ac}\"}}")).collect();
    msgs.push("{\"Key\":[115,51,99]}".into());
    for m in &msgs {
        let mut s = std::os::unix::net::UnixStream::connect(env.root.join("inst").join("daemon-ctl.sock")).unwrap();
        writeln!(s, "{m}").unwrap();
    }
    let (o, _) = env.run(&[
        "launch", "--name", "logged", "--answer", "Pin-question?=Enter", "--", "sh", "-c", "sleep 60", "--token=new-one",
    ]);
    assert!(o.status.success(), "launch: {o:?}");
    let (o, _) = env.run(&["send", "logged", "--enter", "typed-line"]);
    assert!(o.status.success(), "send: {o:?}");

    let log = read();
    for f in forms {
        assert!(log.contains(&format!("queued {f}Char")), "{f}: the message itself is logged:\n{log}");
    }
    assert!(log.contains("apply DesktopChar") && log.contains("apply Launch"), "{log}");
    assert!(!log.contains("apply PowerForm"), "one line per character shows a password's length:\n{log}");
    for private in ["\u{29ac}", "u{29ac}", "115, 51", "--token", "sleep 60", "Pin-question", "typed-line"] {
        assert!(!log.contains(private), "{private:?} is in the log:\n{log}");
    }

    // A daemon of an older version, still running for another instance, adds to it.
    stop();
    let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(f, "3 autoanswer: expired \"Pin-question?\"").unwrap();
    assert!(env.run(&["start"]).0.status.success());
    assert!(!read().contains("Pin-question"), "{}", read());

    // A log of this version is kept, and one it creates is private from the start.
    stop();
    assert!(env.run(&["start"]).0.status.success());
    assert_eq!(read().matches("=== tuiui session start").count(), 2, "{}", read());
    stop();
    std::fs::remove_file(&path).unwrap();
    assert!(env.run(&["start"]).0.status.success());
    assert_eq!(mode(), 0o600, "{:o}", mode());
}

/// Start a server nobody attaches to, and give it `msg` on the control socket
/// only. The CLI also pokes the main socket to wake the daemon at once, but
/// that poke can be lost, and then the message had no effect.
fn control_without_poke(tag: &str, msg: &str, done: impl Fn(&Env) -> bool) {
    use std::io::{Read, Write};
    let env = Env::new(tag);
    assert!(env.run(&["start"]).0.status.success());
    let mut s = std::os::unix::net::UnixStream::connect(env.root.join("inst/daemon-ctl.sock")).unwrap();
    // A stop only counts for a process that a confirmation named.
    let daemon = tuiui::stopnote::Run::behind(&s).unwrap();
    tuiui::stopnote::write(&env.root.join("inst"), &[daemon]).unwrap();
    writeln!(s, "{msg}").unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    let _ = s.read(&mut [0u8; 8]); // until the daemon has it
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(&env) {
        let log = std::fs::read_to_string(env.root.join("home/tuiui-debug.log")).unwrap_or_default();
        assert!(Instant::now() < deadline, "{msg} had no effect:\n{log}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_launch_works_without_the_wake_poke() {
    control_without_poke("pokel", r#"{"Launch":{"name":"unpoked","command":"sleep","args":["60"]}}"#, |env| {
        String::from_utf8_lossy(&env.run(&["ps", "--json"]).0.stdout).contains("unpoked")
    });
}

#[test]
fn a_shutdown_works_without_the_wake_poke() {
    control_without_poke("pokes", "\"Shutdown\"", |env| {
        std::os::unix::net::UnixStream::connect(env.root.join("inst/daemon-ctl.sock")).is_err()
    });
}

/// Starts a daemon, kills it as soon as its control socket answers, which is
/// before its start is done, and says how long the daemon took to end.
fn kill_during_start(env: &Env) -> Duration {
    kill_during_start_with(env, |_| {})
}

fn kill_during_start_with(env: &Env, setup: impl Fn(&mut Command)) -> Duration {
    let log = || std::fs::read_to_string(env.root.join("home/tuiui-debug.log")).unwrap_or_default();
    // The argument order that `Env::drop` looks for.
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_tuiui"));
    daemon
        .args(["--daemon", "--instance"])
        .arg(&env.inst)
        .env("HOME", env.root.join("home"))
        .env("TMPDIR", env.root.join("tmp"))
        .env("USER", &env.user)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    setup(&mut daemon);
    let mut daemon = daemon.spawn().expect("run the daemon");
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::os::unix::net::UnixStream::connect(env.inst.join("daemon-ctl.sock")).is_err() {
        assert!(Instant::now() < deadline, "the daemon did not start:\n{}", log());
        std::thread::sleep(Duration::from_millis(5));
    }
    let killed = Instant::now();
    let (status, took) = std::thread::scope(|all| {
        // It asks first, and again when the app server came up in between.
        all.spawn(|| common::stop(&["kill"], |a| env.cmd(a).output().expect("run tuiui kill")));
        loop {
            if let Some(status) = daemon.try_wait().unwrap() {
                break (status, killed.elapsed());
            }
            assert!(killed.elapsed() < Duration::from_secs(30), "the daemon never ended:\n{}", log());
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    assert!(status.success(), "a kill is not an error: {status:?} after {took:?}\n{}", log());
    for sock in ["daemon.sock", "daemon-ctl.sock"] {
        assert!(!env.inst.join(sock).exists(), "{sock} was left behind");
    }
    took
}

/// An app server that takes connections and never says anything must not hold
/// up `tuiui kill` for as long as the daemon waits for its first message.
#[test]
fn kill_ends_a_daemon_that_waits_for_a_silent_app_server() {
    use std::io::Read;
    let env = Env::new("kmute");
    let server = std::os::unix::net::UnixListener::bind(env.root.join("inst/apphost.sock")).unwrap();
    std::thread::spawn(move || {
        for mut s in server.incoming().flatten() {
            // Held open until the peer says something or leaves.
            std::thread::spawn(move || s.read(&mut [0u8; 1]));
        }
    });
    let took = kill_during_start(&env);
    // Both the question and the confirmed `kill` wait 3 s for the list. The
    // daemon alone would wait 10 s.
    assert!(took < Duration::from_secs(9), "it took {took:?}");
}

/// The same while the daemon waits for an app server that never comes up.
#[test]
fn kill_ends_a_daemon_whose_app_server_never_comes_up() {
    let env = Env::new("knone");
    // A directory in its place: the app server cannot bind its socket.
    std::fs::create_dir(env.root.join("inst/apphost.sock")).unwrap();
    let took = kill_during_start(&env);
    assert!(took < Duration::from_secs(4), "it took {took:?}");
}

/// `kill` can come before the app server listens, so that it cannot reach it.
/// The daemon that started it must not leave it running.
#[test]
fn kill_during_the_start_leaves_no_app_server_behind() {
    let env = Env::new("korph");
    for round in 0..5 {
        kill_during_start(&env);
        // Longer than an app server needs to come up.
        std::thread::sleep(Duration::from_millis(700));
        let up = std::os::unix::net::UnixStream::connect(env.root.join("inst/apphost.sock")).is_ok();
        assert!(!up, "round {round}: an app server was left behind");
    }
}

/// The same when the installed service starts the app server, and slowly: the
/// daemon has no child to stop then, so it has to wait for that app server.
#[test]
fn kill_during_the_start_stops_a_late_app_server_of_the_service() {
    use std::os::unix::fs::PermissionsExt;
    let mut env = Env::new("ksvc");
    // The service serves only the default instance: make this one the default
    // of a private runtime directory.
    env.inst = env.root.join(format!("tuiui-{}", env.user));
    std::fs::create_dir(&env.inst).unwrap();
    for d in [&env.root, &env.inst] {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // Installed for both service managers, and a stand-in for their commands.
    for f in ["config/systemd/user/tuiui-apphost.service", "home/Library/LaunchAgents/co.uk.janlabs.tuiui-apphost.plist"] {
        let f = env.root.join(f);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "a stand-in\n").unwrap();
    }
    std::fs::create_dir(env.root.join("bin")).unwrap();
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in\n*start*tuiui-apphost*)\n  echo asked >> '{asked}'\n  \
         (sleep 2; exec '{exe}' --apphost --instance '{inst}') >/dev/null 2>&1 &\n;;\nesac\nexit 0\n",
        asked = env.root.join("asked").display(),
        exe = env!("CARGO_BIN_EXE_tuiui"),
        inst = env.inst.display(),
    );
    for name in ["systemctl", "launchctl"] {
        let f = env.root.join("bin").join(name);
        std::fs::write(&f, &script).unwrap();
        std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}", env.root.join("bin").display(), std::env::var("PATH").unwrap_or_default());
    let begun = Instant::now();
    let took = kill_during_start_with(&env, |c| {
        c.env("PATH", &path).env("XDG_RUNTIME_DIR", &env.root).env("XDG_CONFIG_HOME", env.root.join("config"));
    });
    assert!(env.root.join("asked").exists(), "the service was never asked");
    // Past the moment that the late app server comes up.
    // At least long enough for one that was just stopped to be gone.
    std::thread::sleep(Duration::from_millis(3500).saturating_sub(begun.elapsed()).max(Duration::from_millis(700)));
    let up = std::os::unix::net::UnixStream::connect(env.inst.join("apphost.sock")).is_ok();
    assert!(!up, "the app server of the service was left behind after {took:?}");
    let asked = std::fs::read_to_string(env.root.join("asked")).unwrap();
    assert_eq!(asked.lines().count(), 1, "asked again after the kill");
}
