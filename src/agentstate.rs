//! Agent state: a pure mapping from a Claude Code session's status and app
//! liveness to one of `working`, `idle`, `blocked`, `exited`, `unknown`.
//! `paused` comes from the system instead: the tool is stopped, e.g. with `Ctrl+Z`.
//! Never a guess from screen text (see
//! `docs/superpowers/specs/2026-12-16-default-agent-env.md` section 1).
//!
//! `tuiui ps --json` reports `state`, `state_since` (ms) and `waiting_for`
//! per app; `tuiui wait` polls until a state is reached.

use crate::claude::SessionRef;
use serde::Serialize;

/// The agent state of one hosted app.
///
/// Serialises as a lowercase string (`"working"`, `"idle"`, `"blocked"`,
/// `"exited"`, `"paused"`, `"unknown"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Working,
    Idle,
    Blocked,
    Exited,
    /// A known coding tool is stopped by the system (`Ctrl+Z`).
    Paused,
    #[default]
    Unknown,
}

impl State {
    /// The lowercase string `tuiui ps --json` prints.
    pub fn as_str(&self) -> &'static str {
        match self {
            State::Working => "working",
            State::Idle => "idle",
            State::Blocked => "blocked",
            State::Exited => "exited",
            State::Paused => "paused",
            State::Unknown => "unknown",
        }
    }
}

/// Map a Claude session (from `~/.claude/sessions/<pid>.json`) plus app
/// liveness to a `State`. Pure: no socket, no file system, no screen text.
pub fn state_of(session: Option<&SessionRef>, alive: bool) -> State {
    if !alive {
        return State::Exited;
    }
    match session.and_then(|s| s.status.as_deref()) {
        Some("busy") => State::Working,
        // "shell": the turn is over, only a background shell still runs.
        Some("idle" | "shell") => State::Idle,
        Some("waiting") => State::Blocked,
        _ => State::Unknown,
    }
}

/// When the state was last established: the session's `statusUpdatedAt` in
/// ms, or 0 when unknown (no session, no timestamp, or the app exited).
pub fn state_since(session: Option<&SessionRef>, alive: bool) -> u64 {
    if !alive {
        return 0;
    }
    session.map(|s| s.status_at).unwrap_or(0)
}

/// One `tuiui wait` poll's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitStep {
    /// A wanted state (or, for `change`, a transition) was reached: print it, exit 0.
    Reached(State, u64),
    /// The app exited and `exited` was not asked for: exit 4.
    Exited4,
    /// Keep polling.
    Pending,
}

