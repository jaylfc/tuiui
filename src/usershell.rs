//! Login shell lookup from the passwd database. Pure module — no wiring.
//!
//! Used by the Shell app (card 2/2) to pick the user's real login shell
//! instead of falling back to `sh` when `$SHELL` is unset (e.g. under
//! `incus exec`).

use std::ffi::CStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Return the current user's login shell from the passwd database, or
/// `/bin/sh` if the lookup fails or the shell is not a valid executable.
pub fn login_shell() -> String {
    let pw_shell = get_pw_shell();
    pick_shell(pw_shell.as_deref(), real_is_executable)
}

/// Return `pw_shell` only if it is non-empty, an absolute path, and
/// `is_executable(path)` returns true; otherwise return `/bin/sh`.
pub fn pick_shell(pw_shell: Option<&str>, is_executable: impl Fn(&Path) -> bool) -> String {
    match pw_shell {
        Some(s) if !s.is_empty() => {
            let path = Path::new(s);
            if path.is_absolute() && is_executable(path) {
                return s.to_string();
            }
        }
        _ => {}
    }
    "/bin/sh".to_string()
}

/// Return `env_shell` when it is `Some` and non-empty (after trim), otherwise
/// call `login` and return its result.
pub fn shell_command(env_shell: Option<String>, login: impl FnOnce() -> String) -> String {
    match env_shell {
        Some(s) if !s.trim().is_empty() => s,
        _ => login(),
    }
}

/// Check that `path` is a regular file and has any execute bit set.
fn real_is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

/// Look up the current UID's `pw_shell` field via `getpwuid_r`.
/// Returns `None` on any error, null result, or buffer cap exceeded.
fn get_pw_shell() -> Option<String> {
    use libc::{c_char, getpwuid_r, getuid, passwd, ERANGE};
    use std::ptr;

    // SAFETY: getuid() is always safe; it reads the current process UID.
    let uid = unsafe { getuid() };
    let mut buf_size: usize = 1024;
    const MAX_BUF: usize = 1024 * 1024; // 1 MiB cap

    loop {
        let mut buf: Vec<c_char> = vec![0; buf_size];
        // SAFETY: passwd is a plain-old-data struct; zero-initialization is valid.
        let mut pwd: passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut passwd = ptr::null_mut();

        // SAFETY: getpwuid_r is called with a valid buffer, pwd struct, and result pointer.
        // The buffer is owned by us and large enough (we grow on ERANGE).
        let ret = unsafe { getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf_size, &mut result) };

        if ret == 0 {
            if result.is_null() {
                return None;
            }
            // SAFETY: result is non-null and points to pwd which was filled by getpwuid_r.
            // pw_shell is a valid C string pointer inside our buffer.
            let pw_shell_ptr = unsafe { (*result).pw_shell };
            if pw_shell_ptr.is_null() {
                return None;
            }
            // SAFETY: pw_shell_ptr is a valid C string from the passwd entry.
            let cstr = unsafe { CStr::from_ptr(pw_shell_ptr) };
            return Some(cstr.to_string_lossy().into_owned());
        }

        if ret == ERANGE {
            if buf_size >= MAX_BUF {
                return None;
            }
            buf_size = (buf_size * 2).min(MAX_BUF);
            continue;
        }

        // Any other error (ENOENT, EIO, etc.)
        return None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_shell_returns_input_when_valid() {
        let shell = pick_shell(Some("/bin/bash"), |_| true);
        assert_eq!(shell, "/bin/bash");
    }

    #[test]
    fn pick_shell_fallback_on_none() {
        let shell = pick_shell(None, |_| true);
        assert_eq!(shell, "/bin/sh");
    }

    #[test]
    fn pick_shell_fallback_on_empty() {
        let shell = pick_shell(Some(""), |_| true);
        assert_eq!(shell, "/bin/sh");
    }

    #[test]
    fn pick_shell_fallback_on_relative_path() {
        let shell = pick_shell(Some("bash"), |_| true);
        assert_eq!(shell, "/bin/sh");
    }

    #[test]
    fn pick_shell_fallback_when_not_executable() {
        let shell = pick_shell(Some("/bin/bash"), |_| false);
        assert_eq!(shell, "/bin/sh");
    }

    #[test]
    fn login_shell_returns_absolute_path() {
        let shell = login_shell();
        assert!(
            shell.starts_with('/'),
            "login_shell() should return an absolute path, got: {shell}"
        );
    }

    #[test]
    fn shell_command_returns_env_shell_when_set() {
        let result = shell_command(Some("/bin/zsh".into()), || panic!("login shell should not be called"));
        assert_eq!(result, "/bin/zsh");
    }

    #[test]
    fn shell_command_falls_back_to_login_when_env_shell_empty() {
        let result = shell_command(Some("  ".into()), || "/bin/bash".into());
        assert_eq!(result, "/bin/bash");
    }

    #[test]
    fn shell_command_falls_back_to_login_when_env_shell_none() {
        let result = shell_command(None, || "/bin/bash".into());
        assert_eq!(result, "/bin/bash");
    }
}
