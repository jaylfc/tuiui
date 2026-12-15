//! Scripting tuiui: CLI subcommands must never block on a TTY.
//!
//! These tests spawn the real `tuiui` binary with stdin redirected (not a
//! terminal) and no daemon/apphost running, reproducing the `incus exec` /
//! `su -c` scenario where `tuiui ps`/`msg`/`launch` used to hang.

use std::process::{Command, Stdio};
use std::time::Instant;

const BIN: &str = env!("CARGO_BIN_EXE_tuiui");

fn run_stdin_null(args: &[&str]) -> std::process::Output {
    Command::new(BIN)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("failed to run tuiui {args:?}: {e}"))
}

/// (a) A socket-driven subcommand with stdin not a TTY and no daemon must
/// return quickly with a non-zero exit (it must not wait on a terminal).
#[test]
fn ps_without_tty_and_no_daemon_exits_non_zero_quickly() {
    let start = Instant::now();
    let out = run_stdin_null(&["ps"]);
    let elapsed = start.elapsed();
    assert!(
        elapsed.as_secs() < 5,
        "tuiui ps took {elapsed:?} with stdin not a TTY and no daemon"
    );
    assert!(
        !out.status.success(),
        "tuiui ps should exit non-zero with no apphost; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// (b) Bare `tuiui attach` without a TTY exits 2 with a clear message.
#[test]
fn attach_without_tty_exits_2_with_message() {
    let out = run_stdin_null(&["attach"]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("tuiui: needs a terminal (stdin is not a TTY)"),
        "unexpected stderr: {stderr}"
    );
}

/// (c-adjacent) `tuiui open` without a TTY also exits 2 with the message.
#[test]
fn open_without_tty_exits_2_with_message() {
    let out = run_stdin_null(&["open"]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("tuiui: needs a terminal (stdin is not a TTY)"),
        "unexpected stderr: {stderr}"
    );
}

/// Bare `tuiui` without a TTY exits 2 with the message.
#[test]
fn bare_without_tty_exits_2_with_message() {
    let out = run_stdin_null(&[]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("tuiui: needs a terminal (stdin is not a TTY)"),
        "unexpected stderr: {stderr}"
    );
}
