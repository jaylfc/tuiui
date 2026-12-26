//! tsk-b7wpsh: after an update, an app server with no running app is replaced
//! by itself. Runs the real binary; every command names its own instance
//! directory and every shared location points inside one private root, so a
//! live tuiui with real work on the build host is never touched.
//!
//! "Another build" is simulated the way the existing `restart_tests` fake the
//! app server: a listener thread answers connections on the instance's
//! `apphost.sock` with a hand-crafted roster. A roster whose `build` is not this
//! binary's build (or that omits `build`, as an older app server does) tells the
//! daemon it is talking to an app server of another build.
//!
//! Two fakes live here:
//!   - `fake_old_apphost`: an IDLE other-build server. It answers `ReplaceIfIdle`
//!     (which it declares by sending `proto: 11`) by exiting and releasing its
//!     socket, exactly like a real v11 app server with no running app.
//!   - `fake_busy_apphost`: a server the test can drive BUSY -> IDLE. While busy
//!     it lists a running app (so the daemon's cache sees a live app and refuses
//!     the replace) and answers `ReplaceIfIdle` with `replaced: false`; once the
//!     test flips it idle it answers `replaced: true`, pushes a `Gone`, and exits.
//!     That is the "busy, then idle" moment the card's item-4 deferral covers.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tuiui::session::ClientMsg;
use tuiui::apphost::proto::{recv, send, AppListEntry, HostEvt, HostReq, RosterEntry};

struct Root {
    dir: PathBuf,
}

