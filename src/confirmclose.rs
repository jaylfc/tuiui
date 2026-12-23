//! The confirm-close dialog: a modal "are you sure?" shown when the user clicks
//! the titlebar ✕ on an **app** window, because closing it kills the running
//! process. Built-in panels (Store / Settings / File Manager) close without a
//! prompt and never open this dialog.
//!
//! Like [`crate::powermenu`], the widget is pure UI state + geometry — it never
//! touches the session. A click reports the chosen [`CloseAction`] (Detach keeps
//! the app running, Kill closes it); the keyboard default is Detach.

use crate::buffer::CellBuffer;
use crate::cell::Cell;
use crate::compositor::Layer;
use crate::geometry::{Point, Rect};
use crate::window::WindowId;

/// Modal confirm-close dialog. Holds the window awaiting confirmation (with its
/// title for the message), or `None` when nothing is pending.
#[derive(Default)]
pub struct ConfirmClose {
    target: Option<(WindowId, String)>,
    selected: usize,
}

// ── Geometry (shared by render + hit-test so they can never drift) ──────────────

/// Fixed button widths and the gap between neighbours.
const DETACH_W: i32 = 10;
const KILL_W: i32 = 8;
const CANCEL_W: i32 = 10;
const BTN_GAP: i32 = 2;
/// Row span of all three buttons laid end to end.
const BUTTONS_W: i32 = DETACH_W + BTN_GAP + KILL_W + BTN_GAP + CANCEL_W;

/// The centered dialog box. Never narrower than the buttons plus a 2-cell margin
/// each side, so on any screen wide enough for that the buttons fit inside.
fn dialog_rect(w: i32, h: i32) -> Rect {
    let box_w = 52.min((w - 2).max(BUTTONS_W + 4));
    let box_h = 7.min((h - 1).max(5));
    Rect::new((w - box_w) / 2, ((h - box_h) / 2).max(0), box_w, box_h)
}

/// Screen rects of the dialog's `(Detach, Kill, Cancel)` buttons, laid out
/// sequentially left to right (each starts `BTN_GAP` after the previous one
/// ends), so they can never overlap, even if a very narrow screen clips them.
fn dialog_buttons(w: i32, h: i32) -> (Rect, Rect, Rect) {
    let d = dialog_rect(w, h);
    let by = d.y + d.h - 2;
    let x0 = d.x + 2 + ((d.w - 4 - BUTTONS_W) / 2).max(0);
    let detach = Rect::new(x0, by, DETACH_W, 1);
    let kill = Rect::new(detach.x + detach.w + BTN_GAP, by, KILL_W, 1);
    let cancel = Rect::new(kill.x + kill.w + BTN_GAP, by, CANCEL_W, 1);
    (detach, kill, cancel)
}

/// What a click on the dialog chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// Minimize the window; the app keeps running.
    Detach(WindowId),
    /// Close the window and kill the app.
    Kill(WindowId),
    /// Dismiss the dialog, nothing else.
    Cancel,
}

impl ConfirmClose {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the dialog is showing. While true it is modal and the session
    /// routes clicks/keys to it.
    pub fn is_open(&self) -> bool {
        self.target.is_some()
    }

    /// Open the dialog for `id` (showing `title` in the message).
    pub fn open(&mut self, id: WindowId, title: String) {
        self.target = Some((id, title));
        self.selected = 0;
    }

    /// Dismiss without closing the window.
    pub fn close(&mut self) {
        self.target = None;
        self.selected = 0;
    }

    /// The window awaiting confirmation, if any.
    pub fn target(&self) -> Option<WindowId> {
        self.target.as_ref().map(|(id, _)| *id)
    }

    /// Move selection to the next button (wraps around).
    pub fn select_next(&mut self) {
        self.selected = (self.selected + 1) % 3;
    }

    /// Move selection to the previous button (wraps around).
    pub fn select_prev(&mut self) {
        self.selected = (self.selected + 2) % 3;
    }

