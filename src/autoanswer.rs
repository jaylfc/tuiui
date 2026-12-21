//! Automatic answers to confirmation prompts (`tuiui launch --answer`).
//!
//! A pure state machine, stepped once per frame and, while rules are pending,
//! once per idle-loop tick (the daemon must answer an unattended launch, and
//! the frame code only runs while a client is attached). Mirrors
//! [`crate::claude::PendingRename`]. Off unless `--answer` asks for it; there
//! are no built-in rules.

use std::time::{Duration, Instant};

/// One `TEXT=KEYS` rule from `tuiui launch --answer`, encoded at parse time.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AnswerSpec {
    /// The screen text that triggers the rule, matched within one row.
    pub text: String,
    /// The bytes to send, from `sendkeys::encode_keys`.
    pub keys: Vec<u8>,
}

/// What a rule should do this tick.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Wait,
    /// Send these bytes. The rule fires now and never again.
    Send(Vec<u8>),
    /// The rule is over: fired, timed out, or cancelled by the person typing.
    Finished,
}

/// How long TEXT must sit on one row before the rule fires: two consecutive
/// reads at least this far apart.
pub const MIN_STABLE: Duration = Duration::from_millis(250);

/// The effective `--answer-timeout` in seconds. `0` is the value a sender gets
/// when it omits the field (the serde default, and what the daemon passes for
/// apps it did not ask to answer); it means the 60 s default, not 1 s. Any
/// other value is clamped into the accepted 1..=600 range.
pub fn timeout_secs(answer_timeout: u64) -> u64 {
    if answer_timeout == 0 {
        60
    } else {
        answer_timeout.clamp(1, 600)
    }
}

/// A pending auto-answer rule for one app window.
#[derive(Debug)]
pub struct AnswerRule {
    spec: AnswerSpec,
    deadline: Instant,
    /// When TEXT was last seen on one row; `None` when no read shows it.
    seen: Option<Instant>,
    fired: bool,
}

impl AnswerRule {
    pub fn new(spec: AnswerSpec, deadline: Instant) -> AnswerRule {
        AnswerRule { spec, deadline, seen: None, fired: false }
    }

    /// The rule's screen text, for the debug log and `answers_unmatched`.
    pub fn text(&self) -> &str {
        &self.spec.text
    }

    /// Whether this rule already fired (its bytes went out).
    pub fn fired(&self) -> bool {
        self.fired
    }

