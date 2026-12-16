use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_tuiui");
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn run(args: &[&str]) -> std::process::Output {
    Command::new(BIN)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("failed to run tuiui {args:?}: {e}"))
}

#[test]
fn version_prints_package_version() {
    for args in [["--version"], ["-V"], ["version"]] {
        let out = run(&args);
        assert!(
            out.status.success(),
            "tuiui {args:?} exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert_eq!(line, format!("tuiui {VERSION}"));
    }
}

#[test]
fn version_json_has_three_keys() {
    let out = run(&["version", "--json"]);
    assert!(out.status.success());
    let doc: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("version --json is not valid JSON");
    assert_eq!(doc["version"], VERSION);
    assert!(doc.get("client_proto").is_some());
    assert!(doc.get("apphost_proto").is_some());
}

#[test]
fn version_rejects_unknown_args() {
    // `tuiui version` takes only `--json`; anything else is a usage error (2).
    for args in [
        &["version", "--foo"][..],
        &["version", "--json", "--foo"][..],
        &["--version", "--foo"][..],
        &["-V", "--foo"][..],
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "tuiui {args:?}: {:?}", out.status);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("usage: tuiui version [--json]"),
            "tuiui {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn version_piped_to_closed_reader_exits_quietly() {
    // `head -c0` closes the pipe immediately, so tuiui's stdout write hits EPIPE.
    let mut head = Command::new("head")
        .arg("-c0")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn head");
    let out = Command::new(BIN)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(head.stdin.take().unwrap())
        .stderr(Stdio::piped())
        .output()
        .expect("run tuiui --version");
    let _ = head.wait();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("panicked"), "{err}");
    assert!(
        out.status.code() == Some(0) || out.status.code() == Some(141),
        "{:?}",
        out.status
    );
}
