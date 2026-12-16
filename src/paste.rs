//! Bracketed paste helpers shared by the client and the daemon.
//!
//! The client frames pasted text as one `ClientMsg::Key` write
//! (`ESC[200~ text ESC[201~`); the daemon strips the markers for apps that
//! never enabled DECSET 2004, so they see plain text as before.

use crate::protocol::Flags;

const START: &[u8] = b"\x1b[200~";
const END: &[u8] = b"\x1b[201~";

/// Frame pasted text as a single bracketed-paste write.
pub fn paste_bytes(text: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(text.len() + START.len() + END.len());
    v.extend_from_slice(START);
    v.extend_from_slice(text.as_bytes());
    v.extend_from_slice(END);
    v
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Decide what to write to an app. Exactly one paste frame passes through
/// unchanged when the app enabled bracketed paste, else its markers are
/// stripped. Anything else (not a frame, two frames, a stray end marker) is
/// returned unchanged.
pub fn prepare_paste(bytes: &[u8], app_wants_bracketed: bool) -> Vec<u8> {
    if app_wants_bracketed
        || bytes.len() < START.len() + END.len()
        || !bytes.starts_with(START)
        || !bytes.ends_with(END)
    {
        return bytes.to_vec();
    }
    let inner = &bytes[START.len()..bytes.len() - END.len()];
    if find(inner, END).is_some() || find(inner, START).is_some() {
        return bytes.to_vec();
    }
    inner.to_vec()
}

/// True when a paste should go to the focused app: no tuiui widget, overlay or
/// text field owns the keyboard. Widgets ignore pastes (the client drops them).
pub fn paste_reaches_app(f: &Flags) -> bool {
    !(f.launcher_open
        || f.spotlight_open
        || f.store_focused
        || f.settings_focused
        || f.settings_editing
        || f.dirpicker_open
        || f.dirpicker_creating
        || f.help_open
        || f.filemanager_focused
        || f.filemanager_editing
        || f.filemanager_context
        || f.desktop_editing
        || f.renaming
        || f.confirm_close
        || f.launch_warn
        || f.power_editing
        || f.logs_focused
        || f.activity_focused
        || f.activity_confirming)
}
