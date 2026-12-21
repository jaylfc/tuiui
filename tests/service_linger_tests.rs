//! `service install` turns systemd lingering on and `uninstall` turns it off
//! again only if tuiui did: record files in a temp folder, a recording runner
//! and made-up measurements. The real `loginctl` is never run.

use std::fs;
use std::path::{Path, PathBuf};

use tuiui::service::{turn_linger_off, turn_linger_on, LingerOff, LingerOn};

const UID: u32 = 1234;
const USER: &str = "someone";
const ON: [&str; 3] = ["--no-ask-password", "enable-linger", "1234"];
const OFF: [&str; 3] = ["--no-ask-password", "disable-linger", "1234"];

/// A record path of its own for one test, in a folder that does not exist yet.
fn record(name: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("linger-{name}-{}", std::process::id()));
    root.join("data/tuiui/linger-enabled")
}

fn write_record(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "").unwrap();
}

/// The install step: what it returned, what it ran and how often it measured.
fn on(before: Option<bool>, record: &Path, ran: Result<(), &str>, after: Option<bool>) -> (LingerOn, Vec<Vec<String>>, u32) {
    let mut calls = Vec::new();
    let mut measured = 0;
    let got = turn_linger_on(
        UID,
        before,
        Some(record),
        &mut |args| {
            calls.push(args.iter().map(|a| a.to_string()).collect());
            ran.map_err(str::to_string)
        },
        &mut || {
            measured += 1;
            after
        },
    );
    (got, calls, measured)
}

/// The uninstall step: what it returned and what it ran.
fn off(record: &Path, ran: Result<(), &str>) -> (LingerOff, Vec<Vec<String>>) {
    let mut calls = Vec::new();
    let got = turn_linger_off(UID, Some(record), &mut |args| {
        calls.push(args.iter().map(|a| a.to_string()).collect());
        ran.map_err(str::to_string)
    });
    (got, calls)
}

fn said(lines: Vec<String>) -> String {
    lines.join("\n")
}

#[test]
fn off_is_turned_on_with_these_arguments_and_recorded() {
    let r = record("on");
    let (got, calls, measured) = on(Some(false), &r, Ok(()), Some(true));
    assert_eq!(calls, [ON], "the user is named: without one, logind takes the owner of the session");
    assert_eq!(measured, 1);
    assert_eq!(got, LingerOn::Recorded);
    assert!(r.is_file());
    let text = said(got.lines(USER));
    assert!(text.contains("keep running after you log out"), "{text}");
    assert!(text.contains("`tuiui service uninstall` turns lingering off only if tuiui turned it on"), "{text}");
}

#[test]
fn lingering_that_was_on_or_unknown_is_left_alone() {
    for (name, before) in [("was-on", Some(true)), ("unknown", None)] {
        let r = record(name);
        let (got, calls, measured) = on(before, &r, Ok(()), Some(true));
        assert_eq!(got, LingerOn::Left, "{name}");
        assert!(calls.is_empty() && measured == 0, "{name}: {calls:?}");
        assert!(!r.exists(), "{name}: tuiui did not turn it on");
        let text = said(got.lines(USER));
        assert!(text.is_empty(), "{name}: {text}");
    }
    // A record from an earlier install stays.
    let r = record("kept");
    write_record(&r);
    assert_eq!(on(Some(true), &r, Ok(()), Some(true)).0, LingerOn::Left);
    assert!(r.is_file());
    // Only a measured "off" runs anything.
    assert_eq!(on(Some(false), &record("was-off"), Ok(()), Some(true)).1, [ON]);
}

#[test]
fn a_refusal_gives_the_reason_and_records_nothing() {
    let r = record("refused");
    let (got, calls, _) = on(Some(false), &r, Err("access denied"), Some(false));
    assert_eq!(calls, [ON], "asked once, never with sudo");
    assert_eq!(got, LingerOn::StillOff(Some("access denied".into())));
    assert!(!r.exists());
    let text = said(got.lines(USER));
    assert!(text.contains("could not turn lingering on: access denied"), "{text}");
}

#[test]
fn accepted_but_still_off_records_nothing() {
    let r = record("still-off");
    let (got, _, _) = on(Some(false), &r, Ok(()), Some(false));
    assert_eq!(got, LingerOn::StillOff(None));
    assert!(!r.exists());
    let text = said(got.lines(USER));
    assert!(text.contains("`loginctl enable-linger someone` reported success"), "{text}");
    assert!(text.contains("lingering still measures off"), "{text}");
}

#[test]
fn a_second_measurement_that_says_nothing_records_nothing() {
    let r = record("unmeasured");
    let (got, _, _) = on(Some(false), &r, Ok(()), None);
    assert_eq!(got, LingerOn::Unmeasured(None));
    assert!(!r.exists());
    let text = said(got.lines(USER));
    assert!(text.contains("could not be read"), "{text}");
}

/// A record left by an earlier install is not ours once lingering is off: if the
/// person turns it on by hand now, uninstall must not turn it off.
#[test]
fn a_stale_record_goes_when_lingering_is_measured_off() {
    let r = record("stale");
    write_record(&r);
    let (got, _, _) = on(Some(false), &r, Err("access denied"), Some(false));
    assert_eq!(got, LingerOn::StillOff(Some("access denied".into())));
    assert!(!r.exists());
}

#[test]
fn a_record_that_cannot_be_written_names_the_command() {
    let r = record("unwritable");
    let data = r.parent().unwrap().parent().unwrap();
    fs::create_dir_all(data.parent().unwrap()).unwrap();
    fs::write(data, "a file where the folder should be").unwrap();
    let (got, _, _) = on(Some(false), &r, Ok(()), Some(true));
    assert!(matches!(got, LingerOn::NotRecorded(_)), "{got:?}");
    let text = said(got.lines(USER));
    assert!(text.contains("uninstall` will leave it on"), "{text}");
    assert!(text.contains("`loginctl disable-linger someone`"), "{text}");
}

#[test]
fn uninstall_with_a_record_turns_lingering_off_and_forgets_it() {
    let r = record("uninstall");
    write_record(&r);
    let (got, calls) = off(&r, Ok(()));
    assert_eq!(calls, [OFF]);
    assert_eq!(got, LingerOff::TurnedOff);
    assert!(!r.exists());
    let text = said(got.lines(USER));
    assert!(text.contains("lingering turned off"), "{text}");
}

#[test]
fn uninstall_without_a_record_leaves_lingering_alone() {
    let r = record("no-record");
    let (got, calls) = off(&r, Ok(()));
    assert!(calls.is_empty(), "{calls:?}");
    assert_eq!(got, LingerOff::Left);
    let text = said(got.lines(USER));
    assert!(text.is_empty(), "{text}");
    // The record is what makes the difference.
    write_record(&r);
    assert_eq!(off(&r, Ok(())).1, [OFF]);
}

#[test]
fn uninstall_that_is_refused_keeps_the_record_and_names_the_command() {
    let r = record("off-refused");
    write_record(&r);
    let (got, calls) = off(&r, Err("access denied"));
    assert_eq!(calls, [OFF]);
    assert_eq!(got, LingerOff::Failed("access denied".into()));
    assert!(r.is_file());
    let text = said(got.lines(USER));
    assert!(text.contains("access denied") && text.contains("`loginctl disable-linger someone`"), "{text}");
}
