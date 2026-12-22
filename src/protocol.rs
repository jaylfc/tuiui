//! Wire protocol between the tuiui daemon and a thin client over a local Unix
//! socket. Messages are newline-delimited JSON.
//!
//! - **Client → daemon:** [`crate::session::ClientMsg`] (input, resize, shutdown).
//! - **Daemon → client:** [`FrameMsg`] — a frame diff plus the UI-state flags the
//!   client needs to route keyboard input (which overlay is open, etc.).

use crate::compositor::CellChange;
use crate::geometry::{Point, Rect};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Current client<->daemon protocol version. Bump this when the meaning of the
/// `ClientMsg` / `FrameMsg` messages changes, not merely when an optional
/// `#[serde(default)]` field is added. Numbering starts at 1; 0 (the serde
/// default when the field is missing) always means an older peer that predates
/// the handshake.
pub const CLIENT_PROTO: u32 = 1;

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
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct Flags {
    /// The daemon's client protocol version ([`CLIENT_PROTO`]). 0 (the serde
    /// default when the field is missing) means a daemon older than the
    /// handshake.
    pub proto: u32,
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
    /// Why the daemon asked this client to detach: `Some("takeover")` when another
    /// client took over (`tuiui attach --takeover`), `None` for a normal user
    /// detach. Serialized only when set, so older peers never see the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detach_reason: Option<String>,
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
    /// The daemon understands navigation keys (Left/Right/Tab/BackTab) while the
    /// confirm-close dialog is open. An old daemon omits this field (defaults to
    /// false), so the client must not send navigation keys that would be typed
    /// into the app behind the dialog.
    #[serde(default)]
    pub confirm_close_nav: bool,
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

/// The instance this process was told to use (`--instance DIR`), set once at
/// startup. Unset means the default instance.
static INSTANCE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Make this process talk to the instance in `dir` and no other. Called once,
/// from argument parsing, before any socket work; later calls do nothing.
pub fn use_instance(dir: PathBuf) {
    let _ = INSTANCE.set(dir);
}

/// Whether this process uses the default instance. The per-user service only
/// ever serves that one.
pub fn is_default_instance() -> bool {
    INSTANCE.get().is_none_or(|d| *d == default_socket_dir())
}

/// Check an `--instance` value: an absolute path, short enough for the longest
/// socket name inside it to fit a Unix socket address.
pub fn parse_instance(raw: Option<&std::ffi::OsStr>) -> Result<PathBuf, String> {
    let raw = raw.filter(|r| !r.is_empty()).ok_or("--instance needs a directory")?;
    let dir = PathBuf::from(raw);
    let raw = dir.display();
    if !dir.is_absolute() {
        return Err(format!("--instance {raw}: must be an absolute path"));
    }
    // SAFETY: sockaddr_un is plain data; all-zero is a valid value.
    let max = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }.sun_path.len();
    if dir.join("daemon-ctl.sock").as_os_str().len() >= max {
        return Err(format!("--instance {raw}: path is too long for a socket"));
    }
    Ok(dir)
}

/// The directory an `--instance` argument names, ready for `use_instance`. The
/// default directory is tuiui's own, so the servers may still repair its mode
/// and it keeps whatever bytes the environment gave it; any other directory has
/// to pass `check_instance_dir`.
pub fn instance_arg(raw: Option<&std::ffi::OsStr>) -> Result<PathBuf, String> {
    let dir = parse_instance(raw)?;
    if dir != default_socket_dir() {
        check_instance_dir(&dir)?;
    }
    Ok(dir)
}

/// Refuse an existing directory that is not already private to this user. The
/// servers tighten their own socket dir to 0700, and a mistyped `--instance ~`
/// must not do that to a home directory. A missing directory is fine. The name
/// must be UTF-8, because the updater has to write it into a shell script.
pub fn check_instance_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if dir.to_str().is_none() {
        return Err(format!("--instance {}: not valid UTF-8", dir.display()));
    }
    let Ok(m) = std::fs::symlink_metadata(dir) else { return Ok(()) };
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    let t = m.file_type();
    let why = match private_dir_verdict(t.is_symlink(), t.is_dir(), m.uid(), me, m.mode()) {
        Ok(false) => return Ok(()),
        Ok(true) => "exists and is not private (mode 0700); name a new directory".to_string(),
        Err(why) => why,
    };
    Err(format!("--instance {}: {why}", dir.display()))
}

/// Directory that holds this instance's sockets: exactly the `--instance`
/// directory when one was given (no user suffix, no fallback), else the
/// per-user default.
pub fn socket_dir() -> PathBuf {
    INSTANCE.get().cloned().unwrap_or_else(default_socket_dir)
}

