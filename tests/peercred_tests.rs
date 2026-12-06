use std::os::unix::net::{UnixListener, UnixStream};
use tuiui::peercred::{allow, peer_uid, same_user};

fn me() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

#[test]
fn peer_uid_of_pair_is_self() {
    let (a, _b) = UnixStream::pair().unwrap();
    assert_eq!(peer_uid(&a).unwrap(), me());
}

#[test]
fn same_user_true_on_pair() {
    let (a, _b) = UnixStream::pair().unwrap();
    assert!(same_user(&a));
}

#[test]
fn allow_rules() {
    assert!(!allow(Err(std::io::Error::other("x")), me()));
    assert!(!allow(Ok(me().wrapping_add(1)), me()));
    assert!(allow(Ok(me()), me()));
}

#[test]
fn same_user_through_real_listener() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("peercred-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s.sock");
    let _ = std::fs::remove_file(&path);
    let l = UnixListener::bind(&path).unwrap();
    let c = UnixStream::connect(&path).unwrap();
    let (accepted, _) = l.accept().unwrap();
    assert!(same_user(&accepted));
    assert!(same_user(&c));
    let _ = std::fs::remove_dir_all(&dir);
}
