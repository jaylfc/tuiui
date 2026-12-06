//! Peer credential checking for Unix domain sockets.
//!
//! Provides functions to verify that a connecting peer has the same effective
//! UID as the current process, preventing cross-user connections to tuiui's
//! control sockets.

use std::io;
use std::os::unix::net::UnixStream;

/// Return the effective UID of the peer connected to `stream`.
///
/// On Linux and Android this uses `getsockopt(SOL_SOCKET, SO_PEERCRED)`.
/// On macOS and the BSDs this uses `getpeereid(3)`.
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::unix::io::AsRawFd;
        let fd = stream.as_raw_fd();
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let res = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                &mut cred as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if res == 0 {
            Ok(cred.uid)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    {
        use std::os::unix::io::AsRawFd;
        let fd = stream.as_raw_fd();
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        let res = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        if res == 0 {
            Ok(uid)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    {
        let _ = stream;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "peer credential check not supported on this platform",
        ))
    }
}

/// Return `true` if the peer's effective UID matches our own effective UID.
pub fn same_user(stream: &UnixStream) -> bool {
    peer_uid(stream).map_or(false, |uid| uid == unsafe { libc::geteuid() })
}

/// Decision helper: allow the connection only if `peer` is `Ok(uid)` and
/// `uid == me`. Used in accept loops to keep the logic testable without
/// needing root to simulate a different UID.
pub fn allow(peer: io::Result<u32>, me: u32) -> bool {
    matches!(peer, Ok(uid) if uid == me)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn peer_uid_of_own_socketpair_is_our_euid() {
        let (a, b) = UnixStream::pair().unwrap();
        let uid = peer_uid(&a).expect("peer_uid should succeed on a socket pair");
        assert_eq!(uid, unsafe { libc::geteuid() });
        drop(b);
    }

    #[test]
    fn same_user_accepts_own_connection() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(same_user(&a));
    }

    #[test]
    fn allow_allows_matching_uid() {
        let me = unsafe { libc::geteuid() };
        assert!(allow(Ok(me), me));
    }

    #[test]
    fn allow_refuses_different_uid() {
        let me = unsafe { libc::geteuid() };
        assert!(!allow(Ok(me.wrapping_add(1)), me));
    }

    #[test]
    fn allow_refuses_error() {
        let me = unsafe { libc::geteuid() };
        assert!(!allow(Err(io::Error::new(io::ErrorKind::Other, "fail")), me));
    }
}