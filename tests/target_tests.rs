use tuiui::target::{reads_as_id, resolve_app, AppRef, TargetError};

fn app(id: u64, launch_name: &str, name: &str) -> AppRef {
    AppRef { id, launch_name: launch_name.into(), name: name.into(), alive: true }
}

/// Apps whose current name is still their launch name.
fn apps(v: &[(u64, &str)]) -> Vec<AppRef> {
    v.iter().map(|(i, n)| app(*i, n, n)).collect()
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
    let apps = apps(&[(4, "only")]);
    let e = tuiui::target::resolve_app("", &apps).unwrap_err();
    assert_eq!(e.exit_code(), 2);
    assert!(tuiui::target::resolve_app("  ", &apps).is_err());
}

#[test]
fn launch_name_stays_an_address_after_a_rename() {
    let a = [app(1, "seat-a", "Fix the bug"), app(2, "seat-b", "seat-b")];
    assert_eq!(resolve_app("seat-a", &a), Ok(1));
    assert_eq!(resolve_app("Fix the bug", &a), Ok(1));
    assert_eq!(resolve_app("SEAT-A", &a), Ok(1));
    assert_eq!(resolve_app("fix", &a), Ok(1));
}

#[test]
fn launch_name_beats_another_apps_current_name() {
    let a = [app(1, "seat-a", "Other"), app(2, "seat-b", "seat-a")];
    assert_eq!(resolve_app("seat-a", &a), Ok(1));
    assert_eq!(resolve_app("seat-b", &a), Ok(2));
}

#[test]
fn shared_launch_name() {
    // The exact current name decides, but only among the apps that share it.
    let a = [app(1, "sh", "logs"), app(2, "sh", "sh"), app(3, "x", "sh")];
    assert_eq!(resolve_app("sh", &a), Ok(2));
    let a = [app(1, "sh", "logs"), app(2, "sh", "build"), app(3, "x", "sh")];
    assert_eq!(resolve_app("sh", &a), Err(TargetError::Ambiguous("sh".into(), vec![1, 2])));
}

#[test]
fn a_running_app_beats_its_exited_namesake() {
    let dead = |id| AppRef { alive: false, ..app(id, "seat-a", "seat-a") };
    let a = [dead(1), app(2, "seat-a", "Busy")];
    assert_eq!(resolve_app("seat-a", &a), Ok(2));
    assert_eq!(resolve_app("seat-a", &[dead(1)]), Ok(1));
}

#[test]
fn names_that_read_as_ids() {
    for n in ["5", "+5", "99999999999999999999999"] {
        assert!(reads_as_id(n), "{n}");
    }
    for n in ["", "seat-5", "5a", "-5"] {
        assert!(!reads_as_id(n), "{n}");
    }
}

/// `ps` lists an app that has ended for a while; the running one is meant.
#[test]
fn an_ended_app_does_not_compete_with_a_running_one() {
    let mut a = apps(&[(1, "foo-bar"), (2, "foo-bar")]);
    a[0].alive = false;
    assert_eq!(resolve_app("foo", &a), Ok(2), "by the start of the name");
    assert_eq!(resolve_app("foo-bar", &a), Ok(2), "by the name");
    a[1].name = "title".into();
    a[0].name = "title".into();
    assert_eq!(resolve_app("title", &a), Ok(2), "by the current name");
    a[1].alive = false;
    assert_eq!(resolve_app("foo", &a), Err(TargetError::Ambiguous("foo".into(), vec![1, 2])));
}