/// Per-user directory that holds the daemon socket. Created mode `0700` by the
/// daemon so other local users cannot reach the socket inside it.
fn default_socket_dir() -> PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    let me = unsafe { libc::getuid() };
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let base = runtime_base(xdg.as_deref(), me, &std::env::temp_dir());
    let user = std::env::var("USER").ok();
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let legacy_owned = legacy_dir_owned(&base.join("tuiui-user"), uid);
    base.join(socket_dir_name(user.as_deref(), uid, legacy_owned))
}

/// Base directory for the socket dir. `xdg` is used only when it is a real
/// directory (not a symlink) owned by `uid`; `incus exec` and similar bypass
/// PAM, so `XDG_RUNTIME_DIR` may name a path that is missing or not ours.
pub fn runtime_base(xdg: Option<&Path>, uid: u32, tmp: &Path) -> PathBuf {
    match xdg {
        Some(p) if legacy_dir_owned(p, uid) => p.to_path_buf(),
        _ => tmp.to_path_buf(),
    }
}

/// Pure decision for `ensure_private_dir`: `Ok(true)` when the directory is
/// ours but needs a chmod to 0700, `Ok(false)` when it is already fine.
pub fn private_dir_verdict(
    is_symlink: bool,
    is_dir: bool,
    owner: u32,
    me: u32,
    mode: u32,
) -> Result<bool, String> {
    if is_symlink || !is_dir {
        return Err("is a symlink or not a directory".to_string());
    }
    if owner != me {
        return Err("is owned by another user".to_string());
    }
    Ok(mode & 0o777 != 0o700)
}

/// The refusal message for a socket directory that is not readable by its owner
/// and that this platform cannot repair (tsk-w4xkem review 13464 item 2).
///
/// It names the directory and its owner, and suggests `chmod 700` ONLY when the
/// directory is ours: another user's `0700` directory also fails the open with
/// `EACCES`, and telling them to chmod a directory they do not own would be
/// wrong. `owner` is `u32::MAX` when it could not be read (the stat failed); an
/// unknown owner gets no chmod suggestion either. Pure, so Linux CI tests the
/// choice of message too.
pub fn unreadable_dir_message(dir: &Path, owner: u32, me: u32) -> String {
    let owner_part = if owner == u32::MAX {
        "whose owner could not be read".to_string()
    } else {
        format!("owned by uid {owner}")
    };
    let repair = if owner != u32::MAX && owner == me {
        format!("; run `chmod 700 {}`", dir.display())
    } else {
        String::new()
    };
    format!(
        "socket directory {} is not readable by its owner and this system cannot repair it ({owner_part}){repair}",
        dir.display()
    )
}