    /// Route a click while open. Returns the chosen action when a button is hit
    /// (or the click lands outside the box, which cancels); a click inside the
    /// box but on no button is consumed with no action. The dialog dismisses
    /// whenever an action is returned.
    pub fn on_click(&mut self, p: Point, w: i32, h: i32) -> Option<CloseAction> {
        let id = self.target()?;
        let (detach, kill, cancel) = dialog_buttons(w, h);
        let action = if detach.contains(p) {
            CloseAction::Detach(id)
        } else if kill.contains(p) {
            CloseAction::Kill(id)
        } else if cancel.contains(p) || !dialog_rect(w, h).contains(p) {
            CloseAction::Cancel
        } else {
            return None;
        };
        self.close();
        Some(action)
    }

    /// Centre of button `i` (0 Detach, 1 Kill, 2 Cancel), for session tests.
    #[doc(hidden)]
    pub fn button_center_for_test(&self, i: usize, w: i32, h: i32) -> Point {
        let (d, k, c) = dialog_buttons(w, h);
        let r = [d, k, c][i];
        Point::new(r.x + r.w / 2, r.y)
    }

    /// Keyboard confirm (Enter / y): returns the action of the currently
    /// selected button (Detach / Kill / Cancel). The dialog dismisses when an
    /// action is returned.
    pub fn confirm(&mut self) -> Option<CloseAction> {
        let id = self.target()?;
        let action = match self.selected {
            0 => CloseAction::Detach(id),
            1 => CloseAction::Kill(id),
            _ => CloseAction::Cancel,
        };
        self.close();
        Some(action)
    }

    /// Keyboard cancel (Esc / n). Dismisses without closing.
    pub fn cancel(&mut self) {
        self.close();
    }