/// Decide one `tuiui wait` poll. `seen` is `None` when the app has left the
/// roster, else `(alive, state, state_since)`. A listed app with
/// `alive == false` counts as exited too: the apphost keeps a dead entry until
/// a `Kill` reaps it, and its `state_since` is 0, so it must not go through
/// the `--after` freshness check (it would never pass). Pure, for tests.
pub fn wait_step(
    want: &[State],
    change: bool,
    after: Option<u64>,
    previous: &mut Option<State>,
    seen: Option<(bool, State, u64)>,
) -> WaitStep {
    let Some((_, state, since)) = seen.filter(|&(alive, _, _)| alive) else {
        return if change || want.contains(&State::Exited) {
            WaitStep::Reached(State::Exited, 0)
        } else {
            WaitStep::Exited4
        };
    };
    let fresh = after.is_none_or(|a| since > a);
    if want.contains(&state) && fresh {
        return WaitStep::Reached(state, since);
    }
    if change {
        let transition = previous.is_some_and(|p| p != state) && fresh;
        *previous = Some(state);
        if transition {
            return WaitStep::Reached(state, since);
        }
    }
    WaitStep::Pending
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_step_listed_dead_app_is_exited() {
        let mut prev = None;
        // Still listed, alive=false: exit 4 unless exited/change was asked for.
        let dead = Some((false, State::Exited, 0));
        assert_eq!(wait_step(&[State::Idle], false, None, &mut prev, dead), WaitStep::Exited4);
        assert_eq!(
            wait_step(&[State::Exited], false, Some(5000), &mut prev, dead),
            WaitStep::Reached(State::Exited, 0),
            "--after must not block reporting an exit"
        );
        assert_eq!(wait_step(&[], true, None, &mut prev, dead), WaitStep::Reached(State::Exited, 0));
        // Gone from the roster behaves the same.
        assert_eq!(wait_step(&[State::Idle], false, None, &mut prev, None), WaitStep::Exited4);
    }

    #[test]
    fn wait_step_reached_after_and_change() {
        let mut prev = None;
        let idle = Some((true, State::Idle, 100));
        assert_eq!(wait_step(&[State::Idle], false, None, &mut prev, idle), WaitStep::Reached(State::Idle, 100));
        assert_eq!(wait_step(&[State::Idle], false, Some(100), &mut prev, idle), WaitStep::Pending, "stale");
        // change: the first poll only records, a later different state reports.
        let mut prev = None;
        assert_eq!(wait_step(&[], true, None, &mut prev, idle), WaitStep::Pending);
        assert_eq!(wait_step(&[], true, None, &mut prev, idle), WaitStep::Pending);
        let busy = Some((true, State::Working, 200));
        assert_eq!(wait_step(&[], true, None, &mut prev, busy), WaitStep::Reached(State::Working, 200));
    }

    fn sess(status: &str, waiting_for: Option<&str>, status_at: u64) -> SessionRef {
        SessionRef {
            pid: 1,
            session_id: "s-1".into(),
            name: None,
            status: Some(status.into()),
            waiting_for: waiting_for.map(str::to_string),
            status_at,
        }
    }

    #[test]
    fn busy_maps_to_working() {
        let s = sess("busy", None, 0);
        assert_eq!(state_of(Some(&s), true), State::Working);
        assert_eq!(state_of(Some(&s), false), State::Exited);
    }

    #[test]
    fn idle_maps_to_idle() {
        let s = sess("idle", None, 0);
        assert_eq!(state_of(Some(&s), true), State::Idle);
        assert_eq!(state_since(Some(&s), true), 0);
    }

    /// Claude Code's word for: the turn is over, a background shell still runs.
    #[test]
    fn a_background_shell_maps_to_idle() {
        assert_eq!(state_of(Some(&sess("shell", None, 7)), true), State::Idle);
    }

    #[test]
    fn waiting_maps_to_blocked_with_waiting_for() {
        let s = sess("waiting", Some("input needed"), 0);
        assert_eq!(state_of(Some(&s), true), State::Blocked);
        assert_eq!(s.waiting_for.as_deref(), Some("input needed"));
    }

    #[test]
    fn unrecognised_status_is_unknown() {
        let s = sess("frobnicate", None, 1234);
        assert_eq!(state_of(Some(&s), true), State::Unknown);
    }

    #[test]
    fn missing_session_is_unknown() {
        assert_eq!(state_of(None, true), State::Unknown);
        assert_eq!(state_since(None, true), 0);
    }

    #[test]
    fn dead_app_is_exited() {
        let s = sess("idle", None, 5000);
        assert_eq!(state_of(Some(&s), false), State::Exited);
        assert_eq!(state_since(Some(&s), false), 0);
    }

    #[test]
    fn state_since_is_the_status_timestamp() {
        let s = sess("busy", None, 5000);
        assert_eq!(state_since(Some(&s), true), 5000);
        let s = sess("idle", None, 0);
        assert_eq!(state_since(Some(&s), true), 0);
    }

    #[test]
    fn state_serialises_lowercase() {
        let doc = serde_json::to_value(State::Blocked).unwrap();
        assert_eq!(doc, "blocked");
        let doc = serde_json::to_value(State::Unknown).unwrap();
        assert_eq!(doc, "unknown");
    }
}
