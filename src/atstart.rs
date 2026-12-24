//! Whether `tuiui-seats.service` may open the saved seats after a start of this
//! machine or container. taOS decides that where it is installed: after a planned
//! restart the seats come back, after a crash they stay closed until a person
//! opens them. Without taOS nobody is asked.
//!
//! Its start program writes the answer as root. A person's sessions must not be
//! able to answer for it, so a file that they could have written does not count,
//! and neither does one of another start.

use crate::seats::{Scope, Store};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long the answer may take.
pub const LIMIT: Duration = Duration::from_secs(60);
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// The reason, in the instance folder.
const NAME: &str = "seats-closed";

/// Where the question and the answer are, and who has to own them.
pub struct Place {
    /// It exists: ask first.
    pub asks: PathBuf,
    pub answer: PathBuf,
    pub owner: u32,
}

impl Place {
    pub fn of_taos() -> Place {
        Place { asks: "/etc/taos/asks-before-seats".into(), answer: "/run/taos/tuiui-seats".into(), owner: 0 }
    }
}

/// This start of the machine or container: the boot id, and when process 1
/// started. A container may show the boot id of its host.
pub fn this_start() -> Option<String> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(format!("{}:{}", boot.trim(), crate::procs::proc(1)?.started))
}

/// Why the seats stay closed; `None` = open them. Waits for an answer until
/// `limit`: one that does not count may still be replaced.
pub fn ask(place: &Place, limit: Duration) -> Option<String> {
    // Also a broken link or a folder nobody may read is taOS that asks.
    if matches!(place.asks.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        return None;
    }
    let end = Instant::now() + limit;
    loop {
        match answer(place) {
            Some(true) => return None,
            Some(false) => return Some("taOS keeps the saved seats closed after this start; `tuiui start` opens them".into()),
            None if Instant::now() >= end => {
                return Some(format!("the saved seats stay closed: no answer from taOS within {} s; `tuiui start` opens them", limit.as_secs()));
            }
            None => std::thread::sleep(LOOK_EVERY.min(limit)),
        }
    }
}

/// Whether to open them, if the file says so for this start and only the owner
/// can have written it.
fn answer(place: &Place) -> Option<bool> {
    let ours = |m: &std::fs::Metadata| m.uid() == place.owner && m.mode() & 0o022 == 0;
    let folder = place.answer.parent()?.symlink_metadata().ok()?;
    // Without waiting for the other end if it is a pipe.
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&place.answer).ok()?;
    let about = file.metadata().ok()?;
    if !(folder.is_dir() && ours(&folder) && about.is_file() && ours(&about)) {
        return None;
    }
    let mut text = String::new();
    file.take(4096).read_to_string(&mut text).ok()?;
    says(&text, &this_start()?)
}

fn says(text: &str, start: &str) -> Option<bool> {
    let of = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
    match (of("boot")? == start, of("seats")?) {
        (true, "open") => Some(true),
        (true, "wait") => Some(false),
        _ => None,
    }
}

#[derive(Serialize, Deserialize)]
struct Closed {
    start: Option<String>,
    why: String,
    /// The seats that were left closed and that nobody has opened since.
    seats: Vec<String>,
}

fn closed(dir: &Path) -> Option<Closed> {
    let c: Closed = serde_json::from_slice(&std::fs::read(dir.join(NAME)).ok()?).ok()?;
    (c.start == this_start()).then_some(c)
}

fn put(dir: &Path, c: &Closed) -> std::io::Result<()> {
    crate::stopnote::put(dir, NAME, &serde_json::to_vec(c).map_err(std::io::Error::other)?)
}

/// Keep in `dir` why these seats were not opened.
pub fn keep(dir: &Path, why: &str, seats: Vec<String>) -> std::io::Result<()> {
    put(dir, &Closed { start: this_start(), why: why.into(), seats })
}

/// Why seats were not opened after this start, as long as one of them is still
/// closed. One that was stopped or removed since does not count.
pub fn reason(dir: &Path) -> Option<String> {
    let c = closed(dir)?;
    let scope = Scope::current();
    match Store::open().and_then(|s| s.load()) {
        Ok(all) if !c.seats.iter().any(|n| all.find(&scope, n).is_some_and(|s| s.enabled)) => None,
        _ => Some(c.why),
    }
}

/// This seat runs. Call with the lock of the seats file held.
pub fn opened(dir: &Path, name: &str) {
    let Some(mut c) = closed(dir) else { return };
    c.seats.retain(|n| n != name);
    if c.seats.is_empty() {
        forget(dir);
    } else if let Err(e) = put(dir, &c) {
        crate::dbg_log(&format!("seat: could not note that {name} is open: {e}"));
    }
}

/// The seats are opened.
pub fn forget(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(NAME));
}
