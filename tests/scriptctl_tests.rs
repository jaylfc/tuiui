//! Scripting-safety tests for `tuiui` CLI subcommands when stdin is not a TTY
//! (e.g. `incus exec <ct> -- su - taos -c "tuiui ps"` with `</dev/null`).
//!
//! Rule: bare `tuiui` / `open` / `attach` need a real terminal and exit 2
//! without one; every other subcommand keeps working over sockets, all of
//! which are timeboxed so none can hang waiting on a peer that never answers.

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

/// A non-TTY `tuiui ps` with no daemon running must return within 5s and exit
/// non-zero (it must not block waiting on the apphost socket forever).
#[test]
fn ps_without_daemon_and_without_tty_exits_nonzero_quickly() {
    let start = Instant::now();
    let out = run_stdin_null(&["ps"]);
    let elapsed = start.elapsed();
    assert!(
        elapsed.as_secs() < 5,
        "tuiui ps took {elapsed:?}, expected to return within 5s"
    );
    assert!(
        !out.status.success(),
        "tuiui ps with no daemon and no TTY should exit non-zero, got {:?}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Bare `tuiui` with no TTY exits 2 with a clear message (never spawns a daemon).
#[test]
fn bare_without_tty_exits_2() {
    let out = run_stdin_null(&[]);
    assert_eq!(out.status.code(), Some(2));
    assert_stderr_message(&out);
}

/// `tuiui open` with no TTY exits 2 with a clear message.
#[test]
fn open_without_tty_exits_2() {
    let out = run_stdin_null(&["open"]);
    assert_eq!(out.status.code(), Some(2));
    assert_stderr_message(&out);
}

/// `tuiui attach` with no TTY exits 2 with a clear message.
#[test]
fn attach_without_tty_exits_2() {
    let out = run_stdin_null(&["attach"]);
    assert_eq!(out.status.code(), Some(2));
    assert_stderr_message(&out);
}

fn assert_stderr_message(out: &std::process::Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("tuiui: needs a terminal (stdin is not a TTY)"),
        "unexpected stderr: {stderr}"
    );
}
