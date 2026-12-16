use tuiui::sendargs::parse;

fn v(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

#[test]
fn plain_text_is_joined_with_single_spaces() {
    let p = parse(&v(&["5", "hello", "big", "world"])).unwrap();
    assert_eq!(p.app, "5");
    assert_eq!(p.text, "hello big world");
    assert!(!p.enter && !p.keys && !p.json);
}

#[test]
fn flags_before_double_dash_are_ours_in_any_order() {
    let p = parse(&v(&["--json", "7", "--enter", "--keys", "C-c"])).unwrap();
    assert_eq!((p.app.as_str(), p.json, p.enter, p.keys), ("7", true, true, true));
    assert_eq!(p.text, "C-c");
}

#[test]
fn flags_after_double_dash_are_literal_text() {
    let p = parse(&v(&["5", "--", "--json"])).unwrap();
    assert!(!p.json, "--json after -- is text");
    assert_eq!(p.text, "--json");
    let p = parse(&v(&["5", "--enter", "--", "--enter", "--keys", "x"])).unwrap();
    assert!(p.enter && !p.keys);
    assert_eq!(p.text, "--enter --keys x");
}

#[test]
fn missing_app_is_a_usage_error() {
    assert!(parse(&v(&[])).unwrap_err().contains("usage: tuiui send"));
    assert!(parse(&v(&["--json"])).is_err());
}

#[test]
fn missing_text_is_a_usage_error() {
    assert!(parse(&v(&["5"])).unwrap_err().contains("usage: tuiui send"));
    assert!(parse(&v(&["5", "--enter"])).is_err());
    assert!(parse(&v(&["5", "--"])).is_err());
}

#[test]
fn unknown_option_before_double_dash_is_an_error() {
    assert!(parse(&v(&["5", "--bogus", "x"])).unwrap_err().contains("unknown option --bogus"));
}

#[test]
fn json_line_reports_the_bytes_written() {
    assert_eq!(tuiui::sendargs::json_line(5, 6), r#"{"app":5,"bytes":6}"#);
}

#[test]
fn app_target_may_be_a_name_kept_as_a_string() {
    let p = parse(&v(&["taosmd-dev", "--enter", "hi"])).unwrap();
    assert_eq!((p.app.as_str(), p.text.as_str(), p.enter), ("taosmd-dev", "hi", true));
}
