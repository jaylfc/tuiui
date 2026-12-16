use tuiui::restartargs::{json_line, parse, plain_line, too_old_message};

fn v(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

#[test]
fn flags_after_double_dash_pass_through_to_the_command() {
    let p = parse(&v(&["5", "--", "echo", "--json", "--cwd", "/x"])).unwrap();
    assert_eq!(p.app, "5");
    assert!(!p.json, "--json after -- belongs to echo");
    assert_eq!(p.cwd, None, "--cwd after -- belongs to echo");
    assert_eq!(p.cmd.as_deref(), Some("echo"));
    assert_eq!(p.args, Some(v(&["--json", "--cwd", "/x"])));
}

#[test]
fn flags_before_double_dash_are_ours_in_any_order() {
    let p = parse(&v(&["--json", "7", "--cwd", "/tmp", "--", "sh", "-c", "true"])).unwrap();
    assert_eq!((p.app.as_str(), p.json, p.cwd.as_deref()), ("7", true, Some("/tmp")));
    assert_eq!(p.cmd.as_deref(), Some("sh"));
    assert_eq!(p.args, Some(v(&["-c", "true"])));
}

#[test]
fn bare_double_dash_or_nothing_reuses_the_stored_launch() {
    for a in [v(&["5", "--"]), v(&["5"]), v(&["5", "--json", "--"])] {
        let p = parse(&a).unwrap();
        assert_eq!((p.cmd, p.args), (None, None), "{a:?}");
    }
}

#[test]
fn command_with_no_args_gives_empty_args_not_none() {
    let p = parse(&v(&["5", "--", "top"])).unwrap();
    assert_eq!((p.cmd.as_deref(), p.args), (Some("top"), Some(vec![])));
}

#[test]
fn usage_errors() {
    for a in [v(&[]), v(&["--json"]), v(&["1", "2"]), v(&["1", "--cwd"]), v(&["1", "--bogus"])] {
        assert!(parse(&a).is_err(), "{a:?}");
    }
}

#[test]
fn output_texts() {
    assert_eq!(plain_line(5, Some(42)), "restarted app 5 (pid 42)");
    assert_eq!(plain_line(5, None), "restarted app 5 (pid -)");
    assert_eq!(json_line(5, Some(42)), r#"{"app":5,"pid":42}"#);
    assert_eq!(json_line(5, None), r#"{"app":5,"pid":null}"#);
    let m = too_old_message(6);
    assert!(m.starts_with("tuiui: the running app server is too old for restart (proto 6, needs 7). "));
    assert!(!m.contains('\u{2014}'));
}

#[test]
fn app_target_may_be_a_name_kept_as_a_string() {
    let p = parse(&v(&["foo-bar", "--", "sh"])).unwrap();
    assert_eq!((p.app.as_str(), p.cmd.as_deref()), ("foo-bar", Some("sh")));
}
