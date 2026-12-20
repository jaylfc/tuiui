//! Kernel-verified peer credential check for unix sockets.
//!
//! Sockets are already 0600 inside a 0700 directory; this is the second lock.
//! Every accept loop asks `same_user` before reading or writing a byte, so a
//! connection from any other uid is dropped even if the modes are ever wrong.
use std::os::unix::net::UnixStream;

/// The effective uid of the process on the other end of `s`, as recorded by
/// the kernel when the connection was made.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn peer_uid(s: &UnixStream) -> std::io::Result<u32> {
    use std::os::unix::io::AsRawFd;
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes and `len` holds the exact
    // size of `cred`; the fd stays open because `s` is borrowed for the call.
    let rc = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if !peercred_len_ok(len as usize) {
        crate::dbg_log(&format!(
            "peercred: SO_PEERCRED returned cred length {len}, expected {}, refusing",
            std::mem::size_of::<libc::ucred>()
        ));
        return Err(std::io::Error::other("SO_PEERCRED credential length mismatch"));
    }
    Ok(cred.uid)
}

/// True when the credential length returned by `getsockopt(SO_PEERCRED)` matches
/// `size_of::<libc::ucred>()`. Any other length is a mismatch: the kernel returned
/// a truncated or future struct, so callers must fail closed.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn peercred_len_ok(len: usize) -> bool {
    len == std::mem::size_of::<libc::ucred>()
}

/// The effective uid of the process on the other end of `s`.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn peer_uid(s: &UnixStream) -> std::io::Result<u32> {
    use std::os::unix::io::AsRawFd;
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: `uid` and `gid` are valid for writes; the fd stays open because
    // `s` is borrowed for the call.
    let rc = unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(uid)
}

/// True only when the peer uid was read and equals `me`.
pub fn allow(peer: std::io::Result<u32>, me: u32) -> bool {
    matches!(peer, Ok(uid) if uid == me)
}

/// True when `s` was opened by a process running as our own effective uid.
pub fn same_user(s: &UnixStream) -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    allow(peer_uid(s), unsafe { libc::geteuid() })
}

/// `same_user`, logging one line when the connection is refused.
pub fn check_or_log(s: &UnixStream, name: &str) -> bool {
    let peer = peer_uid(s);
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    let ok = match &peer {
        Ok(uid) => *uid == me,
        Err(_) => false,
    };
    if !ok {
        match peer {
            Ok(uid) => crate::dbg_log(&format!("{name}: refused connection from uid {uid}")),
            Err(_) => crate::dbg_log(&format!("{name}: refused connection from uid unknown")),
        }
    }
    ok
}

/// The pid behind the other end of `s`; for a connecting client, the process
/// that listens. `None` when the kernel cannot say.
pub fn peer_pid(s: &UnixStream) -> Option<libc::pid_t> {
    use std::os::unix::io::AsRawFd;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let (level, name, mut val) = (libc::SOL_SOCKET, libc::SO_PEERCRED, libc::ucred { pid: 0, uid: 0, gid: 0 });
    #[cfg(target_vendor = "apple")]
    let (level, name, mut val) = (libc::SOL_LOCAL, libc::LOCAL_PEERPID, 0 as libc::pid_t);
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        let mut len = std::mem::size_of_val(&val) as libc::socklen_t;
        // SAFETY: `val` and `len` are valid for writes and `len` holds the
        // exact size of `val`; the fd stays open because `s` is borrowed.
        let rc = unsafe { libc::getsockopt(s.as_raw_fd(), level, name, (&raw mut val).cast(), &mut len) };
        #[cfg(not(target_vendor = "apple"))]
        let val = val.pid;
        (rc == 0 && val > 0).then_some(val)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        let _ = s.as_raw_fd();
        None
    }
}

#[cfg(test)]
#[cfg(any(target_os = "linux", target_os = "android"))]
mod len_tests {
    use super::peercred_len_ok;
    use std::mem::size_of;

    #[test]
    fn exact_len_is_ok() {
        assert!(peercred_len_ok(size_of::<libc::ucred>()));
    }

    #[test]
    fn short_len_is_rejected() {
        assert!(!peercred_len_ok(size_of::<libc::ucred>().saturating_sub(1)));
        assert!(!peercred_len_ok(0));
    }

    #[test]
    fn long_len_is_rejected() {
        assert!(!peercred_len_ok(size_of::<libc::ucred>() + 1));
    }
}
