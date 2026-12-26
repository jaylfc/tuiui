//! The Antigravity CLI (`agy`) installs itself to `~/.local/bin`, which a
//! non-login shell (e.g. tuiui started inside a container) often lacks on
//! `$PATH`. tuiui must still list it in the launcher and launch it.
//!
//! One test in its own file: it rewrites HOME and PATH for this process.

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

#[test]
fn agy_in_home_local_bin_is_detected_and_launches() {
    let root = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("agy-detect");
    let _ = std::fs::remove_dir_all(&root);
    let bin = root.join("home/.local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let agy = bin.join("agy");
    std::fs::write(&agy, "#!/bin/sh\necho AGY-FAKE-OK\nsleep 3\n").unwrap();
    std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();

    // ~/.local/bin deliberately NOT on PATH.
    std::env::set_var("HOME", root.join("home"));
    std::env::set_var("PATH", "/usr/bin:/bin");

    tuiui::catalog::refresh_installed();
    let entries = tuiui::catalog::detect_installed();
    let e = entries
        .iter()
        .find(|e| e.name == "Antigravity CLI")
        .expect("Antigravity CLI listed when agy is in ~/.local/bin");
    assert_eq!(e.command, "agy");
    assert_eq!(e.category.as_deref(), Some("AI"));

    // Launching the bare name must find the same binary.
    let app = tuiui::ptyhost::AppInstance::spawn(&e.command, &e.args, 40, 5, None, None, None).expect("spawn agy");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen = String::new();
    while Instant::now() < deadline {
        let buf = app.snapshot();
        seen = (0..buf.height())
            .map(|y| (0..buf.width()).filter_map(|x| buf.get(x, y).map(|c| c.ch)).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        if seen.contains("AGY-FAKE-OK") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(seen.contains("AGY-FAKE-OK"), "fake agy did not run; screen was:\n{seen}");
    let _ = std::fs::remove_dir_all(&root);
}
