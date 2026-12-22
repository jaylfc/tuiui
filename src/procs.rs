//! What the system says about running processes: parent, terminal, which
//! process group is in front in that terminal, and whether one is stopped.
//! One small seam over `/proc` (Linux) and libproc (macOS); elsewhere nothing
//! is known, and callers then report `null` instead of guessing.

/// One process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    /// Its session; 0 = not known. A terminal belongs to one session only.
    pub sid: u32,
    /// Its controlling terminal's device number; 0 = none. Each container
    /// counts its terminals from 0 again, so two terminals can share a number.
    pub tty: u64,
    /// The process group in front in that terminal (0 = none).
    pub front: u32,
    /// Stopped by a signal, e.g. `Ctrl+Z`.
    pub stopped: bool,
    /// Ended, but not yet collected by its parent.
    pub zombie: bool,
    /// Start time in the system's own unit. With the pid it names one run of
    /// a program; compare it for equality only.
    pub started: u64,
}

pub use sys::{all, argv, cwd, proc};

/// Parse one `/proc/<pid>/stat` line. The command name is in brackets and may
/// itself hold spaces and brackets, so the fields start after the LAST one.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
fn parse_stat(line: &str) -> Option<Proc> {
    let pid = line.split_once(' ')?.0.parse().ok()?;
    let f: Vec<&str> = line.rsplit_once(')')?.1.split_ascii_whitespace().collect();
    // -1 stands for "none" in the group and terminal fields.
    let num = |i: usize| f.get(i)?.parse::<i64>().ok().map(|n| n.max(0));
    let state = *f.first()?;
    Some(Proc {
        pid,
        ppid: num(1)? as u32,
        pgid: num(2)? as u32,
        sid: num(3)? as u32,
        tty: num(4)? as u64,
        front: num(5)? as u32,
        stopped: matches!(state, "T" | "t"),
        zombie: matches!(state, "Z" | "X" | "x"),
        started: f.get(19)?.parse().ok()?,
    })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod sys {
    use super::Proc;

    pub fn proc(pid: u32) -> Option<Proc> {
        // Not UTF-8 when the program's name is not.
        let raw = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        super::parse_stat(&String::from_utf8_lossy(&raw))
    }

    pub fn all() -> Vec<Proc> {
        let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
        dir.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).filter_map(proc).collect()
    }

    /// The command line, empty when it cannot be read.
    pub fn argv(pid: u32) -> Vec<String> {
        let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let raw = raw.strip_suffix(b"\0").unwrap_or(&raw);
        if raw.is_empty() {
            return Vec::new();
        }
        raw.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect()
    }

    pub fn cwd(pid: u32) -> Option<String> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?.to_str().map(str::to_string)
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::Proc;

    /// One fixed-size `proc_pidinfo` answer, or `None` unless it came whole.
    fn info<T>(pid: u32, flavor: libc::c_int) -> Option<T> {
        let mut v = std::mem::MaybeUninit::<T>::zeroed();
        let size = std::mem::size_of::<T>() as libc::c_int;
        // SAFETY: the buffer is `size` bytes long and writable; the structs
        // asked for are plain C data, valid when zeroed and when filled.
        let n = unsafe { libc::proc_pidinfo(pid as libc::c_int, flavor, 0, v.as_mut_ptr().cast(), size) };
        (n == size).then(|| unsafe { v.assume_init() })
    }

    pub fn proc(pid: u32) -> Option<Proc> {
        let b: libc::proc_bsdinfo = info(pid, libc::PROC_PIDTBSDINFO)?;
        // "No terminal" is all ones there.
        let tty = if b.e_tdev == u32::MAX { 0 } else { b.e_tdev as u64 };
        // SAFETY: takes and returns plain numbers; -1 when the process is gone.
        let sid = unsafe { libc::getsid(pid as libc::pid_t) }.max(0) as u32;
        Some(Proc {
            pid,
            ppid: b.pbi_ppid,
            pgid: b.pbi_pgid,
            sid,
            tty,
            front: if b.e_tpgid == u32::MAX { 0 } else { b.e_tpgid },
            stopped: b.pbi_status == libc::SSTOP,
            zombie: b.pbi_status == libc::SZOMB,
            started: b.pbi_start_tvsec * 1_000_000 + b.pbi_start_tvusec,
        })
    }

    pub fn all() -> Vec<Proc> {
        // SAFETY: a null buffer asks only for the count.
        let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        // Room for processes that start in between.
        let mut pids: Vec<libc::c_int> = vec![0; n.max(0) as usize + 64];
        let bytes = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
        // SAFETY: `pids` is `bytes` bytes long and writable.
        let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        pids.truncate(n.max(0) as usize);
        pids.into_iter().filter(|p| *p > 0).filter_map(|p| proc(p as u32)).collect()
    }

    /// The command line, empty when it cannot be read (another user's process).
    pub fn argv(pid: u32) -> Vec<String> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
        let mut len: libc::size_t = 0;
        // SAFETY: `mib` holds three names; a null buffer asks for the size.
        let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) };
        if rc != 0 || len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u8; len];
        // SAFETY: `buf` is `len` bytes long and writable; `len` is updated to
        // what was written, never more.
        let rc = unsafe {
            libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0)
        };
        if rc != 0 {
            return Vec::new();
        }
        buf.truncate(len);
        super::parse_procargs(&buf)
    }

    pub fn cwd(pid: u32) -> Option<String> {
        let v: libc::proc_vnodepathinfo = info(pid, libc::PROC_PIDVNODEPATHINFO)?;
        let path: Vec<u8> = v.pvi_cdir.vip_path.iter().flatten().map(|c| *c as u8).take_while(|b| *b != 0).collect();
        String::from_utf8(path).ok().filter(|p| !p.is_empty())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
mod sys {
    use super::Proc;

    pub fn proc(_pid: u32) -> Option<Proc> {
        None
    }
    pub fn all() -> Vec<Proc> {
        Vec::new()
    }
    pub fn argv(_pid: u32) -> Vec<String> {
        Vec::new()
    }
    pub fn cwd(_pid: u32) -> Option<String> {
        None
    }
}

/// macOS `KERN_PROCARGS2`: the argument count, the program's path, padding
/// zeros, then the arguments (and the environment, which is left alone).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_procargs(buf: &[u8]) -> Vec<String> {
    let Some((count, rest)) = buf.split_first_chunk::<4>() else { return Vec::new() };
    let count = i32::from_ne_bytes(*count).max(0) as usize;
    let Some(path_end) = rest.iter().position(|b| *b == 0) else { return Vec::new() };
    let rest = &rest[path_end..];
    let Some(first) = rest.iter().position(|b| *b != 0) else { return Vec::new() };
    rest[first..].split(|b| *b == 0).take(count).map(|a| String::from_utf8_lossy(a).into_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stat_line_is_read_behind_the_last_bracket() {
        let line = "42 (a ) b) T 7 42 41 34816 99 4194304 1 2 3 4 5 6 7 8 20 0 1 0 123456 1 2";
        let want = Proc { pid: 42, ppid: 7, pgid: 42, sid: 41, tty: 34816, front: 99, stopped: true, zombie: false, started: 123456 };
        assert_eq!(parse_stat(line), Some(want));
        // No terminal: the front group is -1.
        let p = parse_stat("42 (x) S 7 42 7 0 -1 4194304 1 2 3 4 5 6 7 8 20 0 1 0 5 1 2").unwrap();
        assert_eq!((p.tty, p.front, p.stopped), (0, 0, false));
        assert_eq!(parse_stat("42 (x) S 7"), None);
        assert_eq!(parse_stat(""), None);
    }

    #[test]
    fn macos_arguments_stop_before_the_environment() {
        let mut b = 2i32.to_ne_bytes().to_vec();
        b.extend(b"/usr/bin/node\0\0\0\0node\0/x/kilo\0SECRET=1\0");
        assert_eq!(parse_procargs(&b), ["node", "/x/kilo"]);
        assert!(parse_procargs(&[1, 0]).is_empty());
        assert!(parse_procargs(&1i32.to_ne_bytes()).is_empty());
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    #[test]
    fn this_process_is_found() {
        let me = std::process::id();
        let p = proc(me).expect("own process");
        assert_eq!(p.pid, me);
        assert_eq!(p.sid as i32, unsafe { libc::getsid(0) });
        assert!(p.ppid > 0 && p.started > 0 && !p.stopped && !p.zombie, "{p:?}");
        assert!(all().iter().any(|q| q.pid == me && q.started == p.started));
        assert_eq!(argv(me).first(), std::env::args().next().as_ref());
        assert_eq!(cwd(me).map(std::path::PathBuf::from), std::env::current_dir().ok());
        // Above every pid limit.
        assert_eq!(proc(i32::MAX as u32), None);
    }
}