    /// Decide this tick's action from the app's current screen, the clock, and
    /// whether the person typed into the app since the last step.
    ///
    /// The rule fires when TEXT sits on one row across two consecutive reads at
    /// least [`MIN_STABLE`] apart, at most once; it ends (without answering) at
    /// its deadline or the moment the person types into the app. `scrolled`
    /// says the app's view is scrolled back into history (not the live
    /// program), in which case nothing matches and the window stays reset.
    pub fn step(
        &mut self,
        screen: Option<&crate::buffer::CellBuffer>,
        now: Instant,
        person_typed: bool,
        scrolled: bool,
    ) -> Step {
        // The person taking over ends the rule at once, fired or not.
        if person_typed {
            return Step::Finished;
        }
        // A fired rule is done; the pump removes it, but a stray step must not
        // send the bytes twice.
        if self.fired {
            return Step::Finished;
        }
        // Every rule ends at its timeout.
        if now >= self.deadline {
            return Step::Finished;
        }
        let Some(grid) = screen else {
            // No screen to read (app gone between spawns): keep waiting.
            return Step::Wait;
        };
        // A scrolled-back view shows history, not the live program: never
        // match from it, and keep the two-reads window reset while scrolled.
        if scrolled {
            self.seen = None;
            return Step::Wait;
        }
        // TEXT must sit on ONE row: scan row by row, never across rows. Wide-char
        // spacer columns are skipped (the app never wrote them; tsk-cwqmjh item
        // 2), so a prompt's words either side of a wide char still match; real
        // spaces are kept.
        let on_row = (0..grid.height()).any(|y| {
            let row: String = (0..grid.width())
                .filter(|&x| !grid.is_spacer(x, y))
                .map(|x| grid.get(x, y).map(|c| c.ch).unwrap_or(' '))
                .collect();
            row.contains(&self.spec.text)
        });
        if !on_row {
            // The text vanished: the two-consecutive-reads window starts over.
            self.seen = None;
            return Step::Wait;
        }
        match self.seen {
            None => {
                self.seen = Some(now);
                Step::Wait
            }
            Some(first) if now.duration_since(first) >= MIN_STABLE => {
                self.fired = true;
                Step::Send(self.spec.keys.clone())
            }
            Some(_) => Step::Wait,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::CellBuffer;
    use crate::cell::Rgba;

    /// A screen with one row per entry, as an app would print it.
    fn grid(rows: &[&str]) -> CellBuffer {
        let mut g = CellBuffer::new(60, rows.len() as i32);
        for (y, r) in rows.iter().enumerate() {
            g.write_str(0, y as i32, r, Rgba::rgb(200, 200, 200), Rgba::rgb(0, 0, 0));
        }
        g
    }

    fn spec(text: &str, keys: &str) -> AnswerSpec {
        AnswerSpec { text: text.to_string(), keys: crate::sendkeys::encode_keys(keys).unwrap() }
    }

    const ANSWER_ROWS: [&str; 3] = ["Proceed with the delete?", "  \u{276e} No", "    Yes"];

    /// A rule fires when its text sits on one row across two consecutive reads
    /// at least MIN_STABLE apart, and then never again.
    #[test]
    fn fires_once_on_two_stable_reads() {
        let t0 = Instant::now();
        let mut r = AnswerRule::new(spec("Yes", "Down Enter"), t0 + Duration::from_secs(60));
        let g = grid(&ANSWER_ROWS);
        assert_eq!(r.step(Some(&g), t0, false, false), Step::Wait);
        assert_eq!(
            r.step(Some(&g), t0 + MIN_STABLE, false, false),
            Step::Send(vec![0x1b, b'[', b'B', b'\r']),
            "Down Enter must go out once the text has been stable"
        );
        assert!(r.fired());
        assert_eq!(r.step(Some(&g), t0 + MIN_STABLE * 2, false, false), Step::Finished);
    }

    /// One read alone never fires, and a read that loses the text resets the
    /// two-consecutive-reads requirement.
    #[test]
    fn one_read_alone_does_not_fire() {
        let t0 = Instant::now();
        let mut r = AnswerRule::new(spec("Yes", "Enter"), t0 + Duration::from_secs(60));
        let with = grid(&ANSWER_ROWS);
        let without = grid(&["Proceed with the delete?", "  \u{276e} No", "    Maybe"]);
        assert_eq!(r.step(Some(&with), t0, false, false), Step::Wait);
        // A single read is not enough, however recent.
        assert_eq!(r.step(Some(&with), t0 + Duration::from_millis(10), false, false), Step::Wait);
        // The text vanishing resets; the next stable window starts over.
        assert_eq!(r.step(Some(&without), t0 + Duration::from_millis(20), false, false), Step::Wait);
        assert_eq!(r.step(Some(&with), t0 + Duration::from_millis(30), false, false), Step::Wait);
        assert_eq!(
            r.step(Some(&with), t0 + Duration::from_millis(30) + MIN_STABLE, false, false),
            Step::Send(b"\r".to_vec())
        );
    }

    /// Every rule ends at its timeout, fired or not.
    #[test]
    fn not_after_the_timeout() {
        let t0 = Instant::now();
        let mut r = AnswerRule::new(spec("Yes", "Enter"), t0 + Duration::from_millis(300));
        let g = grid(&ANSWER_ROWS);
        assert_eq!(r.step(Some(&g), t0, false, false), Step::Wait);
        assert_eq!(
            r.step(Some(&g), t0 + Duration::from_millis(400), false, false),
            Step::Finished,
            "a rule past its deadline ends without answering"
        );
        assert!(!r.fired());
    }

    /// Any key or paste from the person to the app ends the rule at once.
    #[test]
    fn cancelled_by_person_typing() {
        let t0 = Instant::now();
        let mut r = AnswerRule::new(spec("Yes", "Enter"), t0 + Duration::from_secs(60));
        let g = grid(&ANSWER_ROWS);
        assert_eq!(r.step(Some(&g), t0, false, false), Step::Wait);
        assert_eq!(
            r.step(Some(&g), t0 + Duration::from_millis(100), true, false),
            Step::Finished,
            "the person typing must cancel the rule even mid-window"
        );
        assert!(!r.fired());
    }

    /// Text that never appears is ignored until the timeout.
    #[test]
    fn other_text_is_ignored() {
        let t0 = Instant::now();
        let mut r = AnswerRule::new(spec("Yes", "Enter"), t0 + Duration::from_millis(300));
        let g = grid(&["Working...", "nothing to answer here"]);
        for i in 0..10 {
            assert_eq!(r.step(Some(&g), t0 + Duration::from_millis(i * 20), false, false), Step::Wait);
        }
        assert_eq!(r.step(Some(&g), t0 + Duration::from_millis(400), false, false), Step::Finished);
        assert!(!r.fired());
    }

    /// The text must sit on ONE row: a marker on the wrong row does not fire.
    #[test]
    fn marker_on_the_wrong_row_does_not_fire() {
        let t0 = Instant::now();
        // The rule wants the marker on "Yes"; the screen has it on "No".
        let mut r = AnswerRule::new(spec("\u{276e} Yes", "Enter"), t0 + Duration::from_secs(60));
        let g = grid(&ANSWER_ROWS);
        for i in 0..10 {
            assert_eq!(
                r.step(Some(&g), t0 + Duration::from_millis(i * 100), false, false),
                Step::Wait,
                "a marker on the wrong row must not match"
            );
        }
        assert!(!r.fired());
    }

    /// A scrolled-back view shows history, not the live program: nothing
    /// matches while scrolled, and the two-reads window stays reset, so
    /// scrolling back onto an old prompt and forward again starts over.
    #[test]
    fn a_scrolled_view_never_matches_and_keeps_the_window_reset() {
        let t0 = Instant::now();
        let mut r = AnswerRule::new(spec("Yes", "Enter"), t0 + Duration::from_secs(60));
        let g = grid(&ANSWER_ROWS);
        // Scrolled: even repeated stable reads never match.
        for i in 0..6 {
            assert_eq!(r.step(Some(&g), t0 + Duration::from_millis(i * 200), false, true), Step::Wait);
        }
        // Back to live: the window starts over, and fires only after two reads.
        assert_eq!(r.step(Some(&g), t0 + Duration::from_secs(2), false, false), Step::Wait);
        assert_eq!(
            r.step(Some(&g), t0 + Duration::from_secs(2) + MIN_STABLE, false, false),
            Step::Send(b"\r".to_vec())
        );
    }

    /// `0` (the serde default a sender gets when it omits `--answer-timeout`)
    /// means the 60 s default, not 1 s; other values clamp into 1..=600.
    #[test]
    fn a_zero_timeout_means_the_sixty_second_default() {
        assert_eq!(timeout_secs(0), 60, "0 is the omitted-field default: 60 s");
        assert_eq!(timeout_secs(1), 1);
        assert_eq!(timeout_secs(30), 30);
        assert_eq!(timeout_secs(600), 600);
        assert_eq!(timeout_secs(601), 600, "above the range clamps to 600");
    }

    /// tsk-cwqmjh item 2: a wide char occupies two columns; the second is a
    /// SPACER the app never wrote (the emulator fills it), and the wire now
    /// carries which columns are spacers. The matcher must skip them, so a
    /// prompt whose words sit either side of a wide char still matches as one
    /// row. Real spaces (the app wrote them) are NOT spacers and stay.
    #[test]
    fn wide_char_spacer_columns_are_skipped_by_the_matcher() {
        let t0 = Instant::now();
        // Simulate a real terminal grid: each wide char occupies TWO columns.
        // 漢 at cols 0-1 (col 0 = char, col 1 = spacer), 字 at cols 2-3 (col 2
        // = char, col 3 = spacer), then "Yes" at cols 4-6. The rule's TEXT
        // "漢字Yes" should match with spacers skipped: 漢(col 0) + 字(col 2)
        // + Y(col 4) + e(col 5) + s(col 6) = "漢字Yes". (Real spaces are
        // covered by the next test; here there is none.)
        let mut g = CellBuffer::new(20, 1);
        // Write chars at their terminal positions (not write_str, which packs
        // them at consecutive columns).
        g.set(0, 0, crate::cell::Cell { ch: '漢', fg: Rgba::rgb(200, 200, 200), bg: Rgba::rgb(0, 0, 0), attrs: Default::default() });
        g.set(2, 0, crate::cell::Cell { ch: '字', fg: Rgba::rgb(200, 200, 200), bg: Rgba::rgb(0, 0, 0), attrs: Default::default() });
        g.write_str(4, 0, "Yes", Rgba::rgb(200, 200, 200), Rgba::rgb(0, 0, 0));
        // Mark the spacer columns the emulator fills: col 1 (after 漢) and
        // col 3 (after 字).
        g.mark_spacer(1, 0);
        g.mark_spacer(3, 0);
        let mut r = AnswerRule::new(spec("漢字Yes", "Enter"), t0 + Duration::from_secs(60));
        assert_eq!(r.step(Some(&g), t0, false, false), Step::Wait, "one read is never enough");
        assert_eq!(
            r.step(Some(&g), t0 + MIN_STABLE, false, false),
            Step::Send(b"\r".to_vec()),
            "the spacers must be skipped so 漢字Yes matches across the wide chars"
        );
    }

    /// Real spaces are NOT spacers: a rule whose TEXT contains a real space
    /// still matches, and a TEXT that joins two words with no space does NOT
    /// match a row that has a real space between them. (Guards against the
    /// spacer fix over-reaching and deleting every space.)
    #[test]
    fn real_spaces_are_kept_and_never_treated_as_spacers() {
        let t0 = Instant::now();
        let mut g = CellBuffer::new(20, 1);
        g.write_str(0, 0, "A B", Rgba::rgb(200, 200, 200), Rgba::rgb(0, 0, 0));
        // No spacer columns at all: the space in "A B" is a real space.
        let mut r = AnswerRule::new(spec("A B", "Enter"), t0 + Duration::from_secs(60));
        assert_eq!(r.step(Some(&g), t0, false, false), Step::Wait);
        assert_eq!(
            r.step(Some(&g), t0 + MIN_STABLE, false, false),
            Step::Send(b"\r".to_vec()),
            "a real space is kept, so 'A B' matches"
        );
        // A TEXT with no space must NOT match the row that has one.
        let mut r2 = AnswerRule::new(spec("AB", "Enter"), t0 + Duration::from_secs(60));
        assert_eq!(r2.step(Some(&g), t0, false, false), Step::Wait);
        assert_eq!(r2.step(Some(&g), t0 + MIN_STABLE, false, false), Step::Wait, "a real space is not a spacer: 'AB' must not match 'A B'");
    }
}
