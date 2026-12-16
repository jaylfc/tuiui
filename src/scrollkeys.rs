//! Keyboard scrollback: PageUp/PageDown (and Home/End while scrolled back)
//! page through an inline app's history, like kitty's Shift+PageUp. Pure:
//! classifies the raw key bytes the client sends and decides what to do.
//!
//! Rule: an app on the alternate screen (vim, less, htop) has no history and
//! owns its page keys, so they pass through. An inline app (a shell, agy after
//! its trust prompt) has history: plain PageUp/PageDown scroll it when the
//! `page_keys_scroll` setting is on (default), Shift+PageUp/PageDown always do,
//! and Home/End jump to the top/bottom only while already scrolled back.

/// A page/navigation key tuiui may claim for scrollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollKey {
    PageUp,
    PageDown,
    ShiftPageUp,
    ShiftPageDown,
    Home,
    End,
}

/// What to do with the app's scrollback instead of typing the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollAction {
    /// Scroll by this many lines (positive = back into history).
    Lines(i32),
    /// Jump to the oldest line.
    Top,
    /// Return to the live screen.
    Bottom,
}

/// Recognise the xterm encodings of the page/navigation keys.
pub fn classify(bytes: &[u8]) -> Option<ScrollKey> {
    Some(match bytes {
        b"\x1b[5~" => ScrollKey::PageUp,
        b"\x1b[6~" => ScrollKey::PageDown,
        b"\x1b[5;2~" => ScrollKey::ShiftPageUp,
        b"\x1b[6;2~" => ScrollKey::ShiftPageDown,
        b"\x1b[H" | b"\x1bOH" | b"\x1b[1~" | b"\x1b[7~" => ScrollKey::Home,
        b"\x1b[F" | b"\x1bOF" | b"\x1b[4~" | b"\x1b[8~" => ScrollKey::End,
        _ => return None,
    })
}

/// Decide whether `key` scrolls the app's history (`Some`) or goes to the app
/// (`None`). `page` is the app's height in rows.
pub fn decide(
    key: ScrollKey,
    alt_screen: bool,
    scrolled_back: bool,
    enabled: bool,
    page: i32,
) -> Option<ScrollAction> {
    if alt_screen {
        return None;
    }
    let step = (page - 1).max(1);
    match key {
        ScrollKey::ShiftPageUp => Some(ScrollAction::Lines(step)),
        ScrollKey::ShiftPageDown => Some(ScrollAction::Lines(-step)),
        ScrollKey::PageUp if enabled => Some(ScrollAction::Lines(step)),
        ScrollKey::PageDown if enabled => Some(ScrollAction::Lines(-step)),
        ScrollKey::Home if enabled && scrolled_back => Some(ScrollAction::Top),
        ScrollKey::End if enabled && scrolled_back => Some(ScrollAction::Bottom),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_xterm_encodings() {
        assert_eq!(classify(b"\x1b[5~"), Some(ScrollKey::PageUp));
        assert_eq!(classify(b"\x1b[6;2~"), Some(ScrollKey::ShiftPageDown));
        assert_eq!(classify(b"\x1bOH"), Some(ScrollKey::Home));
        assert_eq!(classify(b"\x1b[4~"), Some(ScrollKey::End));
        assert_eq!(classify(b"\x1b[A"), None);
        assert_eq!(classify(b"x"), None);
    }

    #[test]
    fn alt_screen_apps_keep_their_keys() {
        for k in [ScrollKey::PageUp, ScrollKey::ShiftPageUp, ScrollKey::Home] {
            assert_eq!(decide(k, true, true, true, 40), None);
        }
    }

    #[test]
    fn inline_apps_page_and_jump() {
        assert_eq!(decide(ScrollKey::PageUp, false, false, true, 40), Some(ScrollAction::Lines(39)));
        assert_eq!(decide(ScrollKey::PageDown, false, true, true, 40), Some(ScrollAction::Lines(-39)));
        // Home/End belong to the app (line editing) until you have scrolled back.
        assert_eq!(decide(ScrollKey::Home, false, false, true, 40), None);
        assert_eq!(decide(ScrollKey::Home, false, true, true, 40), Some(ScrollAction::Top));
        assert_eq!(decide(ScrollKey::End, false, true, true, 40), Some(ScrollAction::Bottom));
    }

    #[test]
    fn setting_off_leaves_plain_keys_but_shift_still_scrolls() {
        assert_eq!(decide(ScrollKey::PageUp, false, false, false, 40), None);
        assert_eq!(decide(ScrollKey::End, false, true, false, 40), None);
        assert_eq!(decide(ScrollKey::ShiftPageUp, false, false, false, 40), Some(ScrollAction::Lines(39)));
    }
}
