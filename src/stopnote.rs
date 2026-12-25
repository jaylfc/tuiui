//! A stop needs a person's yes. Whoever has it writes a note into the instance
//! folder first: when, and for which processes. A desktop process or an app
//! server that is told to stop looks for a note that names itself, and without
//! one it stays.
//!
//! The note is never removed: it names one run of a program, so it is worth
//! nothing once that run is over. It guards against a mistake, not against a
//! program that means harm: whoever may write here may also end the processes.

use crate::procs;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;

const NAME: &str = "stop-confirmed";
/// How long a note is good for, in seconds.
const GOOD_FOR: u64 = 60;

/// One run of a program: a pid can come back, the two together cannot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub pid: u32,
    /// [`procs::Proc::started`].
    pub started: u64,
}

impl Run {
    pub fn of(pid: u32) -> Option<Run> {
        procs::proc(pid).filter(|p| !p.zombie).map(|p| Run { pid, started: p.started })
    }

    /// The process that listens at the other end of `s`.
    pub fn behind(s: &UnixStream) -> Option<Run> {
        Run::of(crate::peercred::peer_pid(s)? as u32)
    }

    pub fn still_there(self) -> bool {
        Run::of(self.pid) == Some(self)
    }
}

#[derive(Serialize, Deserialize)]
struct Note {
    /// Seconds since 1970.
    time: u64,
    processes: Vec<Run>,
}

fn now() -> u64 {
    std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs())
}

/// Note in `dir` that these processes may stop.
pub fn write(dir: &Path, processes: &[Run]) -> std::io::Result<()> {
    put(dir, NAME, &serde_json::to_vec(&Note { time: now(), processes: processes.to_vec() }).map_err(std::io::Error::other)?)
}

/// Write the file `name` in `dir` for the owner alone. In place at once and
/// whole, so nobody reads half of it.
pub(crate) fn put(dir: &Path, name: &str, text: &[u8]) -> std::io::Result<()> {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let new = dir.join(format!("{name}.{}-{n}", std::process::id()));
    // Left over from a process that had this pid and was ended while writing.
    let _ = std::fs::remove_file(&new);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
    let done = f.write_all(text).and_then(|()| std::fs::rename(&new, dir.join(name)));
    if done.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    done
}

/// Whether this system tells when a process started (see `procs::proc`).
const START_TIMES: bool = cfg!(any(target_os = "linux", target_os = "android", target_os = "macos"));

fn may_stop(dir: &Path, me: Option<Run>, now: u64) -> bool {
    match me {
        Some(me) => allows(dir, me, now),
        None => !START_TIMES,
    }
}

/// Whether the note in `dir` says that this process may stop. Where the system
/// tells no start times, no note can name a process, then it may stop; where
/// it does and the read fails, it stays.
pub fn allows_me(dir: &Path) -> bool {
    may_stop(dir, Run::of(std::process::id()), now())
}

fn allows(dir: &Path, me: Run, now: u64) -> bool {
    read(dir).is_some_and(|n| n.time <= now && now - n.time <= GOOD_FOR && n.processes.contains(&me))
}

fn read(dir: &Path) -> Option<Note> {
    std::fs::read(dir.join(NAME)).ok().and_then(|text| serde_json::from_slice(&text).ok())
}

/// Whether the note in `dir` names `gone`, a process that has ended. Its age
/// does not matter: it names this one run.
pub fn named(dir: &Path, gone: Run) -> bool {
    read(dir).is_some_and(|n| n.processes.contains(&gone))
}

/// What to say about a stop that came over `s` without a note. Ask while the
/// other side still waits: a process that has ended has no name.
pub fn refused(s: &UnixStream) -> String {
    let who = crate::peercred::peer_pid(s).map_or("a program".into(), |pid| {
        // Without a name when it has ended meanwhile.
        match procs::argv(pid as u32).first() {
            Some(a) => format!("pid {pid} ({})", crate::stopask::plain(a.rsplit('/').next().unwrap_or(a))),
            None => format!("pid {pid}"),
        }
    });
    format!("{who} asked tuiui to stop without a confirmation. Nothing was stopped.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_is_for_the_processes_it_names_and_for_a_minute() {
        let dir = std::env::temp_dir().join(format!("tuiui-note-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (Run { pid: 7, started: 70 }, Run { pid: 8, started: 80 });
        assert!(!allows(&dir, a, now()), "no note");
        write(&dir, &[a, b]).unwrap();
        let t = now();
        assert!(allows(&dir, a, t) && allows(&dir, b, t));
        assert!(!allows(&dir, Run { started: 71, ..a }, t), "the pid came back");
        assert!(!allows(&dir, a, t + GOOD_FOR + 1), "too old");
        assert!(named(&dir, a) && !named(&dir, Run { started: 71, ..a }));
        assert!(!allows(&dir, a, t - 5), "from the future");
        write(&dir, &[b]).unwrap();
        assert!(!allows(&dir, a, t), "the newest note counts");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing else is left there");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    #[test]
    fn without_a_start_time_it_stays() {
        let dir = std::env::temp_dir().join(format!("tuiui-note-stay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!may_stop(&dir, None, now()));
        write(&dir, &[Run { pid: 7, started: 70 }]).unwrap();
        assert!(!may_stop(&dir, None, now()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
