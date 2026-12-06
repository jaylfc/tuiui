//! Wire protocol between the tuiui daemon and a thin client over a local Unix
//! socket. Messages are newline-delimited JSON.
//!
//! - **Client → daemon:** [`crate::session::ClientMsg`] (input, resize, shutdown).
//! - **Daemon → client:** [`FrameMsg`] — a frame diff plus the UI-state flags the
//!   client needs to route keyboard input (which overlay is open, etc.).
//! - **Applhost ↔ frontend:** Newline-delimited JSON, mirroring the same format.

/// Maximum line length for readers of newline-JSON over tuiui sockets.
/// Readers will return `InvalidData` if a line exceeds this many bytes
/// without a newline, preventing memory exhaustion from buggy clients.
pub mod line_cap {
    use std::io::ErrorKind;

    /// Read one line from `r` into `buf`, capped at `max` bytes.
    /// Returns `Ok(n)` where `n` is the number of bytes read (including the newline),
    /// or `Err` with `InvalidData` kind if the line exceeds `max` bytes without a newline.
    /// On EOF, returns `Ok(0)`.
    ///
    /// This function reads up to and including the newline but returns an error of kind
    /// `InvalidData` once more than `max` bytes arrive without a newline (it stops reading
    /// at that point, not buffering the rest).
    pub fn read_line_capped<R: std::io::BufRead>(r: &mut R, buf: &mut Vec<u8>, max: usize) -> std::io::Result<usize> {
        let mut line = String::new();
        let bytes_read = r.read_line(&mut line)?;

        if bytes_read == 0 {
            return Ok(0);
        }

        buf.clear();
        buf.extend_from_slice(line.as_bytes());

        if buf.len() > max {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                format!("line exceeds max of {max} bytes"),
            ));
        }

        Ok(bytes_read)
    }
}

pub const MAX_CLIENT_LINE: usize = 1 * 1024 * 1024; // 1 MiB
pub const MAX_HOST_LINE: usize = 16 * 1024 * 1024;  // 16 MiB
pub const MAX_FRAME_LINE: usize = 64 * 1024 * 1024; // 64 MiB

use crate::compositor::CellChange;
use crate::geometry::{Point, Rect};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Daemon → client frame: changed cells, cursor position, routing flags, and the
/// image layer (placements + any first-time image data).
#[derive(Serialize, Deserialize)]
pub struct FrameMsg {
    pub changes: Vec<CellChange>,
    pub cursor: Option<Point>,
    pub flags: Flags,
    /// Image placements for this frame (where each visible image goes).
    #[serde(default)]
    pub images: Vec<ImagePlacement>,
    /// PNG bytes for images not yet sent to this client (base64), sent once.
    #[serde(default)]
    pub image_data: Vec<ImageBlob>,
    /// The screen was re-baselined (attach or resize): before applying this
    /// frame the client must erase all cells, delete every image placement
    /// (and its transmitted data), and forget its cached image state. A resize
    /// invalidates everything incremental — the emulator may have reflowed
    /// cells and kept placements the diff/delete stream no longer knows about.
    #[serde(default)]
    pub clear: bool,
    /// Set when the user picked a system in the power menu: the client should
    /// exit and hand this to `main`, which runs `ssh -t` in the real terminal
    /// (and the optional first-time setup). `None` on every normal frame.
    #[serde(default)]
    pub switch_to: Option<crate::systems::SwitchSpec>,
    /// Text the client should place on the HOST terminal's clipboard via
    /// OSC 52 (Logs-viewer copy; apps' own OSC 52 stores). One frame only.
    #[serde(default)]
    pub clipboard: Option<String>,
}

/// A request to place image `id` at `rect` (screen cells). `visible=false` tells
/// the client to remove the placement (occluded or window closed).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ImagePlacement {
    pub id: u64,
    pub rect: Rect,
    pub cols: u16,
    pub rows: u16,
    pub visible: bool,
}