    /// Compositor layer for the dialog (empty when closed). Same visual style as
    /// the power-menu confirm dialog so the two read as one design.
    pub fn render(&self, w: i32, h: i32) -> Vec<Layer> {
        let (_, title) = match &self.target {
            Some(t) => t,
            None => return Vec::new(),
        };
        let t = crate::theme::current();
        let d = dialog_rect(w, h);
        let mut buf = CellBuffer::new(d.w, d.h);
        buf.fill(Cell { ch: ' ', fg: t.text, bg: t.window_bg, attrs: Default::default() });
        // Title bar.
        for x in 0..d.w {
            buf.set(x, 0, Cell { ch: ' ', fg: t.title_fg, bg: t.title_focus, attrs: Default::default() });
        }
        buf.write_str(2, 0, " tuiui ", t.title_fg, t.title_focus);
        // Border.
        let b = |ch: char| Cell { ch, fg: t.border, bg: t.window_bg, attrs: Default::default() };
        for y in 1..d.h {
            buf.set(0, y, b('│'));
            buf.set(d.w - 1, y, b('│'));
        }
        for x in 0..d.w {
            buf.set(x, d.h - 1, b('─'));
        }
        buf.set(0, d.h - 1, b('╰'));
        buf.set(d.w - 1, d.h - 1, b('╯'));
        // Message: `Close "<title>"?` plus a line saying what Detach does; a long
        // title is truncated so the message fits inside the box.
        let avail = (d.w as usize).saturating_sub(4);
        let suffix = "?";
        let head = "Close \"";
        let budget = avail.saturating_sub(head.len() + 1 + suffix.len());
        let shown: String = if title.chars().count() > budget {
            let mut s: String = title.chars().take(budget.saturating_sub(1)).collect();
            s.push('…');
            s
        } else {
            title.clone()
        };
        let msg = format!("{head}{shown}\"{suffix}");
        buf.write_str(2, 2, &msg, t.text, t.window_bg);
        // Only when a free row sits above the buttons (tiny screens drop it).
        if d.h - 2 > 3 {
            buf.write_str(2, 3, "Detach keeps it running.", t.text, t.window_bg);
        }
        // Buttons (local coords; pad labels to fill their hit rects). The selected
        // button is drawn highlighted (`Theme::picked_button`), others unselected.
        let (detach, kill, cancel) = dialog_buttons(w, h);
        let buttons = [(detach, "Detach"), (kill, "Kill"), (cancel, "Cancel")];
        for (i, (r, label)) in buttons.iter().enumerate() {
            let label_s = format!("{:^width$}", label, width = r.w as usize);
            let (fg, bg) = if i == self.selected {
                t.picked_button()
            } else if i == 1 {
                (t.close_fg, t.active_bg)
            } else {
                (t.text, t.active_bg)
            };
            buf.write_str(r.x - d.x, r.y - d.y, &label_s, fg, bg);
        }
        vec![Layer { z: 6000, origin: Point::new(d.x, d.y), buf, opacity: 1.0, scissor: None }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn center(r: Rect) -> Point {
        Point::new(r.x + r.w / 2, r.y + r.h / 2)
    }

    /// UI-acceptance text capture (bus 11844 blocker 3). Renders the dialog at a
    /// given screen width with focus on button `i` (0 Detach, 1 Kill, 2 Cancel)
    /// and dumps the dialog's cells to text. On the button row, a cell carrying
    /// the theme's `title_focus` background (the highlight the real compositor
    /// paints for the focused button) is marked `#`; every other cell is drawn as
    /// its glyph. The title bar is drawn normally so it is not confused with the
    /// button focus marker.
    fn capture_dialog(w: i32, h: i32, focus: usize) -> String {
        let mut c = ConfirmClose::new();
        c.open(WindowId(1), "htop".into());
        for _ in 0..focus {
            c.select_next();
        }
        let layer = c.render(w, h).remove(0);
        let t = crate::theme::current();
        // Only the button row gets the focus marker; the title bar also uses
        // title_focus as its background, so it must not be marked.
        let d = dialog_rect(w, h);
        let (_, _, cancel) = dialog_buttons(w, h);
        let button_row_local = cancel.y - d.y;
        let mut out = String::new();
        for y in 0..layer.buf.height() {
            let mut row = String::new();
            for x in 0..layer.buf.width() {
                let cell = layer.buf.get(x, y).copied().unwrap_or_default();
                let on_button_row = y == button_row_local;
                if on_button_row && cell.bg == t.picked_button().1 && cell.ch != ' ' {
                    row.push('#');
                } else {
                    row.push(cell.ch);
                }
            }
            out.push_str(row.trim_end());
            out.push('\n');
        }
        out
    }

    #[test]
    fn ui_acceptance_capture_focus_on_each_button_at_widths_36_and_normal() {
        let mut report = String::new();
        for (label, w) in [("width 36", 36), ("width 120 (normal)", 120)] {
            for (focus, name) in [(0usize, "Detach"), (1, "Kill"), (2, "Cancel")] {
                report.push_str(&format!("\n=== {label}, focus on {name} ===\n{}", capture_dialog(w, 24, focus)));
            }
        }
        eprintln!("{report}");
        // Sanity: in every capture at least one non-space cell really carries the
        // focus-highlight background (not just a moved index).
        for (w, focus) in [(36i32, 0usize), (36, 1), (36, 2), (120, 0), (120, 1), (120, 2)] {
            let mut c = ConfirmClose::new();
            c.open(WindowId(1), "htop".into());
            for _ in 0..focus {
                c.select_next();
            }
            let t = crate::theme::current();
            let layer = c.render(w, 24).remove(0);
            let any_highlight = (0..layer.buf.height()).any(|y| {
                (0..layer.buf.width())
                    .any(|x| layer.buf.get(x, y).is_some_and(|cell| cell.bg == t.picked_button().1 && cell.ch != ' '))
            });
            assert!(any_highlight, "w={w} focus={focus}: a button renders with the focus highlight");
        }
    }

    #[test]
    fn opens_and_reports_target() {
        let mut c = ConfirmClose::new();
        assert!(!c.is_open());
        c.open(WindowId(7), "vim".into());
        assert!(c.is_open());
        assert_eq!(c.target(), Some(WindowId(7)));
    }

    #[test]
    fn click_kill_returns_kill_and_dismisses() {
        let (w, h) = (120, 40);
        let mut c = ConfirmClose::new();
        c.open(WindowId(3), "htop".into());
        let (_, kill, _) = dialog_buttons(w, h);
        assert_eq!(c.on_click(center(kill), w, h), Some(CloseAction::Kill(WindowId(3))));
        assert!(!c.is_open());
    }

    #[test]
    fn click_detach_returns_detach_and_dismisses() {
        let (w, h) = (120, 40);
        let mut c = ConfirmClose::new();
        c.open(WindowId(3), "htop".into());
        let (detach, _, _) = dialog_buttons(w, h);
        assert_eq!(c.on_click(center(detach), w, h), Some(CloseAction::Detach(WindowId(3))));
        assert!(!c.is_open());
    }

    #[test]
    fn click_cancel_dismisses_without_closing() {
        let (w, h) = (120, 40);
        let mut c = ConfirmClose::new();
        c.open(WindowId(3), "htop".into());
        let (_, _, cancel) = dialog_buttons(w, h);
        assert_eq!(c.on_click(center(cancel), w, h), Some(CloseAction::Cancel));
        assert!(!c.is_open());
    }

    #[test]
    fn click_in_box_off_button_is_consumed_without_action() {
        let (w, h) = (120, 40);
        let mut c = ConfirmClose::new();
        c.open(WindowId(3), "htop".into());
        let d = dialog_rect(w, h);
        assert_eq!(c.on_click(Point::new(d.x + 1, d.y + 2), w, h), None);
        assert!(c.is_open(), "a click inside the box off any button keeps it open");
    }

    #[test]
    fn buttons_never_overlap_and_each_centre_hits_its_action() {
        for w in 10..=120 {
            for h in [8, 24, 40] {
                let (d, k, c) = dialog_buttons(w, h);
                assert!(d.x + d.w + BTN_GAP <= k.x, "detach/kill overlap at w={w}");
                assert!(k.x + k.w + BTN_GAP <= c.x, "kill/cancel overlap at w={w}");
                for (r, want) in [
                    (d, CloseAction::Detach(WindowId(5))),
                    (k, CloseAction::Kill(WindowId(5))),
                    (c, CloseAction::Cancel),
                ] {
                    // A centre clipped off a very narrow screen is outside the
                    // dialog box and is not meaningful to click.
                    if !dialog_rect(w, h).contains(center(r)) {
                        continue;
                    }
                    let mut cc = ConfirmClose::new();
                    cc.open(WindowId(5), "x".into());
                    assert_eq!(cc.on_click(center(r), w, h), Some(want), "w={w} h={h}");
                }
            }
        }
    }

    #[test]
    fn click_outside_dismisses_without_closing() {
        let (w, h) = (120, 40);
        let mut c = ConfirmClose::new();
        c.open(WindowId(3), "htop".into());
        assert_eq!(c.on_click(Point::new(0, 0), w, h), Some(CloseAction::Cancel));
        assert!(!c.is_open());
    }

    #[test]
    fn keyboard_confirm_is_detach_and_cancel_dismisses() {
        let mut c = ConfirmClose::new();
        c.open(WindowId(9), "bash".into());
        assert_eq!(c.confirm(), Some(CloseAction::Detach(WindowId(9))));
        assert!(!c.is_open());

        c.open(WindowId(9), "bash".into());
        c.cancel();
        assert!(!c.is_open());
    }

    #[test]
    fn select_next_prev_wrap_and_confirm_returns_selected() {
        let mut c = ConfirmClose::new();
        c.open(WindowId(7), "test".into());
        // Default is Detach (index 0)
        assert_eq!(c.confirm(), Some(CloseAction::Detach(WindowId(7))));

        c.open(WindowId(7), "test".into());
        c.select_next(); // -> Kill (1)
        assert_eq!(c.confirm(), Some(CloseAction::Kill(WindowId(7))));

        c.open(WindowId(7), "test".into());
        c.select_next(); // -> Kill (1)
        c.select_next(); // -> Cancel (2)
        assert_eq!(c.confirm(), Some(CloseAction::Cancel));

        c.open(WindowId(7), "test".into());
        c.select_prev(); // -> Cancel (2, wraps from 0)
        assert_eq!(c.confirm(), Some(CloseAction::Cancel));

        c.open(WindowId(7), "test".into());
        c.select_prev(); // -> Cancel (2)
        c.select_prev(); // -> Kill (1)
        assert_eq!(c.confirm(), Some(CloseAction::Kill(WindowId(7))));

        c.open(WindowId(7), "test".into());
        c.select_prev(); // -> Cancel (2)
        c.select_prev(); // -> Kill (1)
        c.select_prev(); // -> Detach (0)
        assert_eq!(c.confirm(), Some(CloseAction::Detach(WindowId(7))));
    }

    #[test]
    fn render_is_empty_when_closed_and_present_when_open() {
        let c0 = ConfirmClose::new();
        assert!(c0.render(120, 40).is_empty());
        let mut c = ConfirmClose::new();
        c.open(WindowId(1), "a-very-long-window-title-that-needs-truncating-to-fit".into());
        assert_eq!(c.render(120, 40).len(), 1);
    }
}
