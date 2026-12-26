//! An app that stops reading its input must only stall itself (tsk-2dobhp).
//! Runs the real binary against a private instance.

mod common;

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
        let _ = common::stop(&["kill"], |a| self.run(a));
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

/// Stops a process this test started, by pid, if the test fails: a frozen app
/// server does not answer `tuiui kill`.
struct EndOnFailure(i32);

impl Drop for EndOnFailure {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // SAFETY: plain kill(2) on the pid of a process this test started.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }
}

#[test]
fn an_app_that_never_reads_stalls_only_itself() {
    let env = Env::new("one");
    let (stuck, stuck_pid) = env.launch("stuck", "stty raw -echo; echo ready; exec sleep 300");
    let (other, _) = env.launch("other", "echo ready; exec cat");
    let _app = EndOnFailure(stuck_pid);

    let mut c = env.connect().expect("app server socket");
    let server = tuiui::peercred::peer_pid(&c).expect("app server pid");
    let _server = EndOnFailure(server);
    // Keep reading what the server sends, or it would wait for this test.
    let mut r = c.try_clone().expect("clone the socket");
    std::thread::spawn(move || std::io::copy(&mut r, &mut std::io::sink()));
    let paste = vec![b'a'; tuiui::paste::MAX_PASTE_BYTES];
    send(&mut c, &HostReq::Input { app: stuck, bytes: paste, req_id: 0 }).expect("send the paste");
    // Same connection, so it is applied after the paste.
    send(&mut c, &HostReq::Input { app: other, bytes: b"still-alive\n".to_vec(), req_id: 0 }).expect("send to the other app");

    poll("the other app to get its input", || env.text(other).contains("still-alive").then_some(()));
    let o = env.run(&["ps"]);
    assert!(o.status.success(), "ps: {o:?}");

    // Fill the queue to the byte: whatever is sent now is dropped, and says so.
    let (full, full_pid) = env.launch("full", "stty raw -echo; echo ready; exec sleep 300");
    let _full = EndOnFailure(full_pid);
    for _ in 0..16 {
        send(&mut c, &HostReq::Input { app: full, bytes: vec![b'a'; 65536], req_id: 0 }).expect("fill the queue");
    }
    // Same connection and in order, so once this shows the queue is full.
    send(&mut c, &HostReq::Input { app: other, bytes: b"queue-full\n".to_vec(), req_id: 0 }).expect("send to the other app");
    poll("the queue to be full", || env.text(other).contains("queue-full").then_some(()));
    let o = env.run(&["send", "full", "--json", "--enter", "hello"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "send to a full queue: {o:?}");
    assert!(err.contains("nothing was sent") && o.stdout.is_empty(), "send to a full queue: {o:?}");
    let o = env.run(&["send", "other", "--enter", "still-taken"]);
    assert!(o.status.success(), "send to an app that reads: {o:?}");

    // `kill` must end the app server while the stuck app still does not read.
    let o = common::stop(&["kill"], |a| env.run(a));
    assert!(o.status.success(), "kill: {o:?}");
    // SAFETY: signal 0 only asks whether the process exists.
    poll("the app server to exit", || (unsafe { libc::kill(server, 0) } != 0).then_some(()));
}

const NEVER_READS: &str = "stty raw -echo; echo ready; exec sleep 300";

/// A plain connection to the app server that speaks raw JSON lines, so these
/// tests also say what an older or foreign client sees.
struct Raw {
    w: UnixStream,
    events: std::sync::mpsc::Receiver<serde_json::Value>,
}

impl Raw {
    fn new(env: &Env) -> Raw {
        let w = env.connect().expect("app server socket");
        let r = w.try_clone().expect("clone the socket");
        let (tx, events) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(r).lines().map_while(Result::ok) {
                let Ok(v) = serde_json::from_str(&line) else { continue };
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        Raw { w, events }
    }

    fn send(&mut self, msg: serde_json::Value) {
        use std::io::Write;
        self.w.write_all(format!("{msg}\n").as_bytes()).expect("send a request");
    }

    /// The next event `pick` accepts.
    fn wait<T>(&self, what: &str, mut pick: impl FnMut(&serde_json::Value) -> Option<T>) -> T {
        let until = Instant::now() + DEADLINE;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let evt = self.events.recv_timeout(left).unwrap_or_else(|e| panic!("{what}: {e}"));
            if let Some(v) = pick(&evt) {
                return v;
            }
        }
    }

    /// Send input and return the app server's own answer to it.
    fn input(&mut self, app: u64, bytes: &[u8], req_id: u64) -> String {
        self.send(serde_json::json!({"Input": {"app": app, "bytes": bytes, "req_id": req_id}}));
        self.wait("an answer to the input", |e| {
            let d = e.get("InputDone")?;
            (d["req_id"] == req_id && d["app"] == app).then(|| d["outcome"].as_str().unwrap_or("?").to_string())
        })
    }

    /// Fill the queue of an app that never reads, but for the last 1000 bytes.
    fn fill(&mut self, app: u64) {
        for i in 0..16u64 {
            let n = if i == 0 { 65536 - 1000 } else { 65536 };
            assert_eq!(self.input(app, &vec![b'a'; n], 100 + i), "Queued", "message {i}");
        }
    }
}

#[test]
fn each_input_is_answered_for_itself() {
    let env = Env::new("ans");
    let (app, pid) = env.launch("stuck", NEVER_READS);
    let _app = EndOnFailure(pid);
    let (mut a, mut b) = (Raw::new(&env), Raw::new(&env));
    a.fill(app);

    // One connection loses its text; the other one's small input is taken, and
    // each hears about its own.
    assert_eq!(b.input(app, &[b'b'; 2000], 1), "Full");
    assert_eq!(a.input(app, b"x", 2), "Queued");
    assert_eq!(a.input(app + 1000, b"x", 3), "Gone", "an app that does not exist");

    // The Enter behind the lost text would submit whatever was there before. It
    // is held once, and only for the connection that lost the text.
    assert_eq!(a.input(app, b"\r", 4), "Queued");
    assert_eq!(b.input(app, b"\r", 5), "EnterHeld");
    assert_eq!(b.input(app, b"\r", 6), "Queued", "a second Enter is meant");

    // Text that arrives after the loss makes the Enter behind it right again.
    assert_eq!(b.input(app, &[b'b'; 2000], 7), "Full");
    assert_eq!(b.input(app, b"again", 8), "Queued");
    assert_eq!(b.input(app, b"\r", 9), "Queued");

    // A lost mouse report is no text.
    let mut report = b"\x1b[<0;1;1M".to_vec();
    report.resize(2000, b'0');
    assert_eq!(b.input(app, &report, 10), "Full");
    assert_eq!(b.input(app, b"\r", 11), "Queued");

    // Without a request id only a loss is reported, and to its sender only.
    b.send(serde_json::json!({"Input": {"app": app, "bytes": b"ok".to_vec()}}));
    b.send(serde_json::json!({"Input": {"app": app, "bytes": vec![b'b'; 2000]}}));
    let first = b.wait("an unasked answer", |e| e.get("InputDone").cloned());
    assert_eq!((&first["req_id"], &first["outcome"]), (&0.into(), &"Full".into()), "{first}");
    assert_eq!(a.input(app, b"x", 12), "Queued");
    let other = a.events.try_iter().find(|e| e.get("InputDone").is_some());
    assert!(other.is_none(), "the other connection heard of it: {other:?}");

    // A new program in the window never saw the lost text: nothing is held.
    b.send(serde_json::json!({"Respawn": {"req_id": 13, "app": app, "cmd": "sh", "args": ["-c", NEVER_READS]}}));
    b.wait("the respawn", |e| (e.get("Respawned")?["req_id"] == 13).then_some(()));
    assert_eq!(b.input(app, b"\r", 14), "Queued");
}

fn text_of(buf: &tuiui::buffer::CellBuffer) -> String {
    let line = |y| (0..buf.width()).map(|x| buf.get(x, y).map_or(' ', |c| c.ch)).collect::<String>();
    (0..buf.height()).map(line).collect::<Vec<_>>().join("\n")
}

fn screen(core: &tuiui::session::SessionCore) -> String {
    let frame = core.build_frame();
    let mut comp = tuiui::compositor::Compositor::new(100, 30);
    text_of(comp.composite(&frame.layers, frame.cursor))
}

/// Typing into an app that takes nothing must not vanish without a word.
#[test]
fn the_desktop_says_when_input_was_not_delivered() {
    use tuiui::session::ClientMsg;
    let env = Env::new("desk");
    let (app, pid) = env.launch("stuck", NEVER_READS);
    let _app = EndOnFailure(pid);
    Raw::new(&env).fill(app);

    let host = tuiui::apphost::RemoteAppHost::connect(&env.root.join("inst/apphost.sock")).expect("connect");
    let cfg = tuiui::config::Config::default();
    let mut core = tuiui::session::SessionCore::with_apphost(100, 30, cfg, Box::new(host));
    poll("the window", || (core.restore_windows_from_host() > 0).then_some(()));
    assert!(!screen(&core).contains("Not delivered"), "{}", screen(&core));

    let expect = |core: &mut tuiui::session::SessionCore, text: &str| {
        let until = Instant::now() + DEADLINE;
        while !screen(core).contains(text) {
            assert!(Instant::now() < until, "no {text:?} on the screen:\n{}", screen(core));
            std::thread::sleep(Duration::from_millis(50));
            core.pump_app_events();
        }
    };
    core.apply(ClientMsg::Key(vec![b'x'; 2000]));
    expect(&mut core, "Not delivered");
    core.apply(ClientMsg::Key(b"\r".to_vec()));
    expect(&mut core, "Enter not sent");
    core.toggle_simple();
    expect(&mut core, "Enter not sent");
}

#[test]
fn a_viewer_says_when_input_was_not_delivered() {
    let env = Env::new("view");
    let (app, pid) = env.launch("stuck", NEVER_READS);
    let _app = EndOnFailure(pid);
    Raw::new(&env).fill(app);

    let var = |k: &str, v: &std::path::Path| format!("{k}={}", v.display());
    let args = [
        var("HOME", &env.root.join("home")),
        var("TMPDIR", &env.root.join("tmp")),
        env!("CARGO_BIN_EXE_tuiui").to_string(),
        "--instance".to_string(),
        env.root.join("inst").display().to_string(),
        "view".to_string(),
        app.to_string(),
    ];
    let mut view = tuiui::ptyhost::AppInstance::spawn("env", &args, 100, 30, None, None, None).expect("start the viewer");
    poll("the viewer to show the app", || text_of(&view.snapshot()).contains("ready").then_some(()));
    // A bracketed paste: one input, over what is left of the queue.
    let paste = format!("\x1b[200~{}\x1b[201~", "x".repeat(2000));
    let _ = view.write_input(paste.as_bytes());
    poll("the notice", || text_of(&view.snapshot()).contains("Not delivered").then_some(()));
    view.kill();
}

/// `tuiui send` still works with an app server that cannot answer an input.
#[test]
fn send_works_with_an_app_server_that_does_not_answer_inputs() {
    use std::io::{BufRead, Write};
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("stall-old{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(root.join("apphost.sock")).unwrap();
    let (tx, got) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for s in listener.incoming().map_while(Result::ok) {
            let mut w = s.try_clone().unwrap();
            let _ = writeln!(w, "{}", serde_json::json!({"Roster": {"apps": [{"app": 1, "meta": []}], "proto": 10}}));
            for line in std::io::BufReader::new(s).lines().map_while(Result::ok) {
                if line.contains("ListApps") {
                    let app = serde_json::json!({"app": 1, "cmd": "cat", "args": [], "pid": null, "cols": 80,
                        "rows": 24, "age_secs": 1, "alive": true});
                    let _ = writeln!(w, "{}", serde_json::json!({"AppList": {"apps": [app]}}));
                } else if line.contains("Input") {
                    let _ = tx.send(line);
                }
            }
        }
    });
    let o = Command::new(env!("CARGO_BIN_EXE_tuiui"))
        .arg("--instance")
        .arg(&root)
        .args(["send", "1", "--enter", "hi"])
        .env("HOME", &root)
        .env_remove("TUIUI_DEBUG")
        .stdin(Stdio::null())
        .output()
        .expect("run tuiui");
    assert!(o.status.success(), "send: {o:?}");
    assert_eq!(got.try_iter().count(), 2, "the text and the Enter");
    let _ = std::fs::remove_dir_all(&root);
}
