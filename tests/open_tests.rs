//! Tests for `tuiui::open_mode::parse_mode` — pure argument parsing, no daemon.

use tuiui::open_mode::parse_mode;

#[test]
fn open_is_spawn_and_takeover() {
    assert_eq!(parse_mode(&["open".into()]), Some((true, true)));
}

#[test]
fn bare_is_spawn_only() {
    assert_eq!(parse_mode(&[]), Some((true, false)));
}

#[test]
fn attach_takeover_is_no_spawn_and_takeover() {
    assert_eq!(
        parse_mode(&["attach".into(), "--takeover".into()]),
        Some((false, true))
    );
    assert_eq!(
        parse_mode(&["attach".into(), "-d".into()]),
        Some((false, true))
    );
}

#[test]
fn attach_is_no_spawn_no_takeover() {
    assert_eq!(parse_mode(&["attach".into()]), Some((false, false)));
}

#[test]
fn unknown_args_are_rejected() {
    assert_eq!(parse_mode(&["bogus".into()]), None);
    assert_eq!(parse_mode(&["attach".into(), "extra".into()]), None);
    assert_eq!(parse_mode(&["open".into(), "extra".into()]), None);
}
