//! Integration tests for `tuiui bridge`.
//!
//! Each test runs the real binary against a private HOME / XDG_RUNTIME_DIR /
//! USER so it never touches a real session, mirroring `tests/start_tests.rs`.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

struct Env {
    root: std::path::PathBuf,
    user: String,
}

impl Env {
    fn new(tag: &str) -> Env {
        let user = format!("br{}{}", std::process::id(), tag);
        let root = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("bridge-{user}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("xdg")).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join("xdg"), std::fs::Permissions::from_mode(0o700)).unwrap();
        Env { root, user }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        c.args(args)
            .env("XDG_RUNTIME_DIR", self.root.join("xdg"))
            .env("HOME", self.root.join("home"))
            .env("USER", &self.user)
            .env_remove("TUIUI_DEBUG")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.cmd(args).output().expect("run tuiui")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.cmd(&["kill"]).output();
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn start(env: &Env) {
    let out = env.run(&["start"]);
    assert!(out.status.success(), "start failed: {out:?}");
}

/// Launch `args` and return the new app id. `launch` waits for the app to
/// appear in `ps` before it prints the id.
fn launch_app(env: &Env, args: &[&str]) -> u64 {
    let mut argv = vec!["launch"];
    argv.extend_from_slice(args);
    let out = env.run(&argv);
    assert!(out.status.success(), "launch {:?} failed: {out:?}", args);
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .last()
        .unwrap()
        .parse::<u64>()
        .expect("launch printed an app id")
}

fn capture(env: &Env, app: u64) -> String {
    let out = env.run(&["capture", &app.to_string()]);
    assert!(out.status.success(), "capture {app} failed: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn ps_row(env: &Env, app: u64) -> Value {
    let out = env.run(&["ps", "--json"]);
    let doc: Value = serde_json::from_slice(&out.stdout).expect("ps --json");
    doc["apps"]
        .as_array()
        .and_then(|arr| arr.iter().find(|v| v["id"] == app))
        .cloned()
        .expect("app present in ps")
}

/// True when a stdout line is a `HostEvt::Frame` for `app`.
fn is_frame_for_app(line: &str, app: u64) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { return false };
    v.get("Frame")
        .and_then(|f| f.get("app"))
        .and_then(|a| a.as_u64())
        == Some(app)
}

/// Read every line from `stdout` until EOF, bounded by a timeout so a hung
/// bridge cannot hang the test forever.
fn read_stdout(stdout: impl Read + Send + 'static, timeout: Duration) -> Vec<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = String::new();
        let mut reader = BufReader::new(stdout);
        while reader.read_line(&mut buf).unwrap_or(0) > 0 {
            out.push(std::mem::take(&mut buf));
        }
        let _ = tx.send(out);
    });
    rx.recv_timeout(timeout).unwrap_or_default()
}

/// Spawn `tuiui bridge --app <app> --read-only` with piped stdio, write the
/// given request lines to stdin, then close stdin and collect stdout/stderr.
/// Returns (stdout lines, stderr, exit status).
fn run_read_only_bridge(
    env: &Env,
    app: u64,
    requests: &[&str],
) -> (Vec<String>, String, std::process::ExitStatus) {
    let mut child = env
        .cmd(&["bridge", "--app", &app.to_string(), "--read-only"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bridge");
    let mut stdin = child.stdin.take().expect("bridge stdin");
    for line in requests {
        writeln!(stdin, "{line}").expect("write bridge stdin");
    }
    drop(stdin); // stdin EOF: detach

    let stdout = child.stdout.take().expect("bridge stdout");
    let stderr = child.stderr.take().expect("bridge stderr");
    let stdout_lines = read_stdout(stdout, Duration::from_secs(10));
    let stderr_lines = read_stdout(stderr, Duration::from_secs(10));

    let output = child.wait_with_output().expect("wait bridge");
    assert!(
        output.status.success(),
        "bridge did not exit cleanly after stdin EOF; stdout={stdout_lines:?}"
    );

    let stderr = stderr_lines.join("");
    (stdout_lines, stderr, output.status)
}

#[test]
fn read_only_bridge_leaves_app_a_untouched_and_no_b_frames() {
    let env = Env::new("ro");
    start(&env);
    let a = launch_app(&env, &["sleep", "60"]);
    let b = launch_app(&env, &["sleep", "60"]);

    let before_screen = capture(&env, a);
    let before_row = ps_row(&env, a);

    // Destructive / cross-app requests that must all be dropped.
    let requests = &[
        r#"{"Input":{"app":A,"bytes":[104]}}"#,
        r#"{"Resize":{"app":A,"cols":999,"rows":999}}"#,
        r#"{"Kill":{"app":A}}"#,
        r#"{"Shutdown":{}}"#,
        r#"{"Watch":{"apps":[B]}}"#,
    ];
    let requests: Vec<String> = requests
        .iter()
        .map(|s| s.replace("A", &a.to_string()).replace("B", &b.to_string()))
        .collect();
    let requests: Vec<&str> = requests.iter().map(String::as_str).collect();

    let (stdout, stderr, status) = run_read_only_bridge(&env, a, &requests);

    // The bridge must detach and exit once stdin closes; it must never hang.
    assert!(status.success(), "bridge exited non-zero: stderr={stderr}");
    assert!(!stderr.contains("panicked"), "bridge panicked: {stderr}");

    // No frame for app B may ever reach stdout: Watch[B] is dropped and the
    // bridge only ever subscribes to app A.
    assert!(
        !stdout.iter().any(|line| is_frame_for_app(line, b)),
        "a frame for app B appeared on bridge stdout: {stdout:?}"
    );

    // App A is untouched: screen, size and liveness unchanged.
    let after_screen = capture(&env, a);
    let after_row = ps_row(&env, a);
    assert_eq!(after_screen, before_screen, "read-only bridge changed app {a}'s screen");
    assert_eq!(after_row["cols"], before_row["cols"], "read-only bridge changed app {a}'s cols");
    assert_eq!(after_row["rows"], before_row["rows"], "read-only bridge changed app {a}'s rows");
    assert_eq!(after_row["alive"], before_row["alive"], "read-only bridge changed app {a}'s liveness");

    // The apphost still answers `tuiui ps`.
    let out = env.run(&["ps"]);
    assert!(out.status.success(), "apphost no longer answers ps: {out:?}");
}

#[test]
fn interactive_input_reaches_app() {
    let env = Env::new("in");
    start(&env);
    let a = launch_app(&env, &["cat"]);

    let before_screen = capture(&env, a);

    let mut child = env
        .cmd(&["bridge", "--app", &a.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bridge");
    let mut stdin = child.stdin.take().expect("bridge stdin");
    use std::io::Write;
    let line = format!(
        r#"{{"Input":{{"app":{},"bytes":[104,101,108,108,111,10]}}}}"#,
        a
    );
    writeln!(stdin, "{line}").expect("write bridge stdin");
    drop(stdin); // stdin EOF: detach

    let stdout = child.stdout.take().expect("bridge stdout");
    let _ = read_stdout(stdout, Duration::from_secs(10));
    let output = child.wait_with_output().expect("wait bridge");
    assert!(output.status.success(), "bridge exited non-zero");

    // The typed input must reach app A and appear on its screen.
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut seen = false;
    while Instant::now() < deadline {
        if capture(&env, a).contains("hello") {
            seen = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        seen,
        "interactive Input did not reach app {a}; before screen: {before_screen:?}"
    );
    assert_ne!(capture(&env, a), before_screen, "app {a}'s screen did not change after Input");
}
