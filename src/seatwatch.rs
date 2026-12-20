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
        // The chain restarted from the first delay, not the second.
        assert_eq!(w.note_exit(1300), Decision::Restart(5));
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
}