/// PNG bytes for image `id`, base64-encoded, sent once per attach.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ImageBlob {
    pub id: u64,
    pub png_base64: String,
}

/// UI-state flags the client uses to decide where keyboard input goes. They lag
/// the daemon by one frame, which is imperceptible for typing.
///
/// `#[serde(default)]` makes the struct tolerant of version skew: a client built
/// against a newer `Flags` can still parse frames from an older daemon (missing
/// fields default to `false`) instead of dropping every frame and rendering a
/// blank desktop.
#[derive(Serialize, Deserialize, Clone, Copy, Default)]
#[serde(default)]
pub struct Flags {
    pub launcher_open: bool,
    pub spotlight_open: bool,
    pub store_focused: bool,
    pub settings_focused: bool,
    /// The settings panel is in a text-entry field (Apps section add/edit form),
    /// so the client forwards typed characters instead of treating them as
    /// navigation commands.
    pub settings_editing: bool,
    /// The working-directory picker overlay is open (the client routes navigation
    /// keys to it).
    pub dirpicker_open: bool,
    /// The picker's new-folder name input is active (client forwards typed chars).
    pub dirpicker_creating: bool,
    /// The keyboard-shortcut help overlay is showing (any key dismisses it).
    pub help_open: bool,
    /// The file-manager window is focused; the client routes navigation keys to it.
    pub filemanager_focused: bool,
    /// The file manager has a text overlay open (new-folder / rename); forward chars.
    pub filemanager_editing: bool,
    /// The file manager's context (right-click) menu is open; the client
    /// routes Up/Down/Enter/Esc to the menu instead of file navigation.
    pub filemanager_context: bool,
    /// The desktop has a rename/new-folder overlay open; forward typed chars.
    pub desktop_editing: bool,
    /// The daemon asked the client to detach (e.g. the Quit button was clicked).
    pub detach: bool,
    /// The daemon is reloading the frontend; the client should reconnect (not
    /// fully detach). Apps stay alive in the apphost.
    pub reload: bool,
    /// The focused app's content rect, set only when that app wants mouse. The
    /// client routes events inside it as `ClientMsg::MouseInput` (passthrough);
    /// `None` keeps all mouse on the normal chrome/WM path.
    pub app_area: Option<Rect>,
    /// A window rename is in progress; the client should forward typed
    /// characters to the rename buffer rather than the focused app.
    pub renaming: bool,
    /// The confirm-close dialog is open; the client routes Enter/Esc and y/n to
    /// it (confirm / cancel) instead of the focused app.
    pub confirm_close: bool,
    /// The launch-warning dialog is open (launching an app entry flagged
    /// `warn`); the client routes Enter/Esc and y/n to it (launch / cancel).
    pub launch_warn: bool,
    /// The power menu's "Add Remote" form is open; the client forwards typed
    /// characters and field navigation to it.
    pub power_editing: bool,
    /// The logs-viewer window is focused; the client routes scroll/copy keys to it.
    pub logs_focused: bool,
    /// The activity monitor is the focused window; the client routes
    /// navigation / kill keys to it.
    pub activity_focused: bool,
    /// The activity monitor is showing a kill-confirm overlay; the client
    /// forwards Enter / y to confirm and Esc / n to cancel.
    pub activity_confirming: bool,
}

/// Per-user directory that holds the daemon socket. Created mode `0700` by the
/// daemon so other local users cannot reach the socket inside it.
pub fn socket_dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let user = std::env::var("USER").ok();
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let legacy_owned = legacy_dir_owned(&base.join("tuiui-user"), uid);
    base.join(socket_dir_name(user.as_deref(), uid, legacy_owned))
}

/// Whether `path` is a real directory (not a symlink) owned by `uid`. Uses
/// `symlink_metadata`: under a shared `/tmp`, another user could plant
/// `tuiui-user` as a symlink to a directory the victim owns.
pub fn legacy_dir_owned(path: &std::path::Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_dir() && m.uid() == uid)
        .unwrap_or(false)
}

