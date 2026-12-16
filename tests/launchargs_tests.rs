use std::path::Path;
use tuiui::launchargs::parse_launch_args;

fn v(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

#[test]
fn flags_before_command_and_passthrough_after() {
    let dir = std::env::temp_dir();
    let d = dir.to_string_lossy().to_string();
    let p = parse_launch_args(&v(&["--json", "--name", "seat", "--cwd", &d, "echo", "--json", "--cwd", "x"]), Path::new("/")).unwrap();
    assert!(p.json);
    assert_eq!(p.name.as_deref(), Some("seat"));
    assert_eq!(p.cwd.as_deref(), Some(dir.as_path()));
    assert_eq!(p.command, "echo");
    assert_eq!(p.args, v(&["--json", "--cwd", "x"]));
    assert_eq!(p.place, None);
}

#[test]
fn bare_command_has_no_flags() {
    let p = parse_launch_args(&v(&["htop"]), Path::new("/")).unwrap();
    assert_eq!((p.command.as_str(), p.json, p.name, p.cwd, p.place), ("htop", false, None, None, None));
}

#[test]
fn place_combines_with_other_flags_in_any_order() {
    let p = parse_launch_args(&v(&["--name", "n", "--place", "box", "--json", "btop", "-d"]), Path::new("/")).unwrap();
    assert_eq!(p.place.as_deref(), Some("box"));
    assert_eq!(p.name.as_deref(), Some("n"));
    assert!(p.json);
    assert_eq!((p.command.as_str(), p.args), ("btop", v(&["-d"])));
}

#[test]
fn missing_values_and_command_are_usage_errors() {
    for a in [&["--cwd"][..], &["--name"], &["--place"], &["--json"], &[], &["--cwd", "/", "--name"]] {
        assert!(parse_launch_args(&v(a), Path::new("/")).is_err(), "{a:?} should fail");
    }
}

#[test]
fn unknown_flag_before_command_is_an_error() {
    assert!(parse_launch_args(&v(&["--bogus", "ls"]), Path::new("/")).is_err());
}

#[test]
fn double_dash_ends_flags() {
    let p = parse_launch_args(&v(&["--json", "--", "--weird", "x"]), Path::new("/")).unwrap();
    assert_eq!((p.command.as_str(), p.args), ("--weird", v(&["x"])));
}

#[test]
fn relative_cwd_resolves_against_current_dir() {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join("launchargs-rel");
    std::fs::create_dir_all(base.join("sub")).unwrap();
    let p = parse_launch_args(&v(&["--cwd", "sub", "ls"]), &base).unwrap();
    assert_eq!(p.cwd, Some(base.join("sub")));
}

#[test]
fn nonexistent_or_non_directory_cwd_is_rejected() {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join("launchargs-bad");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(base.join("file"), "x").unwrap();
    let e = parse_launch_args(&v(&["--cwd", "nope", "ls"]), &base).unwrap_err();
    assert!(e.contains("nope"), "{e}");
    assert!(parse_launch_args(&v(&["--cwd", "file", "ls"]), &base).is_err());
}

#[test]
fn max_before_command_is_ours_after_it_is_the_commands() {
    let p = parse_launch_args(&v(&["--max", "--name", "s", "claude", "--max"]), Path::new("/")).unwrap();
    assert!(p.maximized);
    assert_eq!(p.command, "claude");
    assert_eq!(p.args, v(&["--max"]));
    let p = parse_launch_args(&v(&["claude", "--max"]), Path::new("/")).unwrap();
    assert!(!p.maximized);
    assert_eq!(p.args, v(&["--max"]));
    let p = parse_launch_args(&v(&["htop"]), Path::new("/")).unwrap();
    assert!(!p.maximized);
}