impl Root {
    fn new(tag: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("b7wpsh-{tag}{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["home", "tmp", "xdg", "inst", "w1"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        // tuiui refuses an --instance directory that is not private (mode 0700),
        // so every directory a command names must be tightened here, not just the
        // three that fake_old_apphost would happen to fix up.
        for d in ["home", "tmp", "xdg", "inst"] {
            std::fs::set_permissions(dir.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Root { dir }
    }

    /// `tuiui --instance <root>/inst <args>` with a private HOME / TMPDIR /
    /// XDG_RUNTIME_DIR / USER, so nothing reaches the real session.
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        c.arg("--instance")
            .arg(self.dir.join("inst"))
            .args(args)
            .env("HOME", self.dir.join("home"))
            .env("TMPDIR", self.dir.join("tmp"))
            .env("XDG_RUNTIME_DIR", self.dir.join("xdg"))
            .env("XDG_CONFIG_HOME", self.dir.join("home").join(".config"))
            .env("USER", "it")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run tuiui")
    }

    /// Spawn `tuiui ...` detached (no waiting). Used to race two commands.
    fn spawn(&self, args: &[&str]) -> std::process::Child {
        self.command(args).stdout(Stdio::null()).spawn().expect("spawn tuiui")
    }

    fn apphost_sock(&self) -> PathBuf {
        self.dir.join("inst").join("apphost.sock")
    }

    fn daemon_sock(&self) -> PathBuf {
        self.dir.join("inst").join("daemon.sock")
    }

    /// The live apps as `ps --json` rows filtered to alive ones, or `None` when
    /// no app server answers.
    fn live(&self) -> Option<Vec<serde_json::Value>> {
        let o = self.run(&["ps", "--json"]);
        if !o.status.success() {
            return None;
        }
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).ok()?;
        Some(
            v["apps"]
                .as_array()?
                .iter()
                .filter(|a| a["alive"] == true)
                .cloned()
                .collect(),
        )
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        // Stop ONLY this instance's daemon + app server; never a host by name.
        let _ = common::stop(&["kill"], |a| self.run(a));
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn show(o: &Output) -> String {
    format!(
        "{} stdout={:?} stderr={:?}",
        o.status,
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Tighten the instance dir to 0700 (tuiui refuses a looser one) and bind the
/// fake's `apphost.sock`, removing any stale socket first.
fn bind_fake(root: &Root) -> UnixListener {
    let sock = root.apphost_sock();
    let _ = std::fs::remove_file(&sock);
    std::fs::create_dir_all(root.dir.join("inst")).unwrap();
    std::fs::set_permissions(root.dir.join("inst"), std::fs::Permissions::from_mode(0o700)).unwrap();
    UnixListener::bind(&sock).unwrap()
}

/// A fake IDLE other-build app server. Every connection gets a roster on
/// `build` / `proto: 11` with NO apps, so the daemon sees another build that owns
/// nothing. A `ReplaceIfIdle` is answered by exiting and releasing the socket,
/// exactly like a real v11 app server with no running app. The listener accepts
/// each connection on its own thread (the daemon holds one open while a short
///-lived `ps` / replace probe opens others), so several clients are served at
/// once. Returns the listener thread's handle.
fn fake_old_apphost(root: &Root, build: Option<String>, hold: Duration) -> std::thread::JoinHandle<()> {
    let listener = bind_fake(root);
    let sock = root.apphost_sock();
    std::thread::spawn(move || {
        let deadline = Instant::now() + hold;
        while Instant::now() < deadline {
            let Ok((s, _)) = listener.accept() else {
                break;
            };
            let build = build.clone();
            let sock = sock.clone();
            std::thread::spawn(move || serve_idle_conn(s, build, sock));
        }
    })
}

/// Serve one connection of the idle fake: roster (no apps), then answer
/// `ReplaceIfIdle` by exiting + releasing the socket; answer `ListApps` with an
/// empty list; otherwise read until the peer closes.
fn serve_idle_conn(mut s: UnixStream, build: Option<String>, sock: PathBuf) {
    let roster = match build.as_deref() {
        Some(b) => HostEvt::Roster { apps: vec![], proto: 11, build: Some(b.to_string()) },
        None => HostEvt::Roster { apps: vec![], proto: 11, build: None },
    };
    if send(&mut s, &roster).is_err() {
        return;
    }
    s.set_read_timeout(Some(Duration::from_millis(80))).ok();
    let mut reader = BufReader::new(s.try_clone().unwrap());
    let hold_deadline = Instant::now() + Duration::from_millis(800);
    loop {
        if Instant::now() > hold_deadline {
            break;
        }
        match recv::<HostReq, _>(&mut reader) {
            Ok(Some(HostReq::ReplaceIfIdle { req_id })) => {
                let _ = send(&mut s, &HostEvt::ReplaceResult { req_id, replaced: true, reason: None });
                let _ = s.flush();
                drop(s);
                let _ = std::fs::remove_file(&sock);
                break;
            }
            Ok(Some(HostReq::ListApps)) => {
                let _ = send(&mut s, &HostEvt::AppList { apps: vec![] });
                let _ = s.flush();
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            // A read timeout is NOT a disconnect: keep looping so the hold
            // deadline / go_idle flip are re-checked. Only a real EOF or a
            // closed peer ends the connection.
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
    }
}

/// A fake app server the test can drive BUSY -> IDLE (review 13307 item 6).
/// `busy` true: the roster lists app id 1 (pid `app_pid`) so the daemon's cache
/// sees a running app and refuses the replace, and `ReplaceIfIdle` is answered
/// `replaced: false`. Once the test flips `go_idle`, the next connection (or the
/// held one) is told the app exited (`Gone`), `ReplaceIfIdle` is answered
/// `replaced: true`, and the server exits + releases its socket so the daemon can
/// spawn the current build. If `vanish` is true the server instead removes its
/// socket and closes WITHOUT answering `ReplaceIfIdle` (review 13436 item A).
/// Each connection is served on its own thread.
#[allow(clippy::too_many_arguments)]
fn fake_busy_apphost(
    root: &Root,
    build: Option<String>,
    app_pid: u32,
    busy: Arc<AtomicBool>,
    go_idle: Arc<AtomicBool>,
    vanish: Arc<AtomicBool>,
    hold: Duration,
) -> std::thread::JoinHandle<()> {
    let listener = bind_fake(root);
    let sock = root.apphost_sock();
    std::thread::spawn(move || {
        let deadline = Instant::now() + hold;
        while Instant::now() < deadline {
            let Ok((s, _)) = listener.accept() else {
                break;
            };
            let build = build.clone();
            let sock = sock.clone();
            let busy = Arc::clone(&busy);
            let go_idle = Arc::clone(&go_idle);
            let vanish = Arc::clone(&vanish);
            std::thread::spawn(move || serve_busy_conn(s, build, app_pid, busy, go_idle, vanish, sock));
        }
    })
}

/// Serve one connection of the busy fake. Returns once the server decides to
/// exit (idle + ReplaceIfIdle) or the hold ends.
fn serve_busy_conn(
    mut s: UnixStream,
    build: Option<String>,
    app_pid: u32,
    busy: Arc<AtomicBool>,
    go_idle: Arc<AtomicBool>,
    vanish: Arc<AtomicBool>,
    sock: PathBuf,
) {
    let roster_apps = if busy.load(Ordering::SeqCst) {
        vec![RosterEntry { app: 1, meta: vec![], pid: Some(app_pid) }]
    } else {
        vec![]
    };
    let roster = match build.as_deref() {
        Some(b) => HostEvt::Roster { apps: roster_apps, proto: 11, build: Some(b.to_string()) },
        None => HostEvt::Roster { apps: roster_apps, proto: 11, build: None },
    };
    if send(&mut s, &roster).is_err() {
        return;
    }
    s.set_read_timeout(Some(Duration::from_millis(80))).ok();
    let mut reader = BufReader::new(s.try_clone().unwrap());
    let hold_deadline = Instant::now() + Duration::from_secs(40);
    let mut gone_sent = false;
    while Instant::now() < hold_deadline {
        // When the test flips go_idle, tell the daemon the app exited (once), so
        // the daemon's idle check flips too.
        if !gone_sent && go_idle.load(Ordering::SeqCst) {
            let _ = send(&mut s, &HostEvt::Gone { app: 1, exit: None });
            let _ = s.flush();
            gone_sent = true;
        }
        match recv::<HostReq, _>(&mut reader) {
            Ok(Some(HostReq::ReplaceIfIdle { req_id })) => {
                if vanish.load(Ordering::SeqCst) {
                    // Review 13436 item A: remove the socket and close WITHOUT
                    // answering. The daemon must probe, see the socket gone, and
                    // treat the server as exited.
                    let _ = std::fs::remove_file(&sock);
                    break;
                }
                if go_idle.load(Ordering::SeqCst) {
                    let _ = send(&mut s, &HostEvt::ReplaceResult { req_id, replaced: true, reason: None });
                    let _ = s.flush();
                    drop(s);
                    let _ = std::fs::remove_file(&sock);
                    break;
                } else {
                    let _ = send(
                        &mut s,
                        &HostEvt::ReplaceResult { req_id, replaced: false, reason: Some("running app".into()) },
                    );
                    let _ = s.flush();
                }
            }
            Ok(Some(HostReq::ListApps)) => {
                let apps = if busy.load(Ordering::SeqCst) {
                    vec![AppListEntry {
                        app: 1,
                        cmd: "sleep".into(),
                        args: vec!["120".into()],
                        pid: Some(app_pid),
                        cols: 80,
                        rows: 24,
                        age_secs: 1,
                        alive: true,
                        meta: vec![],
                        title: None,
                        cwd: None,
                        viewers: 0,
                    }]
                } else {
                    vec![]
                };
                let _ = send(&mut s, &HostEvt::AppList { apps });
                let _ = s.flush();
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            // A read timeout is NOT a disconnect: keep looping so the go_idle
            // flip is re-checked. Only a real EOF or closed peer ends it.
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
    }
}

/// A fake app server that removes its socket and closes WITHOUT answering
/// `ReplaceIfIdle` (review 13436 item A). The daemon's replace request gets no
/// reply and the socket is gone, so the server must be treated as exited and
/// brought up again; on 4ef748d the pump strands on the dead handle and apps
/// cannot start until a reload. `requests` counts the requests the fake received
/// so the test can assert the daemon asked exactly once.
fn fake_socket_vanishing_apphost(
    root: &Root,
    build: String,
    requests: Arc<AtomicU64>,
    hold: Duration,
) -> std::thread::JoinHandle<()> {
    let listener = bind_fake(root);
    let sock = root.apphost_sock();
    std::thread::spawn(move || {
        let deadline = Instant::now() + hold;
        while Instant::now() < deadline {
            let Ok((s, _)) = listener.accept() else {
                break;
            };
            let build = build.clone();
            let sock = sock.clone();
            let requests = Arc::clone(&requests);
            std::thread::spawn(move || serve_vanishing_conn(s, build, requests, sock));
        }
    })
}

/// Serve one connection of the vanishing fake: roster (the given build), then
/// on `ReplaceIfIdle` count the request, remove the socket and close WITHOUT
/// answering. `ListApps` gets an empty list; anything else is read until EOF.
fn serve_vanishing_conn(mut s: UnixStream, build: String, requests: Arc<AtomicU64>, sock: PathBuf) {
    let roster = HostEvt::Roster { apps: vec![], proto: 11, build: Some(build) };
    if send(&mut s, &roster).is_err() {
        return;
    }
    s.set_read_timeout(Some(Duration::from_millis(80))).ok();
    let mut reader = BufReader::new(s.try_clone().unwrap());
    let hold_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if Instant::now() > hold_deadline {
            break;
        }
        match recv::<HostReq, _>(&mut reader) {
            Ok(Some(HostReq::ReplaceIfIdle { .. })) => {
                // Count, then vanish: no answer, socket removed. The daemon
                // must treat the server as exited and bring up the current build.
                requests.fetch_add(1, Ordering::SeqCst);
                let _ = std::fs::remove_file(&sock);
                break;
            }
            Ok(Some(HostReq::ListApps)) => {
                let _ = send(&mut s, &HostEvt::AppList { apps: vec![] });
                let _ = s.flush();
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
    }
}

/// The build the app server reports on its roster, or `None` when no app server
/// answers or it sends no roster.
fn apphost_build(root: &Root) -> Option<String> {
    let s = UnixStream::connect(root.apphost_sock()).ok()?;
    let mut r = BufReader::new(s);
    let mut line = String::new();
    if r.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    v.get("Roster")?.get("build")?.as_str().map(str::to_string)
}

/// Wait until `apphost_build(root)` is `Some(build)`, or time out.
fn wait_build(root: &Root, build: &str, secs: u64) -> Option<String> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if apphost_build(root).as_deref() == Some(build) {
            return Some(build.to_string());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

/// Scenario 1: an idle app server of another build is replaced after the daemon
/// connects. On origin/main nothing replaces it, so the build stays the old one
/// and this test FAILS (the RED signal).
#[test]
fn idle_app_server_of_another_build_is_replaced() {
    let root = Root::new("replace");
    // A "0.0.0-old" app server, idle (no apps), holding its socket.
    let peer = fake_old_apphost(&root, Some("0.0.0-old".to_string()), Duration::from_secs(20));
    // The daemon connects to it. On origin/main it just uses the old server;
    // with the fix it replaces the idle old server with the current build.
    let out = root.run(&["start"]);
    assert!(out.status.success(), "start: {out:?}");

    // The app server must now be the current build (replaced), not the old one.
    let current = env!("CARGO_PKG_VERSION");
    let got = wait_build(&root, current, 12);
    assert_eq!(
        got.as_deref(),
        Some(current),
        "the idle app server of another build must be replaced by the current build; got {got:?}"
    );
    drop(peer);
}

/// Scenario 2 (review 13307 item 6): a BUSY app server of ANOTHER build keeps
/// its running app across a `reload`. The old test reloaded against the SAME
/// build, so no replace was ever considered. Here the server is another build
/// but owns a running app, so the daemon must refuse to replace it (nothing is
/// closed) and the app keeps its pid. This is the busy-server half of the
/// deferred replace, and a regression guard for "busy = never closed".
#[test]
fn a_busy_other_build_server_keeps_its_app_across_a_reload() {
    let root = Root::new("busy");
    // A real child the fake will claim as its running app (so the daemon's
    // cache sees a live app and refuses the replace).
    let mut app = Command::new("sleep")
        .arg("120")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("sleep child");
    let app_pid = app.id();
    let busy = Arc::new(AtomicBool::new(true));
    let go_idle = Arc::new(AtomicBool::new(false));
    let peer = fake_busy_apphost(
        &root,
        Some("0.0.0-old".to_string()),
        app_pid,
        Arc::clone(&busy),
        Arc::clone(&go_idle),
        Arc::new(AtomicBool::new(false)),
        Duration::from_secs(30),
    );

    let out = root.run(&["start"]);
    assert!(out.status.success(), "start: {out:?}");

    // The server is another build but BUSY: the replace must be refused, so the
    // build stays the old one.
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(
        apphost_build(&root).as_deref(),
        Some("0.0.0-old"),
        "a busy other-build server must NOT be replaced"
    );

    let out = root.run(&["reload"]);
    assert!(out.status.success(), "reload: {out:?}");
    std::thread::sleep(Duration::from_millis(800));

    // Still another build (still busy, still refused), and the app is still
    // alive (ps lists it). Nothing was closed.
    assert_eq!(
        apphost_build(&root).as_deref(),
        Some("0.0.0-old"),
        "the busy server must survive the reload unreplaced"
    );
    let live = root.live().unwrap_or_default();
    assert!(
        live.iter().any(|a| a["pid"].as_u64() == Some(app_pid as u64)),
        "the busy server's running app must survive the reload: {live:?}"
    );
    let _ = app.kill();
    let _ = app.wait();
    drop(peer);
}

/// Scenario 3 (review 13307 items 5 + 6): a launch racing the replacement is
/// never lost. The daemon is started and an app is launched CONCURRENTLY (the
/// old test ran them sequentially, so `launch` only started after `start` had
/// fully finished). The launch is sent once the daemon's control socket answers
/// (it must reach a daemon), and the app must end up ALIVE on SOME app server;
/// the `|| launch exit 0` escape hatch is gone, so a lost launch fails this test.
#[test]
fn launch_racing_the_replacement_is_not_lost() {
    let root = Root::new("race");
    // An idle old-build server.
    let peer = fake_old_apphost(&root, Some("0.0.0-old".to_string()), Duration::from_secs(30));

    // Start the daemon (which replaces the idle old server) and, as soon as its
    // control socket answers, launch an app — concurrently with the startup
    // replace, not after it. `launch` polls the apphost for the new app, so a
    // launch that is silently closed by the exiting server fails here.
    let mut start_handle = root.spawn(&["start"]);
    // The daemon's control socket answers once it is up (before the apphost is
    // listening); wait for it so `launch` reaches a daemon rather than NO_DAEMON.
    let ctl_deadline = Instant::now() + Duration::from_secs(8);
    let mut daemon_up = false;
    while Instant::now() < ctl_deadline {
        if UnixStream::connect(root.dir.join("inst").join("daemon-ctl.sock")).is_ok() {
            daemon_up = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(daemon_up, "the daemon never came up for the race test");
    let launch_out = root.run(&["launch", "--json", "sh", "-c", "sleep 60"]);

    // Give the desktop a moment to settle, then the launched app must be alive.
    let mut alive = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Some(live) = root.live() {
            if !live.is_empty() {
                alive = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    let _ = start_handle.wait();
    assert!(
        alive,
        "a launch racing the replacement must not be lost (it must be alive); \
         launch={}",
        show(&launch_out)
    );
    drop(peer);
}

/// Review 13307 item 6 (deferred replace, UNATTENDED): a busy other-build
/// server is replaced at the first moment it owns no running app, with NO client
/// attached. The daemon's unattended accept tick (the 1 s `apphost_replace_pending`
/// wake) must pump the deferred replace. On 8f22ffc the deferred replace only ran
/// in `serve_client`, so with nobody attached it never fired and this test FAILS
/// (the RED signal for item 3).
#[test]
fn deferred_busy_server_is_replaced_once_idle_unattended() {
    let root = Root::new("deferred-unattended");
    let mut app = Command::new("sleep")
        .arg("120")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("sleep child");
    let app_pid = app.id();
    let busy = Arc::new(AtomicBool::new(true));
    let go_idle = Arc::new(AtomicBool::new(false));
    let peer = fake_busy_apphost(
        &root,
        Some("0.0.0-old".to_string()),
        app_pid,
        Arc::clone(&busy),
        Arc::clone(&go_idle),
        Arc::new(AtomicBool::new(false)),
        Duration::from_secs(45),
    );

    let out = root.run(&["start"]);
    assert!(out.status.success(), "start: {out:?}");
    // Busy: not replaced yet.
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(apphost_build(&root).as_deref(), Some("0.0.0-old"));

    // The app exits (busy -> idle). Nobody is attached to the daemon.
    busy.store(false, Ordering::SeqCst);
    go_idle.store(true, Ordering::SeqCst);
    let _ = app.kill();
    let _ = app.wait();

    let current = env!("CARGO_PKG_VERSION");
    let got = wait_build(&root, current, 30);
    assert_eq!(
        got.as_deref(),
        Some(current),
        "the deferred replace must fire unattended once the server is idle; got {got:?}"
    );
    drop(peer);
}

/// Review 13307 item 6 (deferred replace, ATTACHED): the same busy -> idle
/// deferred replace, but with a client attached to the daemon (so `serve_client`'s
/// render-loop pump runs). The server is replaced once idle. This is a regression
/// guard for the attached path (8f22ffc already pumped there).
#[test]
fn deferred_busy_server_is_replaced_once_idle_attached() {
    let root = Root::new("deferred-attached");
    let mut app = Command::new("sleep")
        .arg("120")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("sleep child");
    let app_pid = app.id();
    let busy = Arc::new(AtomicBool::new(true));
    let go_idle = Arc::new(AtomicBool::new(false));
    let peer = fake_busy_apphost(
        &root,
        Some("0.0.0-old".to_string()),
        app_pid,
        Arc::clone(&busy),
        Arc::clone(&go_idle),
        Arc::new(AtomicBool::new(false)),
        Duration::from_secs(45),
    );

    let out = root.run(&["start"]);
    assert!(out.status.success(), "start: {out:?}");
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(apphost_build(&root).as_deref(), Some("0.0.0-old"));

    // Attach a client to the daemon so serve_client's pump runs, and hold it
    // open. The client MUST read: serve_client writes a full repaint frame on
    // attach, and a client that never reads would block the daemon's `write_all`
    // once the socket buffer fills (stalling the very pump under test). A real
    // client always drains frames, so a frame-drainer mirrors real behaviour.
    let mut client = UnixStream::connect(root.daemon_sock()).expect("attach client");
    client.set_read_timeout(Some(Duration::from_millis(100))).ok();
    let drain_stop = Arc::new(AtomicBool::new(false));
    let drain_flag = Arc::clone(&drain_stop);
    let drainer = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while !drain_flag.load(Ordering::SeqCst) {
            match client.read(&mut buf) {
                Ok(0) => break,
                // A timeout is not a disconnect: the daemon simply has no frame
                // to send this instant. Keep draining until the flag is set.
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(_) => break,
                Ok(_) => {}
            }
        }
    });

    // The app exits (busy -> idle).
    busy.store(false, Ordering::SeqCst);
    go_idle.store(true, Ordering::SeqCst);
    let _ = app.kill();
    let _ = app.wait();

    let current = env!("CARGO_PKG_VERSION");
    let got = wait_build(&root, current, 30);
    assert_eq!(
        got.as_deref(),
        Some(current),
        "the attached deferred replace must fire once the server is idle; got {got:?}"
    );
    drain_stop.store(true, Ordering::SeqCst);
    let _ = drainer.join();
    // `client` moved into the drainer; joining closed the connection.
    drop(peer);
}

/// Review 13436 item A (STARTUP): a fake app server that answers nothing to
/// `ReplaceIfIdle` and removes its socket. The daemon's startup replace gets no
/// answer, so on 4ef748d `ensure_apphost` returns the DEAD handle and apps
/// cannot start until a reload. With the fix the daemon probes the socket, sees
/// it gone, treats the server as exited and brings up the current build, so a
/// launch must succeed. RED on 4ef748d: the launch fails (no live apphost).
#[test]
fn a_startup_replace_with_no_answer_still_bring_up_the_current_build() {
    let root = Root::new("vanish-startup");
    let requests = Arc::new(AtomicU64::new(0));
    // The fake keeps listening but its ReplaceIfIdle handler vanishes the socket
    // without answering. It must outlive the startup replace so `start` succeeds.
    let peer = fake_socket_vanishing_apphost(
        &root,
        "0.0.0-old".to_string(),
        Arc::clone(&requests),
        Duration::from_secs(30),
    );

    let out = root.run(&["start"]);
    assert!(out.status.success(), "start: {out:?}");

    // The daemon must have probed, seen the socket gone, and brought up the
    // current build: a launch must reach a live app server.
    let launch = root.run(&["launch", "--json", "sh", "-c", "sleep 60"]);
    let mut alive = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Some(live) = root.live() {
            if !live.is_empty() {
                alive = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    assert!(
        alive,
        "after a no-answer startup replace the daemon must bring up the current \
         build and accept a launch; launch={}",
        show(&launch)
    );
    // tsk-b7wpsh review 13573 item 3: the `requests` counter is counted but was
    // never checked. The startup replace asks ONCE (the vanishing fake answers no
    // reply, the daemon probes, sees the socket gone, brings up the current
    // build); it must not re-ask the dead handle afterwards. Assert exactly one.
    let n = requests.load(Ordering::SeqCst);
    assert_eq!(
        n, 1,
        "the startup no-answer replace must ask EXACTLY ONCE (it must not re-ask \
         the dead handle after bringing up the current build); got {n}"
    );
    drop(peer);
}

/// Review 13436 item A (DEFERRED): a no-answer replace reached through the
/// deferred pump. The server is another build and BUSY at startup, so
/// `ensure_apphost` keeps it (it answers `replaced: false`); the deferred pump
/// asks later, and the server removes its socket and closes WITHOUT answering.
/// The pump must probe the socket, see it gone, treat the server as exited and
/// bring up the current build, so a launch must succeed. RED on 4ef748d: the
/// pump strands on the dead handle and the launch fails.
#[test]
fn a_deferred_replace_with_no_answer_still_bring_up_the_current_build() {
    let root = Root::new("vanish-deferred");
    // A real `sleep` child stands in for the busy app the roster lists.
    let mut app = Command::new("sleep")
        .arg("120")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("sleep child");
    let app_pid = app.id();
    let busy = Arc::new(AtomicBool::new(true));
    let go_idle = Arc::new(AtomicBool::new(false));
    let vanish = Arc::new(AtomicBool::new(false));
    let peer = fake_busy_apphost(
        &root,
        Some("0.0.0-old".to_string()),
        app_pid,
        Arc::clone(&busy),
        Arc::clone(&go_idle),
        Arc::clone(&vanish),
        Duration::from_secs(40),
    );

    let out = root.run(&["start"]);
    assert!(out.status.success(), "start: {out:?}");
    // Busy: the startup replace is refused, the old build is kept.
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(apphost_build(&root).as_deref(), Some("0.0.0-old"));

    // The app exits (busy -> idle) and the server will vanish without answering
    // the pump's next request. Nobody is attached: the unattended tick pumps.
    busy.store(false, Ordering::SeqCst);
    go_idle.store(true, Ordering::SeqCst);
    vanish.store(true, Ordering::SeqCst);
    let _ = app.kill();
    let _ = app.wait();

    // The pump must probe, see the gone socket, and bring up the current build;
    // then a launch must reach a live app server.
    let current = env!("CARGO_PKG_VERSION");
    let mut alive = false;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if apphost_build(&root).as_deref() == Some(current) {
            alive = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    assert!(
        alive,
        "after a no-answer deferred replace the daemon must bring up the current \
         build; the apphost build never became the current one"
    );
    let launch = root.run(&["launch", "--json", "sh", "-c", "sleep 60"]);
    let mut launched = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Some(live) = root.live() {
            if !live.is_empty() {
                launched = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    assert!(
        launched,
        "after a no-answer deferred replace the daemon must accept a launch; \
         launch={}",
        show(&launch)
    );
    drop(peer);
}

/// A fake app server that ALWAYS reports another build and answers
/// `ReplaceIfIdle` with `replaced: true`, but KEEPS its socket (review 13573
/// item 1). So the daemon's bring-up connects back to it (still another build),
/// and a pump that does not stop after a completed replacement would ask again.
/// `requests` counts the `ReplaceIfIdle` requests it received, so the test can
/// assert the daemon asked exactly once.
fn fake_rebinding_other_build_apphost(
    root: &Root,
    build: String,
    requests: Arc<AtomicU64>,
    hold: Duration,
) -> std::thread::JoinHandle<()> {
    let listener = bind_fake(root);
    std::thread::spawn(move || {
        let deadline = Instant::now() + hold;
        while Instant::now() < deadline {
            let Ok((s, _)) = listener.accept() else {
                break;
            };
            let build = build.clone();
            let requests = Arc::clone(&requests);
            std::thread::spawn(move || serve_keep_another_build_conn(s, build, requests));
        }
    })
}

/// Serve one connection of the keep-another-build fake: roster (the given
/// build), then on `ReplaceIfIdle` count the request and answer `replaced:
/// true` WITHOUT exiting or releasing the socket, so the server is still there
/// (another build) for the daemon's next pass. `ListApps` gets an empty list.
fn serve_keep_another_build_conn(mut s: UnixStream, build: String, requests: Arc<AtomicU64>) {
    let roster = HostEvt::Roster { apps: vec![], proto: 11, build: Some(build) };
    if send(&mut s, &roster).is_err() {
        return;
    }
    s.set_read_timeout(Some(Duration::from_millis(80))).ok();
    let mut reader = BufReader::new(s.try_clone().unwrap());
    let hold_deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if Instant::now() > hold_deadline {
            break;
        }
        match recv::<HostReq, _>(&mut reader) {
            Ok(Some(HostReq::ReplaceIfIdle { req_id })) => {
                requests.fetch_add(1, Ordering::SeqCst);
                let _ = send(&mut s, &HostEvt::ReplaceResult { req_id, replaced: true, reason: None });
                let _ = s.flush();
                // Keep serving: the server does NOT exit and does NOT release the
                // socket, so it is still another build on the next pass.
            }
            Ok(Some(HostReq::ListApps)) => {
                let _ = send(&mut s, &HostEvt::AppList { apps: vec![] });
                let _ = s.flush();
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
    }
}

/// Review 13573 item 1 (RED on f82808c): the replace loop survives when a
/// desktop is ATTACHED. `serve_client` calls `pump_apphost_replace` every pass,
/// and the pump never read `replace_attempted` (only the unattended tick's
/// `apphost_replace_pending` did, which gates the tick, not the attached pump).
/// After a swap to a server that STILL reports another build,
/// `clear_replace_state` removed the backoff and `should_ask` is true, so the
/// pump asks again at once, every pass. The fake here always reports another
/// build and answers `replaced: true` but KEEPS its socket, so the daemon's
/// bring-up connects back to it (another build) and the loop would repeat. With
/// a client attached the request count must be EXACTLY ONE over well more than
/// the 5 s backoff. On f82808c it is several (the RED signal).
#[test]
fn a_replaced_to_another_build_server_is_asked_exactly_once_with_a_client_attached() {
    let root = Root::new("loop-attached");
    let requests = Arc::new(AtomicU64::new(0));
    let peer = fake_rebinding_other_build_apphost(
        &root,
        "0.0.0-old".to_string(),
        Arc::clone(&requests),
        Duration::from_secs(45),
    );

    let out = root.run(&["start"]);
    assert!(out.status.success(), "start: {out:?}");

    // Attach a client so `serve_client`'s pump runs: the attached path is where
    // the loop survived on f82808c. The client must read frames (the daemon
    // writes a full repaint on attach), so a frame drainer mirrors a real client.
    let mut client = UnixStream::connect(root.daemon_sock()).expect("attach client");
    client.set_read_timeout(Some(Duration::from_millis(100))).ok();
    let drain_stop = Arc::new(AtomicBool::new(false));
    let drain_flag = Arc::clone(&drain_stop);
    let drainer = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while !drain_flag.load(Ordering::SeqCst) {
            match client.read(&mut buf) {
                Ok(0) => break,
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(_) => break,
                Ok(_) => {}
            }
        }
    });

    // Wait well more than the 5 s backoff so a looping pump would ask several
    // more times (each ask is a full replace cycle here).
    std::thread::sleep(Duration::from_secs(16));

    let n = requests.load(Ordering::SeqCst);
    assert_eq!(
        n, 1,
        "a server that still reports another build after a replacement must be \
         asked EXACTLY ONCE (the pump must stop after the first completed \
         replacement); got {n} requests over 16 s with a client attached"
    );

    drain_stop.store(true, Ordering::SeqCst);
    let _ = drainer.join();
    drop(peer);
}

/// A busy other-build app server that, once the test makes it idle, answers
/// `ReplaceIfIdle` with `replaced: true`, then RE-BINDS a current-build listener
/// on the same socket path (review 13573 item 2). This is the stranding the
/// review describes: the daemon's own connection to the old server is dead, but
/// the path now accepts (the "late server" the supervisor started). On f82808c
/// the pump asks the dead handle, gets `None`, sees `socket_accepts` true and
/// keeps the dead handle, so apps cannot start until a reload (the RED signal).
/// With the fix the pump marks a bring-up owed once the old server exited, then
/// adopts the server on the path and accepts a launch without a reload. The test
/// drives the rebind by flipping `rebind` after the first replace answer.
fn fake_busy_then_adopt_apphost(
    root: &Root,
    app_pid: u32,
    busy: Arc<AtomicBool>,
    go_idle: Arc<AtomicBool>,
    hold: Duration,
) -> std::thread::JoinHandle<()> {
    let listener = bind_fake(root);
    let sock = root.apphost_sock();
    std::thread::spawn(move || {
        let deadline = Instant::now() + hold;
        while Instant::now() < deadline {
            let Ok((s, _)) = listener.accept() else {
                break;
            };
            let sock = sock.clone();
            let busy = Arc::clone(&busy);
            let go_idle = Arc::clone(&go_idle);
            std::thread::spawn(move || serve_busy_then_adopt_conn(s, app_pid, busy, go_idle, sock));
        }
    })
}

/// Serve one connection of the busy-then-adopt fake. While busy it lists the
/// running app and answers `replaced: false`; once `go_idle` flips it answers
/// `replaced: true`, then removes its socket and leaves a DIRECTORY there so the
/// daemon's FIRST bring-up fails (the replacement apphost cannot bind, the
/// connect is refused). The test then removes the directory and starts a real
/// current-build app server; the daemon must adopt it. Each connection is served
/// on its own thread; the listener thread ends with the hold.
fn serve_busy_then_adopt_conn(
    mut s: UnixStream,
    app_pid: u32,
    busy: Arc<AtomicBool>,
    go_idle: Arc<AtomicBool>,
    sock: PathBuf,
) {
    let roster_apps = if busy.load(Ordering::SeqCst) {
        vec![RosterEntry { app: 1, meta: vec![], pid: Some(app_pid) }]
    } else {
        vec![]
    };
    let roster = HostEvt::Roster { apps: roster_apps, proto: 11, build: Some("0.0.0-old".to_string()) };
    if send(&mut s, &roster).is_err() {
        return;
    }
    s.set_read_timeout(Some(Duration::from_millis(80))).ok();
    let mut reader = BufReader::new(s.try_clone().unwrap());
    let hold_deadline = Instant::now() + Duration::from_secs(60);
    let mut gone_sent = false;
    while Instant::now() < hold_deadline {
        if !gone_sent && go_idle.load(Ordering::SeqCst) {
            let _ = send(&mut s, &HostEvt::Gone { app: 1, exit: None });
            let _ = s.flush();
            gone_sent = true;
        }
        match recv::<HostReq, _>(&mut reader) {
            Ok(Some(HostReq::ReplaceIfIdle { req_id })) => {
                if go_idle.load(Ordering::SeqCst) {
                    // Answer replaced:true, then obstruct the first bring-up:
                    // remove this socket and leave a DIRECTORY so the replacement
                    // apphost cannot bind (EADDRINUSE) and the connect is refused
                    // (ECONNREFUSED). The daemon marks a bring-up owed; the test
                    // clears the obstruction and starts a real server.
                    let _ = send(
                        &mut s,
                        &HostEvt::ReplaceResult { req_id, replaced: true, reason: None },
                    );
                    let _ = s.flush();
                    drop(s);
                    let _ = std::fs::remove_file(&sock);
                    let _ = std::fs::create_dir(&sock);
                    break;
                } else {
                    let _ = send(
                        &mut s,
                        &HostEvt::ReplaceResult {
                            req_id,
                            replaced: false,
                            reason: Some("running app".into()),
                        },
                    );
                    let _ = s.flush();
                }
            }
            Ok(Some(HostReq::ListApps)) => {
                let apps = if busy.load(Ordering::SeqCst) {
                    vec![AppListEntry {
                        app: 1,
                        cmd: "sleep".into(),
                        args: vec!["120".into()],
                        pid: Some(app_pid),
                        cols: 80,
                        rows: 24,
                        age_secs: 1,
                        alive: true,
                        meta: vec![],
                        title: None,
                        cwd: None,
                        viewers: 0,
                    }]
                } else {
                    vec![]
                };
                let _ = send(&mut s, &HostEvt::AppList { apps });
                let _ = s.flush();
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
    }
}

/// An attached desktop that measures how long a resize waits for its repaint.
struct Desktop {
    s: UnixStream,
    repaints: std::sync::mpsc::Receiver<i32>,
    w: i32,
}

impl Desktop {
    fn attach(root: &Root) -> Desktop {
        let s = UnixStream::connect(root.daemon_sock()).expect("attach client");
        let frames = s.try_clone().unwrap();
        // Only a full repaint counts, by its width: ordinary frames keep coming
        // even when a resize is not handled.
        let (seen, repaints) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(frames).lines() {
                let Ok(line) = line else { break };
                let f: tuiui::protocol::FrameMsg = serde_json::from_str(&line).expect("a frame");
                if f.clear && seen.send(f.changes.iter().map(|c| c.x + 1).max().unwrap_or(0)).is_err() {
                    break;
                }
            }
        });
        repaints.recv_timeout(Duration::from_secs(20)).expect("the first repaint");
        Desktop { s, repaints, w: 90 }
    }

    /// The slowest repaint while resizing for `time`.
    fn worst_repaint(&mut self, time: Duration) -> Duration {
        let end = Instant::now() + time;
        let mut worst = Duration::ZERO;
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(300));
            self.w = if self.w == 119 { 90 } else { self.w + 1 };
            let sent = Instant::now();
            send(&mut self.s, &ClientMsg::Resize { w: self.w, h: 30 }).expect("send a resize");
            while self.repaints.recv_timeout(Duration::from_secs(60)).expect("a repaint in the end") != self.w {}
            worst = worst.max(sent.elapsed());
        }
        worst
    }
}

/// A repaint slower than this means the desktop waited for the app server: those
/// waits take 5 s and more, a repaint on a loaded machine up to about 1.6 s.
const USABLE: Duration = Duration::from_secs(3);

/// Start on a busy old server and attach. The app then ends, and the old server
/// exits for the replacement but leaves a DIRECTORY at the socket path, so every
/// bring-up fails until it is removed.
fn desktop_with_a_failing_bringup(root: &Root) -> Desktop {
    let mut app = Command::new("sleep")
        .arg("120")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("sleep child");
    let busy = Arc::new(AtomicBool::new(true));
    let go_idle = Arc::new(AtomicBool::new(false));
    // Its thread ends with its hold time.
    let _peer = fake_busy_then_adopt_apphost(
        root,
        app.id(),
        Arc::clone(&busy),
        Arc::clone(&go_idle),
        Duration::from_secs(90),
    );
    let out = root.run(&["start"]);
    assert!(out.status.success(), "start: {out:?}");
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(apphost_build(root).as_deref(), Some("0.0.0-old"), "a busy server is kept");

    let desktop = Desktop::attach(root);
    busy.store(false, Ordering::SeqCst);
    go_idle.store(true, Ordering::SeqCst);
    let _ = app.kill();
    let _ = app.wait();
    let sock = root.apphost_sock();
    let deadline = Instant::now() + Duration::from_secs(25);
    while !sock.is_dir() {
        assert!(Instant::now() < deadline, "the old server was never asked to exit");
        std::thread::sleep(Duration::from_millis(20));
    }
    desktop
}

/// Start a real app server and wait until the daemon has an app on it, without a
/// reload. `ask`: launch one, instead of waiting for one asked for earlier.
fn a_late_server_is_adopted(root: &Root, ask: bool) {
    let mut late = root.spawn(&["--apphost"]);
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut launch = None;
    while !root.live().is_some_and(|l| !l.is_empty()) {
        assert!(
            Instant::now() < deadline,
            "the daemon must adopt the server that appears later; launch={}",
            launch.as_ref().map(show).unwrap_or_default()
        );
        if ask {
            launch = Some(root.run(&["launch", "--json", "sh", "-c", "sleep 60"]));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let _ = late.kill();
    let _ = late.wait();
}

/// A failed bring-up holds nothing up, the first one included, leaves no dead
/// process behind, and the daemon adopts a server that appears later. An app
/// launched while there was none opens in it.
#[test]
fn a_failed_bringup_adopts_a_server_that_appears_later() {
    let root = Root::new("stranded-bringup");
    let daemon = {
        let mut desktop = desktop_with_a_failing_bringup(&root);
        let launch = ClientMsg::Launch {
            name: "early".into(),
            command: "sh".into(),
            args: vec!["-c".into(), "sleep 60".into()],
            cwd: None,
            maximized: false,
            answers: vec![],
            answer_timeout: 0,
        };
        send(&mut desktop.s, &launch).expect("send a launch");
        let worst = desktop.worst_repaint(Duration::from_secs(16));
        assert!(worst < USABLE, "a repaint waited {worst:?} for a failing bring-up");
        tuiui::peercred::peer_pid(&desktop.s).expect("daemon pid")
    };
    // `ps` prints a dead process nobody waited for with state Z.
    let dead = || {
        let o = Command::new("ps").args(["-A", "-o", "ppid=,stat="]).output().expect("ps");
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter(|l| {
                let mut f = l.split_whitespace();
                f.next() == Some(&daemon.to_string()) && f.next().is_some_and(|s| s.starts_with('Z'))
            })
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    while dead() > 0 {
        assert!(Instant::now() < deadline, "{} dead app servers were never waited for", dead());
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = std::fs::remove_dir(root.apphost_sock());
    a_late_server_is_adopted(&root, false);
}

/// A listener at the socket path that is not a working app server (it says
/// nothing, or closes at once) neither freezes the desktop nor counts as the
/// replacement.
#[test]
fn a_server_without_a_roster_is_not_adopted() {
    let root = Root::new("no-roster");
    let mut desktop = desktop_with_a_failing_bringup(&root);
    let sock = root.apphost_sock();
    for silent in [true, false] {
        let _ = std::fs::remove_dir(&sock);
        let _ = std::fs::remove_file(&sock);
        let Ok(l) = UnixListener::bind(&sock) else { panic!("the path was taken") };
        l.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            let mut held = Vec::new();
            while !stopped.load(Ordering::SeqCst) {
                match l.accept() {
                    Ok((s, _)) if silent => held.push(s),
                    _ => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        let worst = desktop.worst_repaint(Duration::from_secs(12));
        // Block the path again before the next listener.
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::create_dir(&sock);
        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
        assert!(worst < USABLE, "a repaint waited {worst:?} for a server that sends no roster (silent: {silent})");
    }
    drop(desktop);
    let _ = std::fs::remove_dir(&sock);
    a_late_server_is_adopted(&root, true);
}