/// Name of the socket directory: `tuiui-$USER`, or `tuiui-<uid>` when `$USER`
/// is unset or empty (shells from `incus exec`, services). Older builds used
/// `tuiui-user` in that case; when that directory exists and belongs to this
/// uid it is kept, so an upgrade still finds the running daemon and apphost.
pub fn socket_dir_name(user: Option<&str>, uid: u32, legacy_owned: bool) -> String {
    match user {
        Some(u) if !u.is_empty() => format!("tuiui-{u}"),
        _ if legacy_owned => "tuiui-user".to_string(),
        _ => format!("tuiui-{uid}"),
    }
}

/// Path of the per-user daemon socket.
pub fn socket_path() -> PathBuf {
    socket_dir().join("daemon.sock")
}

/// Path of the daemon's out-of-band control socket. `tuiui kill` / `tuiui reload`
/// send here so they work even while a client is attached — the daemon serves a
/// single client on `socket_path()` serially, so a control message on the main
/// socket would queue behind the attached client and never be read.
pub fn daemon_ctl_path() -> PathBuf {
    socket_dir().join("daemon-ctl.sock")
}

/// Path to the apphost socket (apps live behind this; survives frontend restarts).
pub fn apphost_socket_path() -> PathBuf {
    socket_dir().join("apphost.sock")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use std::io::Cursor;

    #[test]
    fn read_line_capped_normal_line_returns_it() {
        let line = b"{\"key\":\"value\"}\n";
        let mut buf: Vec<u8> = Vec::new();
        let mut r = Cursor::new(line.to_vec());
        let result = line_cap::read_line_capped(&mut r, &mut buf, MAX_FRAME_LINE);
        assert!(result.is_ok(), "normal line should be accepted");
        assert_eq!(buf.len(), line.len(), "buffer should contain the full line");
    }

    #[test]
    fn read_line_capped_line_longer_than_max_returns_invalid_data() {
        let too_long = "x".repeat(MAX_CLIENT_LINE + 1);
        let line = too_long.as_bytes();
        let mut buf: Vec<u8> = Vec::new();
        let mut r = Cursor::new(line.to_vec());
        let result = line_cap::read_line_capped(&mut r, &mut buf, MAX_CLIENT_LINE);
        assert!(
            result.is_err(),
            "line longer than max should return InvalidData"
        );
        assert_eq!(
            result.unwrap_err().kind(),
            ErrorKind::InvalidData,
            "error kind should be InvalidData"
        );
    }

    #[test]
    fn read_line_capped_exact_max_plus_newline_accepted() {
        let exactly_max = "x".repeat(MAX_HOST_LINE);
        let line = format!("{}\n", exactly_max);
        let buf: Vec<u8> = Vec::new();
        let mut r = Cursor::new(line.as_bytes().to_vec());
        let result = line_cap::read_line_capped(&mut r, &mut buf, MAX_HOST_LINE);
        assert!(
            result.is_ok(),
            "exactly max bytes plus newline should be accepted"
        );
        assert_eq!(buf.len(), line.len(), "buffer should contain the full line");
    }

    #[test]
    fn read_line_capped_eof_returns_ok() {
        let line = b"{\"key\":\"value\"}\n";
        let mut buf: Vec<u8> = Vec::new();
        let mut r = Cursor::new(line.to_vec());
        // Read the line, then try to read past EOF
        let result1 = line_cap::read_line_capped(&mut r, &mut buf, MAX_FRAME_LINE);
        assert!(result1.is_ok(), "first read should succeed");
        let result2 = line_cap::read_line_capped(&mut r, &mut buf, MAX_FRAME_LINE);
        assert_matches!(result2, Ok(0) => "second read at EOF should return Ok(0)");
    }
}
