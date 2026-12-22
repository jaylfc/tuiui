//! The line that says an app did not get what was typed or pasted.

use crate::apphost::proto::InputOutcome;
use crate::buffer::CellBuffer;
use std::time::Duration;

/// How long the line stays.
pub const SHOWN_FOR: Duration = Duration::from_secs(6);

/// What to say, or `None` when nothing was lost.
pub fn text(outcome: InputOutcome) -> Option<&'static str> {
    match outcome {
        InputOutcome::Full => Some(" Not delivered: this app is not reading its input "),
        InputOutcome::EnterHeld => Some(" Enter not sent: earlier input was lost. Press again to send. "),
        InputOutcome::Queued | InputOutcome::Gone => None,
    }
}

/// Draw it over the bottom row of the `w` by `h` area at the top left of `buf`.
pub fn draw(buf: &mut CellBuffer, w: i32, h: i32, outcome: InputOutcome) {
    let Some(text) = text(outcome) else { return };
    let t = crate::theme::current();
    let y = h.min(buf.height()) - 1;
    for (x, ch) in (0..w.min(buf.width())).zip(text.chars()) {
        buf.set(x, y, crate::cell::Cell { ch, fg: t.desktop_bg, bg: t.accent, attrs: Default::default() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_covers_the_bottom_row_of_the_visible_part_only() {
        let mut buf = CellBuffer::new(20, 5);
        draw(&mut buf, 10, 3, InputOutcome::Full);
        let row = |y| (0..20).map(|x| buf.get(x, y).unwrap().ch).collect::<String>();
        assert_eq!(row(2).trim_end(), " Not deliv");
        assert_eq!((row(1).trim(), row(4).trim()), ("", ""));
    }
}
