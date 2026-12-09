//! Tests for `tuiui::open_mode::parse_mode` — pure argument parsing, no daemon.
//! Tests for a taken-over client: the detach reason field and the message it
//! prints after restoring its terminal.

use tuiui::client::takeover_message;
use tuiui::config::Config;
use tuiui::open_mode::parse_mode;
use tuiui::protocol::Flags;
use tuiui::session::{ClientMsg, SessionCore};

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

#[test]
fn takeover_detach_records_takeover_reason() {
    let mut core = SessionCore::new(80, 24, Config::default());
    assert_eq!(core.detach_reason(), None);
    assert!(!core.quit_requested());
    core.apply(ClientMsg::DetachClient);
    assert!(core.quit_requested());
    assert_eq!(core.detach_reason(), Some("takeover".to_string()));
    core.shutdown();
}

#[test]
fn plain_detach_leaves_reason_none() {
    let mut core = SessionCore::new(80, 24, Config::default());
    assert_eq!(core.detach_reason(), None);
    assert!(!core.quit_requested());
    core.apply(ClientMsg::ToggleSpotlight);
    assert_eq!(core.detach_reason(), None);
    assert!(!core.quit_requested());
    core.shutdown();
}

#[test]
fn serialized_plain_detach_omits_detach_reason() {
    let flags = Flags { detach: true, ..Default::default() }; // a plain, non-takeover detach
    let json = serde_json::to_string(&flags).unwrap();
    assert!(!json.contains("detach_reason"));
    assert!(json.contains("\"detach\":true"));
}

#[test]
fn serialized_takeover_detach_includes_reason() {
    let flags = Flags {
        detach: true,
        detach_reason: Some("takeover".into()),
        ..Default::default()
    };
    let json = serde_json::to_string(&flags).unwrap();
    assert!(json.contains("\"detach_reason\":\"takeover\""));
}

#[test]
fn takeover_message_line() {
    assert_eq!(
        takeover_message(Some("takeover")),
        Some("tuiui moved to another terminal; run `tuiui open` to bring it back")
    );
    assert_eq!(takeover_message(None), None);
    assert_eq!(takeover_message(Some("user")), None);
}
