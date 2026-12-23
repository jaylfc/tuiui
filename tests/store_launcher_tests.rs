//! An app whose installer uses a folder of its own (`~/.opencode/bin`) must
//! show in the launcher, with a command any app server can start.
//!
//! One test in its own file: it rewrites HOME and PATH for this process.

use std::os::unix::fs::PermissionsExt;

#[test]
fn an_app_in_its_own_folder_is_listed_with_its_whole_path() {
    let root = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("store-launcher");
    let _ = std::fs::remove_dir_all(&root);
    std::env::set_var("HOME", &root);
    std::env::set_var("PATH", "/nonexistent");
    tuiui::catalog::refresh_installed();
    assert!(tuiui::catalog::detect_installed().is_empty());

    let bin = root.join(".opencode/bin/opencode");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    tuiui::catalog::refresh_installed();
    let entries = tuiui::catalog::detect_installed();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "opencode");
    assert_eq!(entries[0].command, bin.to_str().unwrap());
    assert_eq!(entries[0].requires_cwd, Some(true));
    let _ = std::fs::remove_dir_all(&root);
}
