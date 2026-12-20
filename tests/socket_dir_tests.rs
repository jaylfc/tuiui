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

mod private_dir {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use tuiui::protocol::{ensure_private_dir, private_dir_verdict, runtime_base};

    fn fresh(name: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }
    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }
    fn uid_of(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().uid()
    }

    #[test]
    fn runtime_base_uses_a_dir_we_own() {
        let root = fresh("rb-own");
        let uid = uid_of(&root);
        let tmp = root.join("tmp");
        assert_eq!(runtime_base(Some(&root), uid, &tmp), root);
    }

    #[test]
    fn runtime_base_falls_back_when_missing_none_or_foreign() {
        let root = fresh("rb-fallback");
        let uid = uid_of(&root);
        let tmp = root.join("tmp");
        assert_eq!(runtime_base(Some(&root.join("nope")), uid, &tmp), tmp);
        assert_eq!(runtime_base(None, uid, &tmp), tmp);
        assert_eq!(runtime_base(Some(&root), uid + 1, &tmp), tmp);
    }

    #[test]
    fn runtime_base_rejects_a_symlink() {
        let root = fresh("rb-symlink");
        let uid = uid_of(&root);
        std::fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let tmp = root.join("tmp");
        assert_eq!(runtime_base(Some(&root.join("link")), uid, &tmp), tmp);
    }

    #[test]
    fn ensure_creates_a_missing_dir_as_0700() {
        let root = fresh("ens-create");
        let d = root.join("a").join("tuiui-x");
        ensure_private_dir(&d).unwrap();
        assert!(d.is_dir());
        assert_eq!(mode(&d), 0o700);
    }

    #[test]
    fn ensure_tightens_a_loose_dir_we_own() {
        let root = fresh("ens-tighten");
        let d = root.join("tuiui-x");
        std::fs::create_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&d).unwrap();
        assert_eq!(mode(&d), 0o700);
    }

    #[test]
    fn ensure_refuses_a_symlink_and_leaves_the_target_alone() {
        let root = fresh("ens-symlink");
        let target = root.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = root.join("tuiui-x");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = ensure_private_dir(&link).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(mode(&target), 0o755, "target must not be chmodded");
    }

    #[test]
    fn ensure_refuses_a_regular_file() {
        let root = fresh("ens-regular");
        let file = root.join("tuiui-x");
        std::fs::File::create(&file).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = ensure_private_dir(&file).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(file.is_file(), "regular file must not be replaced");
    }

    #[test]
    fn verdict_cases() {
        assert!(private_dir_verdict(false, true, 2, 1, 0o700).is_err());
        assert!(private_dir_verdict(true, false, 1, 1, 0o700).is_err());
        assert!(private_dir_verdict(false, false, 1, 1, 0o700).is_err());
        assert_eq!(private_dir_verdict(false, true, 1, 1, 0o700), Ok(false));
        assert_eq!(private_dir_verdict(false, true, 1, 1, 0o755), Ok(true));
    }
}
