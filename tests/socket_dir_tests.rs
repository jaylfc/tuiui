//! Naming of the per-user socket directory. With `$USER` unset (e.g. a shell
//! opened by `incus exec`), every account used to share `tuiui-user`, so a
//! second account collided with the first one's 0700 directory.

use tuiui::protocol::socket_dir_name;

#[test]
fn uses_user_when_set() {
    assert_eq!(socket_dir_name(Some("jay"), 1000, false), "tuiui-jay");
    assert_eq!(socket_dir_name(Some("jay"), 1000, true), "tuiui-jay");
}

#[test]
fn falls_back_to_uid_when_user_unset_or_empty() {
    assert_eq!(socket_dir_name(None, 1000, false), "tuiui-1000");
    assert_eq!(socket_dir_name(Some(""), 1001, false), "tuiui-1001");
}

#[test]
fn keeps_an_existing_legacy_dir_of_this_uid() {
    // A daemon/apphost started by an older build still listens in
    // `tuiui-user`; a newer client must find it, not orphan its apps.
    assert_eq!(socket_dir_name(None, 1000, true), "tuiui-user");
}

#[test]
fn a_symlink_never_counts_as_the_legacy_dir() {
    use std::os::unix::fs::MetadataExt;
    let root = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("sockdir-symlink");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("real")).unwrap();
    let uid = std::fs::metadata(root.join("real")).unwrap().uid();
    // A real directory of ours counts...
    std::fs::create_dir_all(root.join("tuiui-user")).unwrap();
    assert!(tuiui::protocol::legacy_dir_owned(&root.join("tuiui-user"), uid));
    // ...but a planted symlink to a directory we own must not.
    std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
    assert!(!tuiui::protocol::legacy_dir_owned(&root.join("link"), uid));
    let _ = std::fs::remove_dir_all(&root);
}
