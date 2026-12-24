//! Restart decisions for saved seats that exit by themselves (tsk-cednkh).
//!
//! Pure logic: every function takes the current time (epoch seconds) as an
//! argument, so the daemon injects time and the rules are tested without
//! waiting. The daemon owns the state (a 0600 file in the instance's socket
//! directory, so the count survives a reload); this module only decides.
//!
//! The rules (card tsk-cednkh):
//! - The first restart is after 5 s, doubling per consecutive restart, up to a
//!   cap of 5 min.
//! - Five exits within 30 min give up (`failed`).
//! - Ten minutes of running resets the count and the chain.
//! - A manual `seat start` clears `failed`. The exit count is kept (the card
//!   says the count survives and only a ten-minute run resets it), so a seat
//!   that keeps crashing gives up again until it runs healthily.

use serde::{Deserialize, Serialize};

/// Delay of the first restart, in seconds.
pub const FIRST_DELAY_S: u64 = 5;
/// Upper bound of the restart delay, in seconds.
pub const MAX_DELAY_S: u64 = 300;
/// Exits within the window that make the daemon give up.
pub const GIVE_UP_COUNT: usize = 5;
/// The give-up window, in seconds.
pub const GIVE_UP_WINDOW_S: u64 = 1800;
/// Running this long resets the count and the chain, in seconds.
pub const RESET_UPTIME_S: u64 = 600;

/// What to do after a seat exited by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    /// Restart after this many seconds.
    Restart(u64),
    /// Give up: too many exits within the window.
    GiveUp,
}

/// Per-seat restart bookkeeping, kept by the daemon between exits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatWatch {
    /// Exit times (epoch seconds, oldest first), inside the window.
    exits: Vec<u64>,
    /// When the seat was last started, if known.
    last_start: Option<u64>,
    /// Consecutive restarts already scheduled in the current chain.
    step: u32,
    /// The seat gave up; a manual start clears it.
    failed: bool,
}

/// The restart delay of the `step`-th consecutive restart in a chain.
fn delay_for(step: u32) -> u64 {
    let mult = 2u64.checked_pow(step).unwrap_or(u64::MAX);
    FIRST_DELAY_S.saturating_mul(mult).min(MAX_DELAY_S)
}

impl SeatWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// The seat was started (by hand or by the daemon). Clears `failed` and
    /// records the start for the ten-minute reset; the exit count and the
    /// chain are kept so the give-up limit still accumulates.
    pub fn note_start(&mut self, now: u64) {
        self.failed = false;
        self.last_start = Some(now);
    }

    /// The seat exited by itself at `now`. Decide what to do.
    pub fn note_exit(&mut self, now: u64) -> Decision {
        // A seat that ran the full ten minutes is healthy: the count and the
        // chain start over, and this exit does not grow the crash chain.
        let mut healthy = false;
        if let Some(started) = self.last_start {
            if now.saturating_sub(started) >= RESET_UPTIME_S {
                healthy = true;
                self.exits.clear();
                self.step = 0;
            }
        }
        // Only the window counts; older exits are pruned.
        self.exits.retain(|t| now.saturating_sub(*t) < GIVE_UP_WINDOW_S);
        self.exits.push(now);
        if self.exits.len() >= GIVE_UP_COUNT {
            self.failed = true;
            return Decision::GiveUp;
        }
        if healthy {
            // The healthy run reset the count and the chain (step = 0 above),
            // but this crash still advances the chain: it is the first exit of
            // the fresh chain (FIRST_DELAY_S now), and the next consecutive
            // crash must wait longer, not repeat 5 s (tsk-cednkh round-2 item
            // 7). Without this the early return would leave step at 0 and the
            // following crash would also be FIRST_DELAY_S.
            self.step = self.step.saturating_add(1).min(64);
            return Decision::Restart(FIRST_DELAY_S);
        }
        let delay = delay_for(self.step);
        // The chain advances: the next consecutive crash waits longer.
        self.step = self.step.saturating_add(1).min(64);
        Decision::Restart(delay)
    }

    /// Whether the seat gave up (too many exits within the window).
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Exits currently counted (inside the window).
    pub fn exit_count(&self) -> usize {
        self.exits.len()
    }

    /// Seed the exit history directly (for tests only): sets the counted exits
    /// without running the give-up logic, so a test can build up prior crashes
    /// before a healthy run and a crash.
    #[doc(hidden)]
    pub fn seed_exits_for_test(&mut self, exits: &[u64]) {
        self.exits.clear();
        self.exits.extend_from_slice(exits);
    }
}

