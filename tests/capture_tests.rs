//! End-to-end tests for `tuiui capture <app-id> [--lines N] [--json].
//!
//! Spawns a private `tuiui --apphost`, hosts an app that prints 100 numbered
//! lines, then exercises the `capture` CLI against it. Each test gets its own
//! apphost socket dir (via `XDG_RUNTIME_DIR`) so tests never collide with a
//! running desktop apphost or each other.

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tuiui::apphost::proto::{self, HostEvt, HostReq};
use tuiui::protocol::apphost_socket_path;

fn tuiui_bin() -> std::path::PathBuf {
    std::env::var("CARGO_BIN_EXE_tuiui")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("tuiui"))
}

/// Isolated apphost for one test; killed when it drops.
struct Apphost(std::process::Child);
impl Drop for Apphost {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_apphost() -> Apphost {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos();
    let tmp = std::env::temp_dir().join(format!("tuiui-cap-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    // Both this process and the child must agree on the socket dir.
    std::env::set_var("XDG_RUNTIME_DIR", &tmp);
    let mut child = Command::new(tuiui_bin())
        .arg("--apphost")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn `tuiui --apphost`");
    let path = apphost_socket_path();
    let mut connected = false;
    for _ in 0..200 {
        if UnixStream::connect(&path).is_ok() {
            connected = true;
            break;
        }
        if child.try_wait().unwrap().is_some() {
            panic!("apphost exited early");
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(connected, "apphost socket never accepted at {path:?}");
    Apphost(child)
}

/// Open a connection, drain the roster, and return (stream, reader).
fn apphost_conn() -> (UnixStream, BufReader<UnixStream>) {
    let path = apphost_socket_path();
    let stream = UnixStream::connect(&path).expect("connect to apphost");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let r = BufReader::new(stream.try_clone().expect("clone stream"));
    match proto::recv::<HostEvt, _>(&mut r).expect("roster") {
        HostEvt::Roster { .. } => {}
        e => panic!("expected roster, got {e:?}"),
    }
    (stream, r)
}

/// Read events until `pred` matches, dropping everything else (frames, etc.).
fn drain_until<F>(r: &mut BufReader<UnixStream>, mut pred: F) -> HostEvt
where
    F: FnMut(&HostEvt) -> bool,
{
    loop {
        match proto::recv::<HostEvt, _>(r) {
            Ok(Some(e)) if pred(&e) => return e,
            Ok(Some(_)) => continue,
            Ok(None) => panic!("apphost closed before replying"),
            Err(e) => panic!("apphost read error: {e}"),
        }
    }
}

/// Spawn `seq 1 100; sleep 30` and return its app id.
fn spawn_app() -> u64 {
    let (mut stream, mut r) = apphost_conn();
    proto::send(&mut stream, &HostReq::Watch { apps: vec![] }).unwrap();
    proto::send(
        &mut stream,
        &HostReq::Spawn {
            req_id: 1,
            cmd: "sh".into(),
            args: vec!["-c".into(), "seq 1 100; sleep 30".into()],
            cwd: None,
            cols: 80,
            rows: 24,
        },
    )
    .unwrap();
    match drain_until(&mut r, |e| matches!(e, HostEvt::Spawned { .. })) {
        HostEvt::Spawned { app, .. } => app,
        _ => unreachable!(),
    }
}

/// Wait until the app's buffer holds at least 100 lines.
fn wait_total(app: u64) {
    for _ in 0..200 {
        let (mut stream, mut r) = apphost_conn();
        proto::send(
            &mut stream,
            &HostReq::ReadText { req_id: 9, app, from: 0, count: 1, from_end: false },
        )
        .unwrap();
        match drain_until(&mut r, |e| matches!(e, HostEvt::Text { .. })) {
            HostEvt::Text { total, .. } => {
                if total >= 100 {
                    return;
                }
            }
            _ => unreachable!(),
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("app never printed 100 lines");
}

fn capture(args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(tuiui_bin());
    cmd.arg("capture");
    for a in args {
        cmd.arg(a);
    }
    cmd.output().expect("run `tuiui capture`")
}

#[test]
fn capture_last_n_lines() {
    let _apphost = start_apphost();
    let app = spawn_app();
    wait_total(app);

    let out = capture(&[&app.to_string(), "--lines", "5"]);
    assert!(
        out.status.success(),
        "capture --lines 5 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text, "96\n97\n98\n99\n100\n", "last 5 lines ending at the bottom of the screen");
}

#[test]
fn capture_default_is_at_most_rows() {
    let _apphost = start_apphost();
    let app = spawn_app();
    wait_total(app);

    let out = capture(&[&app.to_string()]);
    assert!(out.status.success(), "capture failed: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() <= 24, "default returns at most rows lines, got {}", lines.len());
    assert_eq!(lines.last(), Some(&"100"), "default ends at the bottom of the screen");
}

#[test]
fn capture_json() {
    let _apphost = start_apphost();
    let app = spawn_app();
    wait_total(app);

    let out = capture(&[&app.to_string(), "--lines", "5", "--json"]);
    assert!(out.status.success(), "capture --json failed: {}", String::from_utf8_lossy(&out.stderr));
    let doc: serde_json::Value =
        serde_json::from_str(&String::from_utf8(out.stdout).unwrap()).expect("valid JSON");
    assert_eq!(doc.get("app").and_then(|v| v.as_u64()), Some(app));
    let lines = doc.get("lines").and_then(|v| v.as_array()).expect("lines array");
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[4], serde_json::json!("100"));
}

#[test]
fn capture_unknown_app_exits_1() {
    let _apphost = start_apphost();
    let out = capture(&["999999"]);
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(1), "unknown app exits 1");
}
