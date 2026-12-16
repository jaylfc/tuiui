use tuiui::terminal::{Caps, frame_to_ansi};
use tuiui::compositor::CellChange;
use tuiui::cell::{Cell, Rgba};

#[test]
fn detect_uses_orig_term_for_kitty_graphics_after_fallback() {
    // With the missing-terminfo fallback, TERM is rewritten to xterm-256color
    // while the original (xterm-kitty) is preserved in TUIUI_ORIG_TERM.
    // Graphics detection must still see the original terminal.
    // Hermetic: pin every variable Caps::detect reads, and restore them after
    // (this is the only test in this binary that touches the environment).
    let keys = ["TUIUI_ORIG_TERM", "TERM", "COLORTERM", "TERM_PROGRAM", "TUIUI_GRAPHICS"];
    let saved: Vec<_> = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
    std::env::set_var("TUIUI_ORIG_TERM", "xterm-kitty");
    std::env::set_var("TERM", "xterm-256color");
    for k in ["COLORTERM", "TERM_PROGRAM", "TUIUI_GRAPHICS"] {
        std::env::remove_var(k);
    }
    let caps = Caps::detect();
    // An empty marker falls back to TERM.
    std::env::set_var("TUIUI_ORIG_TERM", "");
    let plain = Caps::detect();
    for (k, v) in saved {
        match v {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
    assert!(caps.kitty_graphics, "kitty graphics must survive the xterm-256color fallback, got {caps:?}");
    assert!(!plain.kitty_graphics, "an empty TUIUI_ORIG_TERM must fall back to TERM, got {plain:?}");
}

#[test]
fn truecolor_change_emits_sgr_and_glyph() {
    let caps = Caps { truecolor: true, pixel_mouse: false, kitty_graphics: false };
    let changes = vec![CellChange { x: 2, y: 1, cell: Cell { ch: 'A', fg: Rgba::rgb(255,0,0), bg: Rgba::rgb(0,0,0), attrs: Default::default() } }];
    let out = frame_to_ansi(&changes, &caps);
    // cursor move to row 2 col 3 (1-based), set truecolor fg 255;0;0, print A
    assert!(out.contains("\x1b[2;3H"));
    assert!(out.contains("38;2;255;0;0"));
    assert!(out.contains('A'));
}

#[test]
fn no_changes_emits_nothing() {
    let caps = Caps { truecolor: true, pixel_mouse: false, kitty_graphics: false };
    assert_eq!(frame_to_ansi(&[], &caps), "");
}

#[test]
fn dark_grey_uses_grayscale_ramp_not_black_in_256() {
    let caps = Caps { truecolor: false, pixel_mouse: false, kitty_graphics: false };
    let changes = vec![CellChange { x: 0, y: 0, cell: Cell { ch: ' ', fg: Rgba::rgb(200,200,200), bg: Rgba::rgb(44,46,50), attrs: Default::default() } }];
    let out = frame_to_ansi(&changes, &caps);
    assert!(out.contains("48;5;235"), "dark grey should map to grayscale ramp 235, got: {out}");
    assert!(!out.contains("48;5;16"), "dark grey must not collapse to black (16)");
}