/// The daemon-side watch state for one seat: the pure rules plus what the
/// daemon still owes it. Kept in [`SeatWatchState`] so a reload keeps the count
/// and a restart that is already scheduled is not lost.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatWatchEntry {
    /// The pure restart rules (exits, last start, chain, gave-up flag).
    #[serde(flatten)]
    pub watch: SeatWatch,
    /// A restart is scheduled for this epoch second. `None` = nothing pending.
    pub restart_at: Option<u64>,
    /// The app id whose exit has already been handled, so a relaunch (or an
    /// attach right after it) never counts or restarts the same exit twice.
    /// `None` until an exit is seen.
    pub handled_app: Option<u64>,
    /// The app id the seat's app is known to be running as (set when the seat
    /// watch first sees it alive). The start is noted only when this is a NEW
    /// app id, so a seat that runs for ten minutes keeps its `last_start` and
    /// the give-up count resets (review 12750 MUST FIX 1). Kept apart from
    /// `handled_app`: that one is the exit already drained; this one is the
    /// live program. `None` when no app is known to be running.
    pub running_app: Option<u64>,
    /// Whether the seat's app is known to be running (set when the seat watch
    /// first sees it, so a dead-but-unhandled exit is distinguishable from a
    /// seat that was never started).
    pub running: bool,
}

impl SeatWatchEntry {
    pub fn new() -> Self {
        Self::default()
    }
}

/// The whole watch file: per-seat state for every instance. Kept in the
/// instance's socket directory (mode `0600`), so a reload keeps the count and
/// two instances never share a file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeatWatchState {
    /// The start of the machine it belongs to ([`crate::atstart::this_start`]).
    /// Nothing that was pending before a restart of the machine still is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(default, rename = "seat", skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<SeatWatchEntryFor>,
}

/// One entry, tagged with the seat it belongs to. The seat name is the key; the
/// instance is implied by the file's location (one file per socket directory).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatWatchEntryFor {
    pub name: String,
    #[serde(flatten)]
    pub entry: SeatWatchEntry,
}

impl SeatWatchState {
    /// What still counts after the start `now`. A file of an older tuiui names
    /// no start and counts.
    pub fn of_start(self, now: Option<String>) -> SeatWatchState {
        let kept = if self.start.is_some() && self.start != now { SeatWatchState::default() } else { self };
        SeatWatchState { start: now, ..kept }
    }

    /// Parse the watch file. A missing or empty file holds no state; a corrupt
    /// one is treated as empty (the daemon starts the count over rather than
    /// failing to restart seats).
    pub fn parse(text: &str) -> SeatWatchState {
        toml::from_str(text).unwrap_or_default()
    }

    pub fn to_toml(&self) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(self)
    }

    /// The entry for `name`, or a fresh one.
    pub fn entry_mut(&mut self, name: &str) -> &mut SeatWatchEntry {
        if !self.entries.iter().any(|e| e.name == name) {
            self.entries.push(SeatWatchEntryFor { name: name.to_string(), entry: SeatWatchEntry::new() });
        }
        // Safe: the entry was just ensured above.
        &mut self.entries.iter_mut().find(|e| e.name == name).unwrap().entry
    }

    /// The entry for `name`, if any.
    pub fn entry(&self, name: &str) -> Option<&SeatWatchEntry> {
        self.entries.iter().find(|e| e.name == name).map(|e| &e.entry)
    }
}

impl SeatWatchEntry {
    /// Whether a restart is due at `now` (and not yet fired).
    pub fn restart_due(&self, now: u64) -> bool {
        self.restart_at.is_some_and(|t| now >= t)
    }

    /// Clear a scheduled restart (it fired, or the seat was started by hand).
    pub fn clear_restart(&mut self) {
        self.restart_at = None;
    }
}

/// The watch file path inside the instance's socket directory.
pub fn state_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("seatwatch.toml")
}

/// Load the watch state from `dir`. A missing file is empty; an unreadable or
/// corrupt one is empty too (never an error: the daemon restarts seats with a
/// fresh count rather than refusing to restart them).
pub fn load(dir: &std::path::Path) -> SeatWatchState {
    match std::fs::read_to_string(state_path(dir)) {
        Ok(text) => SeatWatchState::parse(&text),
        Err(_) => SeatWatchState::default(),
    }
}