/// Create (if needed) and verify the private socket directory.
///
/// The directory is opened with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` and
/// verified and tightened through the open file descriptor (`fstat`/`fchmod`),
/// so there is no time-of-check-to-time-of-use window: a symlink or a regular
/// file at `dir` is refused without ever being followed or chmodded.
///
/// A directory of our own that the open refuses with `EACCES` (no read bit for
/// us) is repaired on Linux through an `O_PATH` handle (see
/// [`repair_private_dir`]) and then verified through a fresh open: the check
/// and the chmod cannot land on different objects. The socket bind that
/// follows uses the path again, though, and relies on the parent directory
/// being sticky or private.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;

    let open_dir = || {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir)
    };

    // The repair below runs at most once; the flag exists only where it is read.
    #[cfg(target_os = "linux")]
    let mut repaired = false;
    let f = loop {
        match open_dir() {
            Ok(f) => break f,
            Err(e) => match e.raw_os_error() {
                Some(libc::ENOENT) => {
                    if let Some(parent) = dir.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
                        Ok(()) => {}
                        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }
                    // Opened once after the create, as before: a failure here
                    // is the caller's problem, not a reason to loop.
                    break open_dir()?;
                }
                Some(libc::ELOOP) | Some(libc::ENOTDIR) => {
                    return Err(Error::new(
                        ErrorKind::PermissionDenied,
                        format!("socket directory {} is a symlink or not a directory", dir.display()),
                    ));
                }
                // Our own directory without a read bit: repair it once through
                // a handle, then the open above is tried again.
                #[cfg(target_os = "linux")]
                Some(libc::EACCES) if !repaired => {
                    repair_private_dir(dir)?;
                    repaired = true;
                    continue;
                }
                // No handle-based repair here: name the directory and its owner,
                // and suggest `chmod 700` only when the directory is ours (tsk-
                // w4xkem review 13464 item 2; another user's 0700 directory also
                // gives EACCES, and telling them to chmod it would be wrong).
                #[cfg(not(target_os = "linux"))]
                Some(libc::EACCES) => {
                    // SAFETY: geteuid has no preconditions and cannot fail.
                    let me = unsafe { libc::geteuid() };
                    // Owner from `symlink_metadata` (no read bit needed) for the
                    // message only; unknown owner gets no chmod suggestion.
                    use std::os::unix::fs::MetadataExt;
                    let owner = std::fs::symlink_metadata(dir)
                        .map(|m| m.uid())
                        .unwrap_or(u32::MAX);
                    return Err(Error::new(
                        ErrorKind::PermissionDenied,
                        unreadable_dir_message(dir, owner, me),
                    ));
                }
                _ => return Err(e),
            },
        }
    };

    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    let meta = f.metadata()?;
    let needs_chmod = private_dir_verdict(
        meta.file_type().is_symlink(),
        meta.file_type().is_dir(),
        meta.uid(),
        me,
        meta.mode(),
    )
    .map_err(|why| {
        Error::new(
            ErrorKind::PermissionDenied,
            format!("socket directory {} {why}", dir.display()),
        )
    })?;
    if needs_chmod {
        // SAFETY: `f` is an open directory descriptor; fchmod on it cannot
        // follow a symlink and there is no path-based time-of-check window.
        let rc = unsafe { libc::fchmod(f.as_raw_fd(), 0o700 as libc::mode_t) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Repair a directory of our own that the normal open refused with `EACCES`:
/// it carries no read bit for us, so the owner cannot even open it to tighten
/// it. We reach it through an `O_PATH` handle, which needs no read permission
/// and follows no symlink, and change the mode with `chmod(2)` on the handle's
/// magic link `/proc/self/fd/<n>` WITHOUT opening that link: the magic link
/// leads to the very object the handle holds, and `chmod(2)` checks only
/// ownership, so the missing read bit does not block it. glibc emulates
/// `AT_SYMLINK_NOFOLLOW` the same way, and this works on every kernel (the
/// `fchmodat(AT_EMPTY_PATH)` alternative needs Linux 6.6+ and returns `EINVAL`
/// below that, e.g. Ubuntu 22.04 / Debian 12), so the tested path is the shipped
/// path. `fchmod` straight on an `O_PATH` handle returns `EBADF`, and re-OPENING
/// `/proc/self/fd/<n>` re-checks the very permission bits that made the normal
/// open fail, so neither is used. If `/proc` is missing the directory is refused,
/// naming it and `chmod 700 DIR`. A directory owned by anyone else is refused
/// without a chmod, with a message that names it and its owner.
#[cfg(target_os = "linux")]
fn repair_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;

    // Rust's `OpenOptions` demands an access flag, so `.read(true)` rides
    // along; the kernel ignores it when `O_PATH` is set.
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dir)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    // Owner and mode from the open handle (`fstat` on the `O_PATH` descriptor,
    // which needs no read bit): the verdict decides whether a chmod is needed
    // and whether the directory is ours to fix. This is the very object the
    // magic link below leads to, so the check and the mode change cannot land
    // on two different directories.
    let meta = f.metadata()?;
    let needs = private_dir_verdict(
        meta.file_type().is_symlink(),
        meta.file_type().is_dir(),
        meta.uid(),
        me,
        meta.mode(),
    )
    .map_err(|why| {
        Error::new(
            ErrorKind::PermissionDenied,
            format!("socket directory {} {why} (uid {})", dir.display(), meta.uid()),
        )
    })?;
    if needs {
        // chmod(2) on the handle's magic link, WITHOUT opening it. The link
        // resolves to the object the descriptor holds; chmod checks only
        // ownership, so the missing read bit does not block it.
        //
        // No `/proc` means no magic link and no repair (tsk-w4xkem review
        // 13464 item 1): refuse and name the directory and the manual command.
        if !std::path::Path::new("/proc/self/fd").exists() {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                unreadable_dir_message(dir, meta.uid(), me),
            ));
        }
        let magic = std::ffi::OsString::from(format!("/proc/self/fd/{}", f.as_raw_fd()));
        std::fs::set_permissions(&magic, std::fs::Permissions::from_mode(0o700))?;
    }
    // Verify through a fresh open: same device and inode, owner us, mode 0700.
    let g = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    let after = g.metadata()?;
    if (meta.dev(), meta.ino()) != (after.dev(), after.ino()) || after.uid() != me || after.mode() & 0o777 != 0o700 {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("socket directory {} changed while it was repaired", dir.display()),
        ));
    }
    Ok(())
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

/// Build the spawn arguments for a `tuiui --daemon` / `tuiui --apphost`
/// server, tagged with `instance` (this instance's socket dir) as
/// `--instance <dir>` so the spawned process is distinguishable in `ps` from
/// every other tuiui instance, and so the server uses the same directory as
/// the process that spawned it. The caller prepends the
/// executable path with `Command::new(exe).args(server_argv(...))`.
pub fn server_argv(subcommand: &str, instance: &Path) -> Vec<std::ffi::OsString> {
    vec![
        subcommand.into(),
        "--instance".into(),
        instance.into(),
    ]
}

