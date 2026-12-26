//! An app must not see the tmux the app server was started from (tsk-gc6tll).
//! The real app server, in its own instance, the way `idle_guard_tests` starts
//! one. `TMUX` and `TMUX_PANE` are set on that process only.

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tuiui::apphost::proto::{recv, send, HostEvt, HostReq};

/// What the app prints: `[][]` when both variables are unset. One that is set,
/// even to nothing, prints `set`.
const SCRIPT: &str = r#"echo "[${TMUX+set}][${TMUX_PANE+set}]"; sleep 30"#;

struct Root {
    dir: PathBuf,
}

impl Root {
    fn new() -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("tmux-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["home", "tmp", "cfg", "inst"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        use std::os::unix::fs::PermissionsExt;
        for d in ["home", "tmp", "cfg", "inst"] {
            std::fs::set_permissions(dir.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Root { dir }
    }

    fn inst(&self) -> PathBuf {
        self.dir.join("inst")
    }

    /// `--apphost` for this instance. The tmux variables are on this command
    /// alone, never on the test process.
    fn apphost(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        c.arg("--instance")
            .arg(self.inst())
            .arg("--apphost")
            .env("HOME", self.dir.join("home"))
            .env("TMPDIR", self.dir.join("tmp"))
            .env("XDG_CONFIG_HOME", self.dir.join("cfg"))
            .env("TMUX", "/x/y,1,0")
            .env("TMUX_PANE", "%7")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("TUIUI_DEBUG")
            .stdin(Stdio::null());
        c
    }
}

/// The app server this test started. Drop stops that pid, and the process
/// group of each app it spawned, then removes the private root.
struct Host {
    child: Child,
    dir: PathBuf,
    apps: Vec<u32>,
}

impl Drop for Host {
    fn drop(&mut self) {
        for pid in &self.apps {
            // SAFETY: SIGKILL to the process group of an app this test's
            // server started. That child is the PTY session leader, so the
            // group is the shell and the sleep it runs.
            unsafe { libc::kill(-(*pid as i32), libc::SIGKILL) };
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn wait_socket(path: &Path, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if UnixStream::connect(path).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the socket {path:?} never came up");
}

/// One connection to the app server. A reader thread keeps the socket drained
/// so a full kernel buffer cannot stall the server.
struct Conn {
    w: UnixStream,
    events: std::sync::mpsc::Receiver<HostEvt>,
}

impl Conn {
    fn open(path: &Path) -> Self {
        let w = UnixStream::connect(path).expect("the app server socket");
        let read = w.try_clone().expect("clone the socket");
        let (tx, events) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut r = BufReader::new(read);
            while let Ok(Some(e)) = recv::<HostEvt, _>(&mut r) {
                if tx.send(e).is_err() {
                    break;
                }
            }
        });
        Conn { w, events }
    }

    fn send(&mut self, req: &HostReq) {
        send(&mut self.w, req).expect("send to the app server");
    }

    fn next<T>(&self, what: &str, mut pick: impl FnMut(&HostEvt) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let evt = self.events.recv_timeout(left).unwrap_or_else(|e| panic!("{what}: {e}"));
            if let Some(v) = pick(&evt) {
                return v;
            }
        }
    }
}

fn note(host: &mut Host, pid: Option<u32>) {
    if let Some(pid) = pid {
        host.apps.push(pid);
    }
}

/// Non-empty lines, which is what the app printed.
fn shown(lines: &[String]) -> String {
    lines.iter().filter(|l| !l.is_empty()).cloned().collect::<Vec<_>>().join("\n")
}

/// The app's text once it has printed something.
fn text_of(c: &mut Conn, app: u64) -> String {
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut n = 0u64;
    let mut last = String::new();
    while Instant::now() < deadline {
        n += 1;
        let req_id = 100 + n;
        c.send(&HostReq::ReadText { req_id, app, from: 0, count: 40 });
        let lines = c.next("the app's text", |e| match e {
            HostEvt::Text { req_id: id, lines, .. } if *id == req_id => Some(lines.clone()),
            _ => None,
        });
        last = shown(&lines);
        if !last.is_empty() {
            return last;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    panic!("the app printed nothing; last: {last:?}");
}

fn spawn_app(c: &mut Conn, host: &mut Host) -> u64 {
    c.send(&HostReq::Spawn {
        req_id: 1,
        cmd: "sh".into(),
        args: vec!["-c".into(), SCRIPT.into()],
        cwd: None,
        cols: 80,
        rows: 24,
        env: vec![],
        tmux: None,
    });
    let (app, pid) = c.next("the spawn", |e| match e {
        HostEvt::Spawned { req_id: 1, app, pid } => Some((*app, *pid)),
        HostEvt::SpawnFailed { req_id: 1, error } => panic!("spawn failed: {error}"),
        _ => None,
    });
    note(host, pid);
    app
}

/// Same command again, in the same window. Respawn goes through `spawn_waking`.
fn respawn_app(c: &mut Conn, host: &mut Host, app: u64) {
    c.send(&HostReq::Respawn {
        req_id: 2,
        app,
        cmd: Some("sh".into()),
        args: Some(vec!["-c".into(), SCRIPT.into()]),
        cwd: None,
        env: vec![],
        tmux: None,
    });
    let pid = c.next("the respawn", |e| match e {
        HostEvt::Respawned { req_id: 2, app: a, pid } if *a == app => Some(*pid),
        HostEvt::SpawnFailed { req_id: 2, error } => panic!("respawn failed: {error}"),
        _ => None,
    });
    note(host, pid);
}

#[test]
fn an_app_does_not_inherit_tmux() {
    let root = Root::new();
    let sock = root.inst().join("apphost.sock");
    let child = root.apphost().spawn().expect("spawn the app server");
    let mut host = Host { child, dir: root.dir, apps: Vec::new() };
    wait_socket(&sock, 8);
    let mut c = Conn::open(&sock);

    let app = spawn_app(&mut c, &mut host);
    assert_eq!(text_of(&mut c, app), "[][]");

    respawn_app(&mut c, &mut host, app);
    assert_eq!(text_of(&mut c, app), "[][]");
}
