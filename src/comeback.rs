//! An app server from before stops needed a confirmed note ([`crate::stopnote`])
//! ends on any stop message. The desktop brings it back with the seats that ran,
//! but not for ever: whatever sent the stop may do so again each time.
//!
//! The times are in the instance folder, so a reload of the desktop does not
//! start the count over. `tuiui start` does.

use serde::{Deserialize, Serialize};
use std::path::Path;

const NAME: &str = "comebacks";
/// This often within [`WINDOW_S`] the app server is brought back.
const LIMIT: usize = 3;
/// In seconds.
const WINDOW_S: u64 = 600;

/// What to say once the limit is reached.
pub const STAYS_OFF: &str = "the app server was stopped 3 times without a confirmation and stays off; `tuiui start` opens it again";

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct Comebacks {
    /// When it was brought back, in seconds since 1970, oldest first.
    times: Vec<u64>,
    /// The limit was reached, and no app server has run since.
    off: bool,
}

impl Comebacks {
    /// Whether to bring it back once more at `now`, which counts.
    fn once_more(&mut self, now: u64) -> bool {
        self.times.retain(|t| *t <= now && now - *t < WINDOW_S);
        self.off = self.times.len() >= LIMIT;
        if !self.off {
            self.times.push(now);
        }
        !self.off
    }
}

/// A file that is missing or cannot be read counts as none.
fn load(dir: &Path) -> Comebacks {
    std::fs::read(dir.join(NAME)).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default()
}

fn save(dir: &Path, c: &Comebacks) -> std::io::Result<()> {
    crate::stopnote::put(dir, NAME, &serde_json::to_vec(c).map_err(std::io::Error::other)?)
}

/// Whether to bring back the app server of the instance in `dir`. It counts
/// before anything is started. What cannot be counted has no limit, so then no.
pub fn once_more(dir: &Path) -> bool {
    let mut c = load(dir);
    let yes = c.once_more(std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs()));
    match save(dir, &c) {
        Ok(()) => yes,
        Err(e) => {
            crate::dbg_log(&format!("daemon: cannot count how often the app server came back: {e}"));
            false
        }
    }
}

/// Whether the limit keeps the app server off.
pub fn stays_off(dir: &Path) -> bool {
    load(dir).off
}

/// An app server runs again, whoever started it. The count stays.
pub fn runs_again(dir: &Path) {
    let c = load(dir);
    if c.off {
        let _ = save(dir, &Comebacks { off: false, ..c });
    }
}

/// A person starts tuiui: count from the beginning.
pub fn forget(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(NAME));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_times_in_ten_minutes_and_then_it_stays_off() {
        let mut c = Comebacks::default();
        assert!(c.once_more(1000) && c.once_more(1010) && c.once_more(1500));
        assert!(!c.once_more(1599) && c.off, "the fourth");
        assert!(c.once_more(1600) && !c.off, "the first is ten minutes old");
        assert!(!c.once_more(1601), "one that was refused does not count, the others do");
        let mut c = Comebacks { times: vec![5000, 5001, 5002], off: false };
        assert!(c.once_more(10), "the clock was set back");
    }

    #[test]
    fn the_count_outlives_the_desktop_and_ends_with_a_start() {
        let dir = std::env::temp_dir().join(format!("tuiui-back-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!stays_off(&dir));
        assert!((0..3).all(|_| once_more(&dir)) && !stays_off(&dir));
        assert!(!once_more(&dir) && stays_off(&dir));
        runs_again(&dir);
        assert!(!stays_off(&dir) && !once_more(&dir), "an app was opened: it is on, and still counted");
        forget(&dir);
        assert!(!stays_off(&dir) && once_more(&dir));
        std::fs::write(dir.join(NAME), "{half").unwrap();
        assert!(!stays_off(&dir) && once_more(&dir), "unreadable counts as none");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing else is left there");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!once_more(&dir), "cannot be counted");
    }
}
