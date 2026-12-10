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