/// Longest `ClientMsg` line the daemon accepts from a client: 1 MiB. Client
/// messages are keystrokes, mouse events, resizes and short commands; the
/// largest realistic one is a bracketed paste, far below this. Remote clients
/// reach the daemon through a stdio bridge, so a hostile peer must not be able
/// to grow the reader's buffer without bound.
pub const MAX_CLIENT_LINE: usize = 1 << 20;

/// Longest request line the apphost server accepts from a frontend: 16 MiB.
/// Requests carry `Input` and paste payloads. The apphost socket is reachable
/// by other local processes, so this direction stays tight.
pub const MAX_HOST_LINE: usize = 16 << 20;

/// Longest line a frontend or client reads from our OWN daemon or apphost
/// (`HostEvt` from the apphost, `FrameMsg` from the daemon): 256 MiB. These
/// lines are written by our own processes, so this only bounds memory against
/// a corrupt peer; legitimate frames with images (kitty transmissions allow up
/// to 64 MiB raw, larger as base64 JSON) stay far below it.
pub const MAX_EVENT_LINE: usize = 256 << 20;

/// Append one line (including its `\n`) from `r` to `buf`, reading at most
/// `max` bytes of line content. Returns the number of bytes appended, or 0 at
/// EOF with nothing read. A line of exactly `max` bytes plus its newline is
/// accepted. If more than `max` bytes arrive without a newline it returns
/// `ErrorKind::InvalidData` and stops reading at once, so memory stays bounded
/// by `max` plus one reader buffer. On error `buf` holds the partial line and
/// the stream should be closed, since the rest of the line is still unread.
pub fn read_line_capped<R: std::io::BufRead>(r: &mut R, buf: &mut Vec<u8>, max: usize) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let chunk = match r.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if chunk.is_empty() {
            return Ok(total); // EOF (a final line without a newline is returned as is)
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => {
                // Content is `total + i` bytes; the newline is not counted.
                if total + i > max {
                    return Err(too_long(max));
                }
                buf.extend_from_slice(&chunk[..=i]);
                r.consume(i + 1);
                return Ok(total + i + 1);
            }
            None => {
                let n = chunk.len();
                if total + n > max {
                    return Err(too_long(max));
                }
                buf.extend_from_slice(chunk);
                r.consume(n);
                total += n;
            }
        }
    }
}

fn too_long(max: usize) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, format!("line exceeds {max} bytes"))
}

#[cfg(test)]
mod line_cap_tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    fn rd(data: Vec<u8>) -> BufReader<Cursor<Vec<u8>>> {
        BufReader::with_capacity(8, Cursor::new(data))
    }

    #[test]
    fn normal_line() {
        let mut r = rd(b"hello world\n".to_vec());
        let mut b = Vec::new();
        assert_eq!(read_line_capped(&mut r, &mut b, 100).unwrap(), 12);
        assert_eq!(b, b"hello world\n");
    }

    #[test]
    fn two_lines_in_a_row() {
        let mut r = rd(b"one\ntwo three four\n".to_vec());
        let mut b = Vec::new();
        assert_eq!(read_line_capped(&mut r, &mut b, 100).unwrap(), 4);
        assert_eq!(b, b"one\n");
        b.clear();
        assert_eq!(read_line_capped(&mut r, &mut b, 100).unwrap(), 15);
        assert_eq!(b, b"two three four\n");
    }

    #[test]
    fn eof_returns_zero() {
        let mut r = rd(Vec::new());
        let mut b = Vec::new();
        assert_eq!(read_line_capped(&mut r, &mut b, 100).unwrap(), 0);
        assert!(b.is_empty());
    }

    #[test]
    fn exactly_max_plus_newline_is_accepted() {
        let mut data = vec![b'x'; 50];
        data.push(b'\n');
        let mut r = rd(data);
        let mut b = Vec::new();
        assert_eq!(read_line_capped(&mut r, &mut b, 50).unwrap(), 51);
        assert_eq!(b.len(), 51);
    }

    #[test]
    fn one_over_max_without_newline_is_rejected_and_stops_reading() {
        let data = vec![b'x'; 10_000];
        let mut r = rd(data);
        let mut b = Vec::new();
        let err = read_line_capped(&mut r, &mut b, 50).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        let pos = r.get_ref().position() as usize;
        assert!(pos <= 50 + 8, "stopped reading near the cap, position {pos}");
        assert!(b.len() <= 50);
    }

    #[test]
    fn over_max_with_newline_is_rejected() {
        let mut data = vec![b'x'; 51];
        data.push(b'\n');
        let mut r = rd(data);
        let mut b = Vec::new();
        let err = read_line_capped(&mut r, &mut b, 50).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
