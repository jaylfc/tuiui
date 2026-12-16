use tuiui::target::{resolve_app, TargetError};

fn apps(v: &[(u64, &str)]) -> Vec<(u64, String)> {
    v.iter().map(|(i, n)| (*i, n.to_string())).collect()
}

#[test]
fn numeric_target_is_an_id() {
    let a = apps(&[(1, "x")]);
    assert_eq!(resolve_app("42", &a), Ok(42));
    // Even when an app is named "5".
    let a = apps(&[(9, "5")]);
    assert_eq!(resolve_app("5", &a), Ok(5));
}

#[test]
fn exact_name() {
    let a = apps(&[(1, "alpha"), (2, "beta")]);
    assert_eq!(resolve_app("beta", &a), Ok(2));
}

#[test]
fn exact_beats_prefix() {
    let a = apps(&[(1, "claude"), (2, "claude-2")]);
    assert_eq!(resolve_app("claude", &a), Ok(1));
}

#[test]
fn unique_prefix_is_case_insensitive() {
    let a = apps(&[(1, "Taosmd-Dev"), (2, "other")]);
    assert_eq!(resolve_app("taos", &a), Ok(1));
}

#[test]
fn ambiguous_prefix() {
    let a = apps(&[(3, "dup-a"), (4, "dup-b")]);
    assert_eq!(resolve_app("dup", &a), Err(TargetError::Ambiguous("dup".into(), vec![3, 4])));
}

#[test]
fn ambiguous_duplicate_exact_name() {
    let a = apps(&[(3, "sh"), (4, "sh"), (5, "shell")]);
    assert_eq!(resolve_app("sh", &a), Err(TargetError::Ambiguous("sh".into(), vec![3, 4])));
}

#[test]
fn none() {
    let a = apps(&[(1, "x")]);
    let e = resolve_app("nosuch", &a).unwrap_err();
    assert_eq!(e, TargetError::NoMatch("nosuch".into()));
    assert_eq!(e.exit_code(), 1);
    assert_eq!(e.to_string(), "tuiui: no app named nosuch (see tuiui ps)");
}

#[test]
fn ambiguous_message_and_code() {
    let e = TargetError::Ambiguous("dup".into(), vec![3, 4]);
    assert_eq!(e.exit_code(), 2);
    assert_eq!(e.to_string(), "tuiui: dup matches apps 3, 4; use an id");
}

#[test]
fn empty_target_never_resolves() {
    let apps = vec![(4u64, "only".to_string())];
    let e = tuiui::target::resolve_app("", &apps).unwrap_err();
    assert_eq!(e.exit_code(), 2);
    assert!(tuiui::target::resolve_app("  ", &apps).is_err());
}
