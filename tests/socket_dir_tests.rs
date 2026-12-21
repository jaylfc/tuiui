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
        force_remove(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }
    /// Remove a path and everything under it, even a directory a failed run
    /// left without a read bit (chmod it back first, as its owner we may).
    fn force_remove(p: &Path) {
        let md = match std::fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(_) => return,
        };
        if md.is_dir() {
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
            if let Ok(rd) = std::fs::read_dir(p) {
                for e in rd.flatten() {
                    force_remove(&e.path());
                }
            }
            let _ = std::fs::remove_dir(p);
        } else {
            let _ = std::fs::remove_file(p);
        }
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

    // --- tsk-w4xkem: repair our own unreadable socket dir ---
    //
    // A directory we own but cannot read (no read bit) used to be refused, and
    // the user had to run `chmod 700 DIR`. These run as the real user and skip
    // as root, which would hide the failure (root ignores the permission bits).

    fn skip_if_root() {
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipping: running as root, permission checks would not bite");
        }
    }

    #[test]
    fn repairs_our_own_dir_with_no_read_bit_to_0700() {
        skip_if_root();
        for start in [0o000u32, 0o300] {
            let root = fresh(&format!("ens-repair-{start:o}"));
            let d = root.join("tuiui-x");
            std::fs::create_dir(&d).unwrap();
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(start)).unwrap();
            assert_eq!(mode(&d), start);
            ensure_private_dir(&d).unwrap_or_else(|e| panic!("mode {start:o} must be repaired: {e}"));
            assert_eq!(mode(&d), 0o700, "mode {start:o} must become 0700");
            assert_eq!(uid_of(&d), uid_of(&root), "owner must not change");
        }
    }

    #[test]
    fn refuses_a_symlink_to_our_own_unreadable_dir_and_leaves_it() {
        skip_if_root();
        let root = fresh("ens-repair-symlink");
        let target = root.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o000)).unwrap();
        let link = root.join("tuiui-x");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = ensure_private_dir(&link).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        // The link is refused and the target's mode is untouched (still 0000).
        assert_eq!(mode(&target), 0o000, "the symlink target must not be chmodded");
    }

    #[test]
    fn an_other_owned_dir_is_refused_without_a_chmod() {
        // Pure decision: a directory we do not own is refused, never repaired.
        // (uid 2 is not us; the verdict must be an error, not Ok(true).)
        assert!(tuiui::protocol::private_dir_verdict(false, true, 2, 1, 0o000).is_err());
        assert!(tuiui::protocol::private_dir_verdict(false, true, 2, 1, 0o300).is_err());
    }
}