/// Write the watch state to `dir`, mode `0600`, in one step (a temp file
/// renamed over the target), so a reader never sees a half-written file. The
/// directory is created if needed. Errors are returned but the daemon treats a
/// failed write as non-fatal (the count simply is not persisted this round).
pub fn save(dir: &std::path::Path, state: &SeatWatchState) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let text = state.to_toml().map_err(std::io::Error::other)?;
    std::fs::create_dir_all(dir)?;
    let target = state_path(dir);
    let tmp = target.with_file_name(format!(".seatwatch.toml.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let done = (|| {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &target)
    })();
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_restart_is_after_five_seconds() {
        let mut w = SeatWatch::new();
        w.note_start(0);
        assert_eq!(w.note_exit(1), Decision::Restart(5));
    }

    #[test]
    fn delays_double_and_cap_at_five_minutes() {
        // A seat that crashes about every nine minutes (uptime under the
        // ten-minute reset) grows the chain: 5, 10, 20, 40, 80, 160, then the
        // 300 s cap. The exits stay four inside the window (the oldest is
        // pruned once they spread past 30 min), so the give-up limit is never
        // reached and the chain runs to the cap.
        let mut w = SeatWatch::new();
        let mut delays = Vec::new();
        let mut t = 0u64;
        w.note_start(t);
        for _ in 0..8 {
            t += 545; // a crash about nine minutes after the last start
            delays.push(w.note_exit(t));
            w.note_start(t + 5);
        }
        assert_eq!(
            delays,
            vec![
                Decision::Restart(5),
                Decision::Restart(10),
                Decision::Restart(20),
                Decision::Restart(40),
                Decision::Restart(80),
                Decision::Restart(160),
                Decision::Restart(300),
                Decision::Restart(300),
            ]
        );
    }

    #[test]
    fn five_exits_within_thirty_minutes_gives_up() {
        let mut w = SeatWatch::new();
        w.note_start(0);
        assert_eq!(w.note_exit(10), Decision::Restart(5));
        w.note_start(20);
        assert_eq!(w.note_exit(30), Decision::Restart(10));
        w.note_start(40);
        assert_eq!(w.note_exit(50), Decision::Restart(20));
        w.note_start(60);
        assert_eq!(w.note_exit(70), Decision::Restart(40));
        w.note_start(80);
        assert_eq!(w.note_exit(90), Decision::GiveUp);
        assert!(w.failed(), "five exits in the window must give up");
        assert_eq!(w.exit_count(), 5);
    }

    #[test]
    fn ten_minute_run_resets_count_and_chain() {
        let mut w = SeatWatch::new();
        w.note_start(0);
        assert_eq!(w.note_exit(10), Decision::Restart(5)); // exits=[10], step=1
        w.note_start(620); // last_start=620
        // This exit runs 630 s, at or past the ten-minute reset.
        assert_eq!(w.note_exit(1250), Decision::Restart(5));
        assert_eq!(w.exit_count(), 1, "the ten-minute run cleared the old exit");
        w.note_start(1255);
        // The chain advanced past the reset: the healthy-run crash was the
        // first of the fresh chain (5 s), so this next crash takes the second
        // delay (10 s), not another 5 s.
        assert_eq!(w.note_exit(1300), Decision::Restart(10));
    }

    #[test]
    fn manual_start_clears_failed() {
        let mut w = SeatWatch::new();
        w.note_start(0);
        for t in [10u64, 30, 50, 70, 90] {
            w.note_exit(t);
        }
        assert!(w.failed());
        w.note_start(100); // `seat start <name>`
        assert!(!w.failed(), "a manual start clears failed");
        assert_eq!(w.exit_count(), 5, "the exit count is kept");
    }

    #[test]
    fn the_watch_state_round_trips_through_the_file() {
        let dir = std::env::temp_dir().join(format!("seatwatch-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut st = SeatWatchState::default();
        {
            let e = st.entry_mut("sleeper");
            e.watch.note_start(1000);
            e.watch.note_exit(1010); // schedules a restart
            e.restart_at = Some(1015);
            e.handled_app = Some(7);
            e.running = true;
        }
        save(&dir, &st).unwrap();
        // The file is readable by this user only.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(state_path(&dir)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let back = load(&dir);
        assert_eq!(back, st, "the state survives the file");
        let e = back.entry("sleeper").unwrap();
        assert_eq!(e.restart_at, Some(1015), "the pending restart survives");
        assert_eq!(e.handled_app, Some(7), "the handled app survives");
        assert!(e.running);
        assert_eq!(e.watch.exit_count(), 1, "the exit count survives");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_file_is_empty_not_an_error() {
        let dir = std::env::temp_dir().join(format!("seatwatch-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(state_path(&dir), "not toml at all {{{").unwrap();
        let st = load(&dir);
        assert!(st.entries.is_empty(), "a corrupt file starts the count over");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
