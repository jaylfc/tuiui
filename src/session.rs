//! Session core — the `ClientMsg`-in / `Frame`-out boundary.
//!
//! [`SessionCore`] is the integration layer that owns:
//! - the [`WindowManager`] (window geometry, z-order, focus), and
//! - the [`LocalAppHost`] (PTY-backed child processes).
//!
//! All external control flows through [`ClientMsg`] variants; the core
//! produces a [`Frame`] (ordered compositor layers + cursor position) via
//! [`SessionCore::build_frame`].  No I/O, no terminal types, no renderer
//! details cross this boundary — it is the seam that a future daemon will
//! expose on a socket.

use crate::chrome::{
    render_menubar, render_dock, dock_hit_regions, menubar_assistant_region, menubar_brand_region, menubar_mode_region, menubar_power_region, DockItem, DockKind,
};
use crate::powermenu::{PowerClick, PowerMenu, PowerOutcome};
use crate::confirmclose::{CloseAction, ConfirmClose};
use crate::launchqueue::{Launch, LaunchQueue, Waiting, ASSISTANT};
use crate::launchwarn::LaunchWarn;
use crate::compositor::Layer;
use crate::config::{AppEntry, Config};
use crate::geometry::{Point, Rect, SnapZone};
use crate::input::{route_mouse, MouseKind, Hit, Action};
use crate::apphost::{AppHost, AppId, LocalAppHost};
use crate::launcher::Launcher;
use crate::settings::Settings;
use crate::activity::Activity;
use crate::store::{self, Store};
use crate::window::{WindowId, WindowState};
use crate::wm::{WindowManager, render_window};
use crate::seatwatch::{self, SeatWatchState};
use std::collections::HashMap;

/// tsk-b7wpsh review item 7: how long the deferred apphost-replace pump waits
/// after an unanswered (or failed) `ReplaceIfIdle` request before asking again.
/// 5 s spaces the attempts out while still replacing an idle old-build server
/// promptly.
const REPLACE_BACKOFF: std::time::Duration = std::time::Duration::from_secs(5);

/// What to do about an app server that is gone.
#[derive(Debug, PartialEq)]
pub enum NextServer {
    /// Nothing yet.
    Wait,
    /// Use the one that is listening. Do not start one.
    Connect,
    /// Start one if none is listening.
    Start,
    /// Start one if the last one, this process of the service, was ended by a
    /// stop that nobody confirmed. Else answer [`Replaced::Off`].
    StartIfStopped(u32),
}

/// How a replacement of the app server ended.
pub enum Replaced {
    /// The old server is busy or alive: keep it.
    Kept,
    /// The replacement is up.
    Up(Box<dyn AppHost>),
    /// The old server is gone and nothing replaced it yet.
    Failed(std::io::Error),
    /// The old server is gone and stays off until somebody opens an app. With
    /// what to tell the person.
    Off(Option<&'static str>),
}

/// An app server that ended without being asked to.
struct LostServer {
    /// Who brings the next one.
    next: NextFrom,
    /// Launch names of the apps that ran in it, one per window.
    apps: Vec<String>,
    /// Another one was already tried.
    tried: bool,
    /// When the socket was last looked at.
    looked: Option<std::time::Instant>,
}

enum NextFrom {
    Us,
    /// The service that ran it, or somebody who opens an app.
    Others,
    /// The service ran it, as this process. How it ended decides.
    Ending(u32),
}

/// Shortest time between two looks for the next app server.
const LOOK_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

/// The current epoch second, for the seat restart watch (tsk-cednkh). The pure
/// rules take time as an argument; this is the daemon's clock.
fn epoch_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The seats file's stat used as the freshness cache key: `(mtime, length,
/// inode)` (tsk-cednkh round-2 item 6). Aliased so the cache field stays
/// readable (clippy `type_complexity`).
type SeatsFileStat = (std::time::SystemTime, u64, u64);

/// Opaque per-app window state the frontend stashes in the apphost so a fresh
/// frontend (after `reload` or a crash) can rebuild the window in place.
#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, Debug)]
struct WinMeta {
    rect: crate::geometry::Rect,
    title: String,
    z: i32,
    minimized: bool,
    /// Immutable grouping key (the launch name, set at spawn time). If absent in
    /// older stored meta, the title is used as a fallback.
    #[serde(default)]
    app_key: String,
    /// The user explicitly renamed the window (titlebar double-click /
    /// `Ctrl+Space r`), so its label no longer follows the app's own title.
    #[serde(default)]
    user_renamed: bool,
    /// The launch token `tuiui launch` sent with this window (see
    /// [`LaunchResult`](crate::session::ClientMsg::LaunchResult)); `None` for
    /// launches that did not ask for one. Stored so `ps`/restores keep it.
    #[serde(default)]
    token: Option<String>,
    /// The window was maximized (e.g. `tuiui launch --max`), so a restored
    /// window is maximized again and keeps following the work area.
    #[serde(default)]
    maximized: bool,
    /// `--answer` rules that ended without matching (timed out or cancelled by
    /// the person), shown by `tuiui ps --json` as `answers_unmatched`.
    #[serde(default)]
    answers_unmatched: Vec<String>,
}

/// What `tuiui ps --json` (and other out-of-process readers of the apphost)
/// can learn from a window's opaque apphost metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowMetaInfo {
    /// The dock group (immutable launch name).
    pub group: String,
    /// The current window label (titlebar + dock pill).
    pub label: String,
    pub minimized: bool,
    pub user_renamed: bool,
    /// `--answer` rules that ended without matching (timed out or cancelled).
    pub answers_unmatched: Vec<String>,
}

/// Per-client terminal capabilities, stored by `SessionCore` after a
/// `ClientMsg::ClientCaps` arrives from an attaching client.
#[derive(serde::Serialize, serde::Deserialize, Clone, PartialEq, Debug, Default)]
pub struct ClientCapsInfo {
    /// The client's protocol version; 0 when the field is absent / older peer.
    pub proto: u32,
    /// A name for the client, e.g. "pocketcommander"; empty when absent / terminal.
    pub client: String,
    /// Whether the client has a touch screen; false when absent.
    pub touch: bool,
    /// Whether the client supports Kitty graphics placements.
    pub kitty_graphics: bool,
}

/// Decode the metadata blob a desktop frontend stored for an app window
/// (`None` for an empty / foreign blob).
pub fn decode_window_meta(bytes: &[u8]) -> Option<WindowMetaInfo> {
    let m: WinMeta = serde_json::from_slice(bytes).ok()?;
    let group = if m.app_key.is_empty() { m.title.clone() } else { m.app_key };
    Some(WindowMetaInfo { group, label: m.title, minimized: m.minimized, user_renamed: m.user_renamed, answers_unmatched: m.answers_unmatched })
}

/// A file-manager window's backend identity: `None` browses the local disk,
/// `Some((ssh_target, port))` a saved remote system.
type FmBackend = Option<(String, Option<u16>)>;

/// The content hosted by a window: a PTY-backed app or a native Tuiui widget.
///
/// This is the [`WindowContent`](../../docs) seam — the window manager, chrome,
/// and input routing operate on windows uniformly, while the content type varies.
enum WinContent {
    /// A PTY-backed child process, identified by its `AppId` in the session's `LocalAppHost`.
    App(AppId),
    /// The native app store browser.
    Store(Store),
    /// The native settings panel (boxed: by far the largest variant, and there
    /// is at most one settings window).
    Settings(Box<Settings>),
    /// A native image viewer (placeholder cells + a Kitty graphics placement).
    ImageView(crate::imageview::ImageView),
    /// The native file manager (local disk or a remote system over ssh).
    FileManager(crate::filemanager::DynFileManager),
    /// The native log viewer (tail of ~/tuiui-debug.log + clipboard copy).
    Logs(crate::logsview::LogsView),
    /// The activity monitor — a live table of hosted apps with kill-app controls.
    Activity(Activity),
}

impl WinContent {
    fn render(&self, host: &dyn AppHost, w: i32, h: i32, focused: bool) -> crate::buffer::CellBuffer {
        match self {
            WinContent::App(id) => {
                let mut buf = host.snapshot(*id).unwrap_or_else(|| crate::buffer::CellBuffer::new(w, h));
                // The real terminal cursor is hidden, so paint the app's text
                // cursor as an inverse cell (focused window only).
                if focused {
                    if let Some((cx, cy)) = host.cursor(*id) {
                        if let Some(c) = buf.get(cx as i32, cy as i32).copied() {
                            let mut c = c;
                            c.attrs.inverse = !c.attrs.inverse;
                            buf.set(cx as i32, cy as i32, c);
                        }
                    }
                }
                buf
            }
            WinContent::Store(s) => s.render(w, h),
            WinContent::Settings(s) => s.render(w, h),
            WinContent::ImageView(v) => v.render(w, h),
            WinContent::FileManager(f) => f.render(w, h),
            WinContent::Logs(l) => l.render(w, h),
            WinContent::Activity(a) => a.render(w, h),
        }
    }
}

// ── Public message type ───────────────────────────────────────────────────────

/// All input the front-end (or a future daemon client) can send to the core.
///
/// This enum is intentionally minimal — exactly the surface needed for Slice 1.
/// Additional variants (e.g. scroll, touch, IPC commands) belong in later
/// slices once the socket transport is defined.
/// Why a window was closed; logged with every close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseCause {
    /// Kill clicked in the confirm-close dialog.
    ConfirmClick,
    /// Kill confirmed via keyboard (Enter on Kill button) in the confirm-close dialog.
    ConfirmKey,
    /// The app's process exited on its own.
    AppExited,
    /// The connection to the app server ended.
    AppServerLost,
    /// A built-in panel (Store, Settings, File Manager, Logs, Activity) closed.
    Panel,
}

impl CloseCause {
    /// The token written to the debug log.
    pub fn token(self) -> &'static str {
        match self {
            CloseCause::ConfirmClick => "confirm-click",
            CloseCause::ConfirmKey => "confirm-key",
            CloseCause::AppExited => "app-exited",
            CloseCause::AppServerLost => "app-server-lost",
            CloseCause::Panel => "panel",
        }
    }
}

/// How many recent close lines `SessionCore` keeps for tests.
const CLOSE_LOG_CAP: usize = 32;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub enum ClientMsg {
    /// Spawn a new PTY-backed application window.
    Launch {
        /// Short human-readable name shown in the titlebar and dock.
        name: String,
        /// Executable to run (passed to the PTY host verbatim).
        command: String,
        /// Additional arguments for the child process.
        args: Vec<String>,
        /// Working directory for the child (absolute path). Optional so older
        /// senders, which never had the field, still parse.
        #[serde(default)]
        cwd: Option<String>,
        /// Open the window maximized, whatever `launch_maximized` says.
        #[serde(default)]
        maximized: bool,
        /// `tuiui launch --answer` rules for this window. Empty (the default)
        /// means nothing is answered automatically.
        #[serde(default)]
        answers: Vec<crate::autoanswer::AnswerSpec>,
        /// `--answer-timeout` seconds; 0 (the default) means the 60 s default.
        #[serde(default)]
        answer_timeout: u64,
        /// A random token `tuiui launch` generated so the desktop can answer
        /// which app it opened even when the program exits at once. `None` (the
        /// default) for launches that do not ask; older senders omit the field.
        #[serde(default)]
        token: Option<String>,
    },
    /// Control-socket answer to a `Launch` that carried a token: the desktop
    /// replies with one JSON line `{"token":T,"app":N,"pid":P}`,
    /// `{"token":T,"error":"..."}` or `{"token":T,"waiting":true}`. Never
    /// reaches the session; the daemon's control thread answers it from the
    /// shared launch records.
    LaunchResult { token: String },
    /// Left-button press at screen coordinates `p`.
    MouseDown(Point),
    /// Left-button drag (button still held) at screen coordinates `p`.
    MouseDrag(Point),
    /// Left-button release at screen coordinates `p`.
    MouseUp(Point),
    /// Raw input bytes to forward to the focused app.
    Key(Vec<u8>),
    /// Terminal was resized to `w` × `h` cells.
    Resize { w: i32, h: i32 },
    /// Toggle maximize / restore on the focused window (keyboard command).
    MaximizeFocused,
    /// Minimize the focused window to the dock (keyboard command).
    MinimizeFocused,
    /// Snap the focused window to a screen half (keyboard command).
    SnapFocused(SnapZone),
    /// Tile all windows into the configured grid (one-shot).
    TileAll,
    /// The client got through to a saved system with mosh, after the person
    /// asked for it there: it is no longer kept on ssh.
    MoshWorks {
        name: String,
        host: String,
        #[serde(default)]
        port: Option<u16>,
    },
    /// Toggle auto-tile mode.
    ToggleAutoTile,
    /// Send the focused window to grid cell N (1-based, row-major).
    SendToCell(u8),
    /// Open/close the launcher dropdown menu (keyboard command).
    ToggleMenu,
    /// Open/close the Spotlight search overlay (keyboard command).
    ToggleSpotlight,
    /// Type a character into the Spotlight query.
    LauncherChar(char),
    /// Delete the last character of the Spotlight query.
    LauncherBackspace,
    /// Move the launcher highlight up.
    LauncherUp,
    /// Move the launcher highlight down.
    LauncherDown,
    /// Collapse the cascade one level (Menu mode, ←).
    LauncherLeft,
    /// Descend into the focused submenu (Menu mode, →).
    LauncherRight,
    /// Launch the highlighted entry (Enter).
    LauncherEnter,
    /// Dismiss the launcher (Escape).
    LauncherEsc,
    /// Open the store window (or focus it if already open).
    OpenStore,
    /// Store: move selection up / down.
    StoreUp,
    StoreDown,
    /// Store: previous / next category.
    StorePrevCategory,
    StoreNextCategory,
    /// Store: type into / edit the search query.
    StoreChar(char),
    StoreBackspace,
    /// Store: install or launch the selected app (Enter).
    StoreActivate,
    /// Store: close the store window (Escape).
    StoreClose,
    /// Open the settings window (or focus it if already open).
    OpenSettings,
    /// Settings: move selection up / down.
    SettingsUp,
    SettingsDown,
    /// Settings: previous / next section.
    SettingsPrevSection,
    SettingsNextSection,
    /// Settings: decrease / increase / toggle the selected setting.
    SettingsLeft,
    SettingsRight,
    SettingsToggle,
    /// Settings (Apps add form): type a character into the focused field.
    SettingsChar(char),
    /// Settings (Apps add form): delete the last character of the focused field.
    SettingsBackspace,
    /// Settings (Apps add form): abandon the form without saving (Escape).
    SettingsCancelEdit,
    /// Settings: close the settings window (Escape).
    SettingsClose,
    /// Open the file-manager window (or focus it if already open).
    OpenFileManager,
    /// File manager: move the cursor.
    FileManagerUp,
    FileManagerDown,
    FileManagerLeft,
    FileManagerRight,
    /// File manager: enter the focused entry (navigate / open).
    FileManagerActivate,
    /// File manager: history back.
    FileManagerBack,
    /// File manager: navigate to the parent directory.
    FileManagerParent,
    /// File manager: cycle Icon / List / Columns view.
    FileManagerToggleView,
    /// File manager: set the view directly.
    FileManagerViewIcon,
    FileManagerViewList,
    FileManagerViewColumns,
    /// File manager: toggle the preview pane.
    FileManagerTogglePreview,
    /// File manager: toggle hidden (dot) entries.
    FileManagerToggleHidden,
    /// File manager: begin the new-folder overlay.
    FileManagerNewFolder,
    /// File manager: begin the rename overlay.
    FileManagerRename,
    /// File manager: begin the delete confirmation.
    FileManagerDelete,
    /// File manager: copy / cut the selection to the clipboard.
    FileManagerCopy,
    FileManagerCut,
    /// File manager: paste the clipboard into the current directory.
    FileManagerPaste,
    /// File manager: type / delete a character in an overlay text field.
    FileManagerChar(char),
    FileManagerBackspace,
    /// File manager: commit the active overlay (Enter).
    FileManagerCommit,
    /// File manager: cancel the active overlay (Escape).
    FileManagerCancel,
    /// File manager: close the window (Escape with no overlay).
    FileManagerClose,
    /// File manager: open a new tab on the current folder.
    FileManagerNewTab,
    /// File manager: close the active tab.
    FileManagerCloseTab,
    /// File manager: focus the next tab.
    FileManagerNextTab,
    /// Open the activity-monitor window (or focus it if already open).
    OpenActivity,
    /// Activity monitor: move selection up / down.
    ActivityUp,
    ActivityDown,
    /// Activity monitor: request to kill the selected app (Enter / `k`).
    /// Returns the requested kill via the in-app confirm overlay when the app
    /// is alive, or kills immediately when it's already dead.
    ActivityKill,
    /// Activity monitor: confirm a pending kill (`Enter` / `y` from confirm).
    ActivityConfirmKill,
    /// Activity monitor: cancel a pending kill (`Esc` / `n` from confirm).
    ActivityCancelKill,
    /// Activity monitor: kill every row currently in the `dead` state.
    ActivityKillDead,
    /// Activity monitor: force a refresh of the row list (`r`).
    ActivityRefresh,
    /// Activity monitor: close the panel (`Esc` when no kill is pending).
    ActivityClose,
    /// Toggle the keyboard-shortcut help overlay.
    ToggleHelp,
    /// Open an image file in a native image-viewer window.
    OpenImage(String),
    /// Working-directory picker: navigation, expand/collapse, confirm, cancel.
    DirPickerUp,
    DirPickerDown,
    DirPickerExpand,
    DirPickerCollapse,
    DirPickerConfirm,
    DirPickerCancel,
    DirPickerToggleHidden,
    /// Picker: start the new-folder name input.
    DirPickerNewFolder,
    /// Picker: type / delete a character of the new-folder name.
    DirPickerChar(char),
    DirPickerBackspace,
    /// Left-button double-click at screen coordinates `p` (desktop: open icon).
    MouseDouble(Point),
    /// Right-button press at screen coordinates `p` (desktop: context menu).
    MouseRightDown(Point),
    /// Desktop overlay (rename / new-folder): type a character.
    DesktopChar(char),
    /// Desktop overlay: delete the last character.
    DesktopBackspace,
    /// Desktop overlay: commit (Enter).
    DesktopCommit,
    /// Desktop overlay: cancel (Escape).
    DesktopCancel,
    /// Begin renaming the currently focused window (keyboard shortcut / double-click).
    RenameFocused,
    /// Type a character into the window rename buffer.
    RenameChar(char),
    /// Delete the last character from the window rename buffer.
    RenameBackspace,
    /// Commit the window rename (sets the new title; empty buffer = cancel).
    RenameCommit,
    /// Cancel the window rename without changing the title.
    RenameCancel,
    /// Confirm the close-window dialog (Enter / y): close the pending window.
    ConfirmCloseYes,
    /// Dismiss the close-window dialog (Esc / n) without closing.
    ConfirmCloseNo,
    /// Confirm the launch-warning dialog (Enter / y): launch the pending entry.
    LaunchWarnYes,
    /// Dismiss the launch-warning dialog (Esc / n) without launching.
    LaunchWarnNo,
    /// Shut down the daemon entirely (kills all apps). Sent by `tuiui kill` on
    /// the control socket, after it has asked and left a note
    /// ([`crate::stopnote`]). Without the note nothing stops. From an attached
    /// client it only opens the dialog, like [`ClientMsg::AskShutdown`].
    Shutdown,
    /// Open the "Shut down tuiui?" dialog (`Ctrl+Space` then `Q`).
    AskShutdown,
    /// Tell the person about a stop that nobody had confirmed. The daemon makes
    /// it for itself; it never comes over a socket.
    #[serde(skip)]
    StopRefused(String),
    /// The saved seats stay closed after this start of the machine; the reason
    /// is in the instance folder ([`crate::atstart`]).
    SeatsClosed,
    /// Restart the frontend only, keeping the apphost (and apps) alive.
    Reload,
    /// Detach the currently attached client (apps keep running). Sent on the
    /// control socket by `tuiui attach --takeover`, like `tmux attach -d`.
    DetachClient,
    /// The attached client's terminal capabilities and protocol handshake, sent
    /// right after it attaches. Without Kitty graphics, desktop / file-manager
    /// icons are drawn as cell tiles instead of image placements. `proto` is the
    /// client's protocol version (0 = older than the handshake), `client` a name
    /// such as "pocketcommander", and `touch` whether it has a touch screen.
    ClientCaps {
        kitty_graphics: bool,
        /// The client's protocol version; 0 when the field is absent.
        #[serde(default)]
        proto: u32,
        /// A name for the client, e.g. "pocketcommander"; empty when absent.
        #[serde(default)]
        client: String,
        /// Whether the client has a touch screen; false when absent.
        #[serde(default)]
        touch: bool,
    },
    /// Control-socket query: the daemon replies with one JSON line
    /// `{"attached":bool}` (whether a desktop client is attached). Never
    /// reaches the session.
    AttachStatus,
    /// A raw mouse event destined for the focused app's PTY (passthrough).
    MouseInput(crate::mouse::MouseInput),
    /// Scroll the scrollback of the PTY window under `p` by `lines`
    /// (+ = back into history). Sent by the wheel when no overlay claims it.
    ScrollAt { p: Point, lines: i32 },
    /// Power-menu Add Remote form: type a character into the focused field.
    PowerFormChar(char),
    /// Power-menu form: delete the last character of the focused field.
    PowerFormBackspace,
    /// Power-menu form: focus the next / previous field (Tab / Shift-Tab, ↓ / ↑).
    PowerFormNext,
    PowerFormPrev,
    /// Power-menu form: cycle the theme field (← / →).
    PowerFormLeft,
    PowerFormRight,
    /// Power-menu form: Enter — advance, submitting from the last field.
    PowerFormCommit,
    /// Power-menu form: Esc — back to the Systems submenu.
    PowerFormCancel,
    /// Apply (and persist) a theme by name. Sent by the client on attach when
    /// `TUIUI_THEME` is set — how a per-system theme rides over ssh.
    SetTheme(String),
    /// Logs viewer: scroll one line / one page.
    LogsUp,
    LogsDown,
    LogsPageUp,
    LogsPageDown,
    /// Logs viewer: copy the log tail to the host clipboard (OSC 52).
    LogsCopy,
    /// Logs viewer: re-read the log file.
    LogsRefresh,
    /// Logs viewer: close the window.
    LogsClose,
}

impl ClientMsg {
    /// Whether this ends running apps, or answers "yes" to a question on screen
    /// about it. `tuiui msg` does not pass these on.
    pub fn ends_apps(&self) -> bool {
        matches!(
            self,
            ClientMsg::Shutdown | ClientMsg::ConfirmCloseYes | ClientMsg::ActivityKill | ClientMsg::ActivityConfirmKill
        )
    }

    /// What the debug log says about this message: its name, and content only
    /// for the variants listed here. A new variant logs its name alone, until
    /// someone decides that its content is never typed text, an argument or
    /// anything else private.
    pub fn log_form(&self) -> String {
        match self {
            ClientMsg::Launch { name, args, cwd, maximized, answers, .. } => format!(
                "Launch {{ name: {name:?}, cwd: {cwd:?}, maximized: {maximized}, {} arguments, {} answers }}",
                args.len(),
                answers.len()
            ),
            ClientMsg::SnapFocused(_)
            | ClientMsg::SendToCell(_)
            | ClientMsg::Resize { .. }
            | ClientMsg::MouseDown(_)
            | ClientMsg::MouseUp(_)
            | ClientMsg::MouseDrag(_)
            | ClientMsg::MouseDouble(_)
            | ClientMsg::MouseRightDown(_)
            | ClientMsg::ScrollAt { .. }
            | ClientMsg::ClientCaps { .. }
            | ClientMsg::OpenImage(_)
            | ClientMsg::SetTheme(_) => format!("{self:?}"),
            _ => {
                let all = format!("{self:?}");
                all.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default().to_string()
            }
        }
    }
}

// ── Output frame type ─────────────────────────────────────────────────────────

/// One rendered desktop frame, ready for the compositor.
///
/// The layers are already in z-ordered form (chrome on top of windows on top of
/// desktop background).  The cursor position, if `Some`, should be rendered by
/// the compositor as an inverse-video overlay.
pub struct Frame {
    /// Compositor layers ordered bottom-to-top.
    pub layers: Vec<Layer>,
    /// Screen-space cursor position, or `None` if the cursor is hidden.
    pub cursor: Option<Point>,
    /// Image placements (Kitty graphics) for the visible ImageView windows.
    pub images: Vec<crate::protocol::ImagePlacement>,
}

// ── Session core ──────────────────────────────────────────────────────────────

/// Owns the window manager and all running app instances.
///
/// `SessionCore` is the clean `ClientMsg`-in / `Frame`-out boundary.
/// All internal state (window geometry, PTY handles, drag tracking) is
/// fully encapsulated; callers interact only through [`apply`](Self::apply)
/// and [`build_frame`](Self::build_frame).
///
/// A future daemon will serialise `ClientMsg` over a socket and deliver the
/// resulting `Frame` layers to a remote renderer — keeping this struct on the
/// server side.
pub struct SessionCore {
    wm: WindowManager,
    contents: HashMap<WindowId, WinContent>,
    apphost: Box<dyn AppHost>,
    /// The store window's id, if open (so it can be re-focused, not re-opened).
    store_win: Option<WindowId>,
    /// The settings window's id, if open.
    settings_win: Option<WindowId>,
    /// The file-manager window's id, if open.
    filemanager_win: Option<WindowId>,
    /// Remote file-manager windows: window → (system name, ssh target, port).
    remote_fms: HashMap<WindowId, (String, String, Option<u16>)>,
    /// Cross-window file clipboard for system↔system transfers: the source
    /// window's ssh backend (`None` = local disk) and the copied paths.
    transfer: Option<(FmBackend, Vec<std::path::PathBuf>)>,
    /// Post-update safety dialog: the running apphost predates this binary's
    /// minimum-compatible protocol, so a full app-server restart (which closes
    /// the user's apps) is needed for everything to work. The dialog gives
    /// them a chance to save work first.
    compat_dialog: bool,
    /// Its "Restart app server" button is selected. Off when it opens: Enter
    /// alone keeps the apps.
    compat_yes: bool,
    /// Set once the user was warned (so Settings can show the restart row even
    /// after the dialog is dismissed).
    apphost_outdated: bool,
    /// The logs-viewer window's id, if open.
    logs_win: Option<WindowId>,
    /// The activity-monitor window's id, if open.
    activity_win: Option<WindowId>,
    /// Text to put on the HOST terminal's clipboard (OSC 52), shipped to the
    /// client in the next frame: log copies and app OSC-52 stores.
    pending_clipboard: Option<String>,
    /// Dock-ordered list of (id, display-name) pairs.
    titles: Vec<(WindowId, String)>,
    /// Immutable grouping key per window (set at spawn/open; never mutated).
    app_keys: HashMap<WindowId, String>,
    /// The launch token of each window that was started with one, stored in
    /// the window's `WinMeta` (and so in `ps --json` / restores).
    window_tokens: HashMap<WindowId, String>,
    /// Windows the user explicitly renamed: their label no longer follows the
    /// app's OSC title (see [`sync_app_titles`](Self::sync_app_titles)).
    user_renamed: std::collections::HashSet<WindowId>,
    /// User renames waiting to be typed into Claude Code windows as `/rename`.
    claude_renames: HashMap<WindowId, crate::claude::PendingRename>,
    /// `tuiui launch --answer` rules pending per window (stepped by the frame
    /// loop and, while non-empty, by the daemon's idle loop).
    auto_answers: HashMap<WindowId, Vec<crate::autoanswer::AnswerRule>>,
    /// `--answer` rules that ended without matching, per window (shown by
    /// `tuiui ps --json` as `answers_unmatched`).
    auto_unmatched: HashMap<WindowId, Vec<String>>,
    /// Windows whose app did not get its input, and when. Drawn by
    /// [`crate::inputnotice`] until it expires.
    input_refused: HashMap<WindowId, (crate::apphost::proto::InputOutcome, std::time::Instant)>,
    /// When the user last typed / clicked into each app (the Claude rename
    /// never types over fresh input).
    last_app_input: HashMap<AppId, std::time::Instant>,
    /// The app_key of the dock group whose chooser popup is open (`None` = closed).
    dock_popup: Option<String>,
    /// Dock right-click context menu: `Some((target window, anchor x of the
    /// clicked pill))` while open, `None` when closed.
    dock_ctx: Option<(WindowId, i32)>,
    /// Menubar power-button label: the host name + ▾ (computed once at startup).
    power_label: String,
    /// Active window rename: `Some((id, buffer))` while the user is typing a new
    /// name. `None` when no rename is in progress.
    rename: Option<(WindowId, String)>,
    cfg: Config,
    w: i32,
    h: i32,
    drag: Option<Hit>,
    /// Pointer position where the current drag was pressed, and whether it has
    /// passed the drag threshold. A plain click (or sub-threshold jitter) on a
    /// titlebar must NOT move/untile the window — only a real drag does.
    drag_start: Option<Point>,
    /// Rect and state of the window when a titlebar move began. A swap gives
    /// the other window this cell, not the position the drag has moved to.
    drag_from: Option<(Rect, WindowState)>,
    drag_armed: bool,
    cursor: Point,
    /// Set when the user clicks the menubar quit button; polled by the loop.
    /// In daemon mode this means "detach", not "shut down".
    quit: bool,
    /// Why the attached client is being detached: `Some("takeover")` when
    /// another client took over via `tuiui attach --takeover`, `None` for a
    /// normal user detach. Shipped in `Flags::detach_reason` on the final
    /// frame; cleared together with `quit` by [`clear_quit`](Self::clear_quit).
    detach_reason: Option<String>,
    /// The attached client's capabilities (proto, client name, touch screen,
    /// kitty graphics). Set when a client sends `ClientMsg::ClientCaps`,
    /// reset to `Default` on detach or takeover.
    client_caps: ClientCapsInfo,
    /// Set by `ClientMsg::Shutdown` — the daemon should exit and kill all apps.
    shutdown: bool,
    /// Set by `ClientMsg::Reload` — the daemon should restart the frontend only,
    /// keeping the apphost (and all apps) alive.
    reload: bool,
    /// The app launcher (menubar dropdown + Spotlight overlay).
    launcher: Launcher,
    /// The top-right power menu (Exit / Restart / Shutdown + confirm dialogs).
    power_menu: PowerMenu,
    /// Modal Detach / Kill / Cancel prompt shown when closing an app window.
    confirm_close: ConfirmClose,
    /// The last `CLOSE_LOG_CAP` close lines logged (same strings as `dbg_log`), for tests.
    close_log: Vec<String>,
    /// Modal "are you sure?" shown before launching an app entry flagged `warn`.
    launch_warn: LaunchWarn,
    /// Shared host-state snapshot refreshed by the daemon's `SystemPoller`.
    tray_state: std::sync::Arc<std::sync::RwLock<crate::system::SystemState>>,
    /// Wakes the loop that draws this session, for what happens on other threads.
    wakers: crate::apphost::wake::Wakers,
    /// Something in here changed since the last [`take_changed`](Self::take_changed).
    changed: bool,
    /// What the host and the tray looked like at the last
    /// [`sources_changed`](Self::sources_changed).
    seen_host: Option<u64>,
    seen_tray: crate::system::SystemState,
    /// The menubar status tray (open popover state + hit-testing).
    tray: crate::tray::Tray,
    /// The OS backend that applies tray control intents (volume/wifi/bluetooth).
    backend: Box<dyn crate::system::Backend>,
    /// Target-cell highlight shown while dragging a window near an edge.
    drag_preview: Option<Rect>,
    /// The working-directory picker, open while a flagged launch awaits a dir.
    dirpicker: Option<crate::dirpicker::DirPicker>,
    /// Whether the keyboard-shortcut help overlay is showing.
    help_open: bool,
    /// Whether the full-screen "simple" view mode is active.
    simple: bool,
    /// Decoded-image cache for ImageView windows (the native image layer).
    images: crate::imagestore::ImageStore,
    /// The wallpaper-level desktop icons (merged `~/Desktop` + pins).
    desktop: crate::desktop::DesktopIcons,
    /// When [`poll_desktop_dir`](Self::poll_desktop_dir) last actually stat'd
    /// the desktop folder (throttle so every tick doesn't hit the filesystem).
    desktop_last_poll: std::time::Instant,
    /// The desktop folder's modified-time as of the last poll, so a changed
    /// mtime (folder/file created or removed outside tuiui) is detected.
    desktop_last_mtime: Option<std::time::SystemTime>,
    /// Maps a hosted app's Kitty image id `(window, kitty_id)` to the `ImageStore`
    /// id its PNG was loaded under (populated by [`refresh_app_graphics`]).
    app_image_ids: HashMap<(WindowId, u32), u64>,
    /// Background loader for file-manager / desktop thumbnails (off the desktop
    /// loop so a slow/offloaded image never freezes the UI).
    thumb_loader: crate::thumbnail::ThumbLoader,
    /// Maps a source image path to its loaded thumbnail `ImageStore` id.
    thumb_ids: HashMap<std::path::PathBuf, u64>,
    /// Pre-generated large file-type icons (one per role) → `ImageStore` id.
    role_icon_ids: HashMap<crate::openwith::Role, u64>,
    /// Last `WinMeta` blob pushed to the apphost per app window (change-gate so
    /// we only send `set_meta` when a window actually moved/retitled/minimized).
    last_meta: HashMap<WindowId, Vec<u8>>,
    /// Saved remote systems shown in the power menu's Systems submenu.
    systems: Vec<crate::systems::RemoteSystem>,
    /// Set when the user picked a system to switch to: shipped to the client in
    /// the next frame (alongside `quit`), which exits and ssh-es over.
    switch_to: Option<crate::systems::SwitchSpec>,
    /// The seat restart watch (tsk-cednkh): which enabled seat apps exited,
    /// what restart is pending, and the per-seat count. Stepped by the daemon
    /// tick and by `serve_client` (one decision, one state). Persisted in the
    /// instance's socket directory so a reload keeps the count.
    seat_watch: SeatWatchState,
    /// Test seam (tsk-cednkh fix round): when set, [`load_seats_checked`](Self::load_seats_checked)
    /// returns this list instead of reading `seats.toml`, so a unit test can
    /// drive the seat watch without touching the real config or socket
    /// directories. Always `None` in the daemon.
    seat_source_override: Option<crate::seats::Seats>,
    /// Test seam (tsk-cednkh round-2 item 6): when set, [`load_seats_checked`](Self::load_seats_checked)
    /// reads and parses THIS file instead of the instance's `seats.toml`, and the
    /// freshness cache stats this file, so a unit test can drive the real
    /// read/stat path against a private file without touching the real config
    /// directory. Always `None` in the daemon.
    seats_file_override: Option<std::path::PathBuf>,
    /// Test seam (tsk-cednkh fix round): when set, [`persist_seat_watch`](Self::persist_seat_watch)
    /// writes the watch state here instead of the instance's socket directory,
    /// so a unit test never touches the live daemon's file. Always `None` in the
    /// daemon (it persists to `socket_dir()`).
    seat_watch_dir_override: Option<std::path::PathBuf>,
    /// The socket directory the DAEMON loaded the watch from, set by
    /// [`load_seat_watch`](Self::load_seat_watch) (tsk-cednkh final review
    /// item A). Only the daemon calls that, so this is the daemon marker: an
    /// in-process core (a test, a client process) never has it and never
    /// writes `seatwatch.toml`, which would clobber the real watch file.
    daemon_seat_watch_dir: Option<std::path::PathBuf>,
    /// The seat-watch state as it was last written to disk (tsk-cednkh fix
    /// round, review 12750 MUST FIX 2). The daemon writes `seatwatch.toml` only
    /// when the serialized state differs from this, so a seat that merely runs
    /// causes no disk write. `None` until the first write (forces one).
    last_saved_watch: Option<crate::seatwatch::SeatWatchState>,
    /// The seats file as it was last read, with the file's stat when it was
    /// read (tsk-cednkh round-2 item 6). The seat watch re-reads `seats.toml`
    /// only when its stat (mtime, length, inode) changed, shared by
    /// [`load_seats_checked`](Self::load_seats_checked) and [`seat_watch_needs_tick`](Self::seat_watch_needs_tick),
    /// instead of once per call. This replaces the old one-second time cache:
    /// a healthy run still costs one `stat` per tick instead of a read, but a
    /// clock that jumps backwards or forwards can no longer make the watch
    /// serve a stale list for up to a second, and a change within the same
    /// second is picked up on the next tick. `None` until the first read. A
    /// `RefCell` because the cache is refreshed from `&self` readers
    /// (`seat_watch_needs_tick`); `SessionCore` is never required to be `Send`.
    /// The stat is an `Option` so a file that is missing (no stat) caches as
    /// `None` and is re-read the moment it appears.
    /// The stat key of the seats freshness cache: `(mtime, length, inode)`, or
    /// `None` when the file is missing or cannot be statted.
    seats_cache: std::cell::RefCell<Option<(Option<SeatsFileStat>, crate::seats::Seats)>>,
    /// Suppresses the `apply {:?}` debug dump for one internal `apply` call
    /// (tsk-cednkh round-2 item 5). The seatwatch relaunch path logs the seat
    /// by name itself, and must not additionally dump the whole `Launch` (args
    /// AND `--answer` rules) on every restart. Always `false` except inside
    /// [`apply_quiet`](Self::apply_quiet).
    quiet_apply: bool,
    /// tsk-b7wpsh review items 3 and 7: the deferred apphost-replace pump's
    /// per-host attempt state. `Instant::now()` while a `ReplaceIfIdle`
    /// request is in flight, so a host that never answers is asked again only
    /// after the backoff. `Some(Instant)` once the old server has exited and
    /// the replacement could not be brought up, so the pump retries the
    /// connect on later ticks instead of leaving the dead host in place until
    /// a reload. Cleared on a successful swap.
    replace_state: Option<std::time::Instant>,
    /// The running replacement of the app server; its thread sends one result.
    replace_job: Option<std::sync::mpsc::Receiver<Replaced>>,
    /// The old app server has exited and no replacement is connected yet: the
    /// next job skips the request, which only a dead connection would get.
    replace_owed: bool,
    /// The app server that ended by itself, until the next one is connected.
    lost: Option<LostServer>,
    /// Launches that wait for the next app server.
    launch_queue: LaunchQueue,
    /// The last launches, keyed by token, for `tuiui launch`'s token
    /// handshake. The daemon's control thread reads it; the session
    /// writes it. Empty for in-process/test sessions (a private list).
    launch_records: std::sync::Arc<LaunchRecords>,
    /// tsk-b7wpsh review 13436 item B: a replacement has already been performed
    /// this daemon life. When the server that came up after it STILL reports
    /// another build (the service runs a different binary), the pump must not
    /// ask again; it would loop about every backoff window until the
    /// supervisor's start limit stopped it. This flag makes `apphost_replace_pending()`
    /// ignore the build check after the first replacement, so the loop's gate
    /// goes false (no more asks, no 1 s tick) while the server is kept and the
    /// Settings row still shows it is on another build.
    replace_attempted: bool,
}

/// One launch the desktop has finished (or is still working on), keyed by the
/// random token `tuiui launch` generated. The daemon's control thread answers
/// `ClientMsg::LaunchResult` from here; the session writes it. Only the last
/// [`LAUNCH_RECORDS`] are kept, so a long-running desktop does not grow it.
pub const LAUNCH_RECORDS: usize = 64;

#[derive(Debug, Clone)]
pub struct LaunchRecord {
    pub token: String,
    /// Some once the app exists (even if it has since exited): the app number
    /// and pid `tuiui launch --json` reports. `None` while it still waits.
    pub app: Option<u64>,
    pub pid: Option<u32>,
    /// Some when the spawn itself failed (no such program, bad cwd, ...).
    pub error: Option<String>,
}

/// The shared, locked list behind [`LaunchRecord`]s. The session writes under
/// the lock; the control thread reads under the same lock. A mutex (not a
/// lock-free structure) keeps the "last 64" trimming and the read atomic
/// together, and both sides touch it only a few times per launch.
#[derive(Default)]
pub struct LaunchRecords {
    items: std::sync::Mutex<Vec<LaunchRecord>>,
}

impl LaunchRecords {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<LaunchRecord>> {
        self.items.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Set (or replace, if the token is known) one launch's outcome, keeping
    /// the most recent [`LAUNCH_RECORDS`]. Called by the session on spawn and
    /// by the control thread when a launch first arrives (pending).
    pub fn record(&self, token: &str, app: Option<u64>, pid: Option<u32>, error: Option<String>) {
        let mut v = self.lock();
        v.retain(|r| r.token != token);
        v.push(LaunchRecord { token: token.to_string(), app, pid, error });
        let keep = v.len().saturating_sub(LAUNCH_RECORDS);
        v.drain(..keep);
    }

    /// The stored launch for `token`, or `None` when this desktop never saw it
    /// (an old desktop, or a token it has not applied yet).
    pub fn lookup(&self, token: &str) -> Option<LaunchRecord> {
        self.lock().iter().find(|r| r.token == token).cloned()
    }
}

impl SessionCore {
    /// Use a shared launch-result list (the daemon installs one the control
    /// thread also reads). Without it the session keeps a private list, which
    /// is all an in-process session needs.
    pub fn set_launch_records(&mut self, records: std::sync::Arc<LaunchRecords>) {
        self.launch_records = records;
    }

    /// The shared launch-result list (the daemon's, shared with its control
    /// thread). Read by tests and by the daemon to answer `LaunchResult`.
    pub fn launch_records(&self) -> &std::sync::Arc<LaunchRecords> {
        &self.launch_records
    }
    ///
    /// Create a new session for a terminal of size `w` × `h` cells.
    ///
    /// The work area is set to exclude the single-row menubar at the top and
    /// the single-row dock at the bottom, i.e. `Rect::new(0, 1, w, h - 2)`.
    pub fn new(w: i32, h: i32, cfg: Config) -> Self {
        Self::with_apphost(w, h, cfg, Box::new(LocalAppHost::new()))
    }

    /// Construct a session backed by a specific [`AppHost`]. The daemon injects
    /// a `RemoteAppHost` here (Phase 2b); tests and in-process use get the
    /// default `LocalAppHost` via [`new`](Self::new).
    pub fn with_apphost(w: i32, h: i32, cfg: Config, apphost: Box<dyn AppHost>) -> Self {
        let work = Rect::new(0, 1, w, h - 2);
        let systems = crate::systems::load();
        let launcher = Launcher::new(Self::build_launcher_apps(&cfg, &systems));
        let desktop_dir = dirs::home_dir().map(|h| h.join("Desktop")).unwrap_or_default();
        let mut core = Self {
            wm: WindowManager::new(work),
            contents: HashMap::new(),
            apphost,
            store_win: None,
            settings_win: None,
            filemanager_win: None,
            remote_fms: HashMap::new(),
            transfer: None,
            compat_dialog: false,
            compat_yes: false,
            apphost_outdated: false,
            logs_win: None,
            activity_win: None,
            pending_clipboard: None,
            titles: Vec::new(),
            app_keys: HashMap::new(),
            window_tokens: HashMap::new(),
            user_renamed: std::collections::HashSet::new(),
            claude_renames: HashMap::new(),
            auto_answers: HashMap::new(),
            auto_unmatched: HashMap::new(),
            input_refused: HashMap::new(),
            last_app_input: HashMap::new(),
            dock_popup: None,
            dock_ctx: None,
            power_label: Self::host_power_label(),
            rename: None,
            cfg,
            w,
            h,
            drag: None,
            drag_start: None,
            drag_from: None,
            drag_armed: false,
            cursor: Point::new(w / 2, h / 2),
            quit: false,
            detach_reason: None,
            client_caps: ClientCapsInfo { proto: 0, client: String::new(), touch: false, kitty_graphics: false },
            shutdown: false,
            reload: false,
            launcher,
            power_menu: PowerMenu::new(),
            confirm_close: ConfirmClose::new(),
            close_log: Vec::new(),
            launch_warn: LaunchWarn::new(),
            tray_state: std::sync::Arc::new(std::sync::RwLock::new(crate::system::SystemState::default())),
            changed: true,
            seen_host: None,
            seen_tray: crate::system::SystemState::default(),
            tray: crate::tray::Tray::new(),
            backend: crate::system::backend(),
            drag_preview: None,
            dirpicker: None,
            help_open: false,
            simple: false,
            images: crate::imagestore::ImageStore::new(),
            desktop: crate::desktop::DesktopIcons::new(desktop_dir),
            desktop_last_poll: std::time::Instant::now(),
            desktop_last_mtime: None,
            app_image_ids: HashMap::new(),
            thumb_loader: crate::thumbnail::ThumbLoader::new(),
            thumb_ids: HashMap::new(),
            role_icon_ids: HashMap::new(),
            last_meta: HashMap::new(),
            systems,
            switch_to: None,
            seat_watch: SeatWatchState::default(),
            seat_source_override: None,
            seats_file_override: None,
            seat_watch_dir_override: None,
            daemon_seat_watch_dir: None,
            last_saved_watch: None,
            seats_cache: std::cell::RefCell::new(None),
            quiet_apply: false,
            replace_state: None,
            replace_job: None,
            wakers: Default::default(),
            replace_owed: false,
            lost: None,
            launch_queue: LaunchQueue::default(),
            launch_records: std::sync::Arc::new(LaunchRecords::new()),
            replace_attempted: false,
        };
        core.generate_role_icons();
        core.reload_desktop();
        core
    }

    /// Generate the large file-type icons once and cache them in the image store.
    fn generate_role_icons(&mut self) {
        use crate::openwith::Role::*;
        // Match the icon-image cell box aspect (cells are ~8×16px), at 2× for crispness.
        let w = ((crate::desktop::ICON_W - 2).max(2) * 16) as u32;
        let h = ((crate::desktop::ICON_H - 1).max(1) * 32) as u32;
        for role in [
            Image, Audio, Video, Text, Code, Archive, Pdf, Directory, Executable, Other,
        ] {
            if let Some(png) = crate::icons::role_icon_png(role, w, h) {
                let id = self.images.store_png(png, w, h);
                self.role_icon_ids.insert(role, id);
            }
        }
    }

    /// Rebuild the desktop icons from the configured pins + saved positions, lay
    /// them out for the current screen, and refresh any image thumbnails.
    fn reload_desktop(&mut self) {
        self.changed = true;
        // layout() must run first: reload() assigns icons to free grid cells, which
        // needs the real column/row count (else everything piles onto cell (0,0)).
        self.desktop.layout(self.w, self.h);
        self.desktop.reload(&self.cfg.desktop_pins, &self.cfg.desktop_positions);
        crate::dbg_log(&format!("desktop reload: {} icons", self.desktop.icons().len()));
        self.refresh_desktop_thumbnails();
    }

    /// Throttled mtime watch for `~/Desktop`: at most every
    /// [`DESKTOP_POLL_INTERVAL`], stat the desktop folder and reload the
    /// desktop when its modified-time changed since the last observed scan —
    /// picks up a folder/file created via the file manager or a terminal
    /// without an FS-watcher dependency. Called once per daemon tick; cheap
    /// (a single `stat`, gated by an `Instant` so most ticks do nothing).
    pub fn poll_desktop_dir(&mut self) {
        let now = std::time::Instant::now();
        if !desktop_poll_due(self.desktop_last_poll, now) {
            return;
        }
        self.desktop_last_poll = now;
        let current = std::fs::metadata(self.desktop.dir()).and_then(|m| m.modified()).ok();
        if desktop_mtime_changed(self.desktop_last_mtime, current) {
            crate::dbg_log("desktop: folder mtime changed, auto-reloading");
            self.reload_desktop();
        }
        self.desktop_last_mtime = current;
    }

    /// Assign already-loaded thumbnails to the desktop's image icons and queue any
    /// not-yet-loaded ones on the background loader. Never blocks on file I/O.
    fn refresh_desktop_thumbnails(&mut self) {
        for (idx, path) in self.desktop.thumbnail_requests() {
            if let Some(&id) = self.thumb_ids.get(&path) {
                self.desktop.set_thumb(idx, id);
            } else {
                // Icon tile is 21 cells wide, 4 tall; cells are ~8x16px.
                self.thumb_loader.request(path, 13 * 8, 4 * 16);
            }
        }
    }

    /// Whether any `--answer` rules are pending. The daemon's idle loop uses
    /// this to wake up on its accept tick and step them while nobody is
    /// attached (an unattended launch is exactly that case).
    pub fn has_pending_answers(&self) -> bool {
        !self.auto_answers.is_empty()
    }

    /// tsk-b7wpsh review items 3 and 7: whether the deferred apphost-replace
    /// pump wants a wake. True while the app server is on another build (the
    /// pump must ask it to exit at the first idle moment, and a failed attempt
    /// must be retried), false otherwise. The daemon's unattended loop ticks
    /// only in that state, so an idle daemon with no pending replace stays
    /// untouched (idle_guard_tests) and an unattended daemon still replaces.
    pub fn apphost_replace_pending(&self) -> bool {
        if self.replace_state.is_some() || self.apphost.connection_lost() {
            // A request is in flight (backoff elapsed, ask now) or a replacement
            // failed and must be retried: keep waking until it clears.
            return true;
        }
        // tsk-b7wpsh review 13436 item B: a replacement has already been
        // performed this daemon life. If the server that came up after it STILL
        // reports another build (the service runs a different binary), do not
        // ask again; the pump would loop about every backoff window. The
        // server is kept and Settings still shows it is on another build
        // (`check_apphost_compat` is independent of this predicate).
        if self.replace_attempted {
            return false;
        }
        match self.apphost.build_version() {
            // A host that reports no build (in-process, or an app server too
            // old to say) is not replaceable: no wake.
            None => false,
            Some(b) => b != crate::VERSION,
        }
    }

    /// tsk-b7wpsh review item 7: record that a `ReplaceIfIdle` request is about
    /// to be sent, so an unanswered request is not repeated every tick. The
    /// pump asks again only after [`REPLACE_BACKOFF`].
    pub fn note_replace_request(&mut self) {
        self.replace_state = Some(std::time::Instant::now());
    }

    /// tsk-b7wpsh review 13436 item B: record that a replacement has been
    /// performed this daemon life (the pump decided to ask and acted on it, or
    /// the startup replace ran). After this the pending predicate ignores the
    /// build check, so a server that still reports another build does not start
    /// a replace loop. Called BEFORE the request is sent, so a failed bring-up
    /// retry also cannot re-ask.
    pub fn note_replace_attempted(&mut self) {
        self.replace_attempted = true;
    }

    /// tsk-b7wpsh review item 7: whether the backoff after an unanswered (or
    /// failed) replace request has elapsed, so the pump may ask again.
    pub fn replace_backoff_elapsed(&self) -> bool {
        match self.replace_state {
            None => true,
            Some(t) => t.elapsed() >= REPLACE_BACKOFF,
        }
    }

    /// Clear the replace attempt state (a successful swap, or the pump giving
    /// up on a host that is no longer another build).
    pub fn clear_replace_state(&mut self) {
        self.replace_state = None;
    }

    /// Replace the app server on a thread; [`poll_replacement`](Self::poll_replacement)
    /// picks up the result.
    pub fn start_replacement(&mut self, work: impl FnOnce() -> Replaced + Send + 'static) {
        self.note_replace_request();
        if let Some(lost) = &mut self.lost {
            lost.tried = true;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let wakers = self.wakers.clone();
        std::thread::spawn(move || {
            let _ = tx.send(work());
            wakers.wake_all();
        });
        self.replace_job = Some(rx);
    }

    pub fn replacement_running(&self) -> bool {
        self.replace_job.is_some()
    }

    pub fn replacement_owed(&self) -> bool {
        self.replace_owed
    }

    /// The app server may have ended by itself: killed, crashed, out of memory.
    /// Then its apps are gone and their windows go too, and the next app server
    /// is owed. Call it before anything that reads the state of an app: the last
    /// known one still says "running".
    pub fn notice_lost_app_server(&mut self) {
        // While it is being replaced or on the way out, its end is no surprise.
        if self.shutdown || self.reload || self.between_servers() || !self.apphost.connection_lost() {
            return;
        }
        // An app whose own end arrived before is handled as usual.
        self.reap_dead();
        let windows: Vec<(WindowId, String)> = self
            .titles
            .iter()
            .filter(|(id, _)| matches!(self.contents.get(id), Some(WinContent::App(_))))
            .map(|(id, title)| (*id, self.app_keys.get(id).unwrap_or(title).clone()))
            .collect();
        for (id, _) in &windows {
            self.close(*id, CloseCause::AppServerLost);
        }
        let by_service = self.apphost.kept_by_service();
        crate::dbg_log(&format!(
            "daemon: the app server ended unexpectedly with {} app(s); {}",
            windows.len(),
            if by_service.is_some() { "waiting for the service to start the next one" } else { "starting the next one" }
        ));
        self.lost = Some(LostServer {
            // Asked now: later the note may be another one.
            next: match by_service {
                None => NextFrom::Us,
                Some(_) if self.apphost.stop_confirmed() => NextFrom::Others,
                Some(pid) => NextFrom::Ending(pid),
            },
            apps: windows.into_iter().map(|(_, name)| name).collect(),
            tried: false,
            looked: None,
        });
        self.replace_owed = true;
        // Starts the pause below: whoever ended the app server may be about to
        // end this daemon too (`tuiui kill`, `service uninstall`).
        self.note_replace_request();
        self.changed = true;
    }

    /// Whether to go on to the next app server now. `answers` says whether one is
    /// listening already. In place of one that the
    /// service ran, none is started just like that: the service does it after a
    /// crash, and a stop on purpose must hold until somebody opens an app. How it
    /// ended is asked once.
    pub fn next_server_due(&mut self, answers: impl FnOnce() -> bool) -> NextServer {
        let rested = self.replace_backoff_elapsed();
        let wanted = !self.launch_queue.is_empty();
        let start_if = |due| if due { NextServer::Start } else { NextServer::Wait };
        let Some(lost) = &mut self.lost else { return start_if(rested) };
        if lost.tried && !rested {
            return NextServer::Wait;
        }
        if wanted || (rested && matches!(lost.next, NextFrom::Us)) {
            return NextServer::Start;
        }
        if lost.looked.is_some_and(|t| t.elapsed() < LOOK_EVERY) {
            return NextServer::Wait;
        }
        lost.looked = Some(std::time::Instant::now());
        if answers() {
            return NextServer::Connect;
        }
        match lost.next {
            NextFrom::Ending(pid) if rested => {
                // Ours from here, so that a failed start is tried again.
                lost.next = NextFrom::Us;
                NextServer::StartIfStopped(pid)
            }
            _ => NextServer::Wait,
        }
    }

    /// The next app server is up: open the saved seats again that ran in the
    /// lost one, a pause apart. It counts as an exit of each, so a seat that
    /// takes the app server down every time is given up in the end.
    fn restart_lost_seats(&mut self, apps: &[String], now: u64) {
        let scope = crate::seats::Scope::current();
        let seats = self.seats_for_watch();
        let mut pause = 0;
        // In the order they are saved in, like `tuiui start`.
        for seat in seats.seats.iter().filter(|s| scope.owns(s) && s.enabled && apps.contains(&s.name)) {
            let name = &seat.name;
            // Still there if only the connection was lost.
            if self.contents.iter().any(|(w, c)| matches!(c, WinContent::App(_)) && self.app_keys.get(w) == Some(name)) {
                continue;
            }
            let entry = self.seat_watch.entry_mut(name);
            entry.running = false;
            if entry.restart_at.is_some() {
                continue; // it had crashed just before
            }
            entry.restart_at = match entry.watch.note_exit(now) {
                crate::seatwatch::Decision::Restart(delay) => {
                    let at = now.saturating_add(delay).saturating_add(pause);
                    pause = pause.saturating_add(self.cfg.seat_stagger_secs);
                    crate::dbg_log(&format!("seatwatch: seat {name} ended with the app server; restart in {}s", at - now));
                    Some(at)
                }
                crate::seatwatch::Decision::GiveUp => {
                    crate::dbg_log(&format!("seatwatch: seat {name} ended too often; giving up"));
                    None
                }
            };
        }
        self.persist_seat_watch();
    }

    /// Use the replacement app server if it is up. Never waits.
    pub fn poll_replacement(&mut self) {
        if let Some(done) = self.wait_for_replacement(std::time::Duration::ZERO) {
            self.finish_replacement(done);
            self.open_waiting_launches();
        }
    }

    /// The result of the running replacement, if it arrives within `limit`.
    pub fn wait_for_replacement(&mut self, limit: std::time::Duration) -> Option<Replaced> {
        use std::sync::mpsc::RecvTimeoutError;
        let done = match self.replace_job.as_ref()?.recv_timeout(limit) {
            Err(RecvTimeoutError::Timeout) => return None,
            Err(RecvTimeoutError::Disconnected) => Replaced::Failed(std::io::Error::other("the worker stopped")),
            Ok(done) => done,
        };
        self.replace_job = None;
        Some(done)
    }

    fn finish_replacement(&mut self, done: Replaced) {
        self.changed = true;
        // The job may have taken longer than the backoff; start it from here.
        self.note_replace_request();
        match done {
            Replaced::Kept => {}
            Replaced::Failed(e) => {
                self.replace_owed = true;
                crate::dbg_log(&format!("daemon: no app server yet: {e}; trying again"));
            }
            Replaced::Off(why) => {
                self.replace_owed = true;
                if let Some(lost) = &mut self.lost {
                    lost.next = NextFrom::Others;
                }
                if let Some(why) = why {
                    self.tray.notify(0, why.to_string(), crate::poller::local_time());
                }
            }
            Replaced::Up(host) => {
                self.replace_owed = false;
                let lost = self.lost.take();
                let attempted = self.replace_attempted;
                self.set_apphost(host);
                self.clear_replace_state();
                if lost.is_some() {
                    // Not a replacement of an old build: that one is still due.
                    self.replace_attempted = attempted;
                }
                // The new server may STILL be another build (the service can run
                // a different binary): it is kept, and the log says so.
                crate::dbg_log(&match self.apphost_build_version().as_deref() {
                    Some(b) if b == crate::VERSION => "daemon: connected to the next app server, of the current build".to_string(),
                    Some(b) => format!("daemon: kept an app server of another build ({b}); Settings shows it is on the older version"),
                    None => "daemon: kept an app server that reports no build".to_string(),
                });
                let restored = self.restore_windows_from_host();
                if let Some(lost) = lost {
                    self.restart_lost_seats(&lost.apps, epoch_now());
                    let closed = lost.apps.len().saturating_sub(restored);
                    if closed > 0 {
                        // Not from the tray: its clock rests while no desktop is attached.
                        let time = crate::poller::local_time();
                        let apps = if closed == 1 { "1 app".to_string() } else { format!("{closed} apps") };
                        self.tray.notify(0, format!("App server ended, {apps} closed"), time);
                    }
                }
                self.check_apphost_compat();
            }
        }
    }

    /// The app server is being replaced: a launch belongs in the next one, and
    /// the old one would lose it.
    fn between_servers(&self) -> bool {
        self.replacement_running() || self.replacement_owed()
    }

    fn open_waiting_launches(&mut self) {
        if self.between_servers() {
            return;
        }
        for launch in self.launch_queue.take() {
            match launch {
                Waiting::App(l) => self.open_app(l),
                Waiting::Assistant { command, args, dir } => self.start_assistant(command, args, dir),
            }
        }
    }

    /// Drain finished thumbnails into the image store, then (re)assign them to the
    /// desktop and the open file manager. Called once per frame; cheap (no I/O).
    pub fn pump_thumbnails(&mut self) {
        for r in self.thumb_loader.drain() {
            let id = self.images.store_png(r.png, r.w, r.h);
            self.thumb_ids.insert(r.path, id);
            self.changed = true;
        }
        self.refresh_desktop_thumbnails();
        self.refresh_fm_thumbnails();
    }

    /// Drain app events captured by the PTY emulators: bell rings become dock/
    /// tray notifications (for unfocused or minimized windows), and OSC-52
    /// clipboard stores are forwarded to the host terminal. Called once per
    /// daemon tick; cheap (drains in-memory counters).
    pub fn pump_app_events(&mut self) {
        let focused = self.wm.focused();
        let minimized: std::collections::HashSet<WindowId> =
            self.wm.z_ordered().iter().filter(|w| w.minimized).map(|w| w.id).collect();
        let now = self.tray_state.read().map(|st| st.clock.time.clone()).unwrap_or_default();
        let wins: Vec<(WindowId, AppId, String)> = self
            .titles
            .iter()
            .filter_map(|(id, title)| match self.contents.get(id) {
                Some(WinContent::App(aid)) => Some((*id, *aid, title.clone())),
                _ => None,
            })
            .collect();
        self.input_refused.retain(|_, (_, at)| at.elapsed() < crate::inputnotice::SHOWN_FOR);
        for (id, aid, title) in wins {
            if let Some(outcome) = self.apphost.take_input_refused(aid) {
                let first = self.input_refused.insert(id, (outcome, std::time::Instant::now())).is_none();
                if first && (focused != Some(id) || minimized.contains(&id)) {
                    self.tray.notify(id.0, format!("{title}: input not delivered"), now.clone());
                }
            }
            let bells = self.apphost.take_bells(aid);
            if bells > 0 && (focused != Some(id) || minimized.contains(&id)) {
                crate::dbg_log(&format!("notify: '{title}' rang the bell x{bells}"));
                self.tray.notify(id.0, title.clone(), now.clone());
            }
            if let Some(text) = self.apphost.take_clipboard(aid) {
                crate::dbg_log(&format!("clipboard: forwarding {} bytes from '{title}' (OSC 52)", text.len()));
                self.pending_clipboard = Some(text);
            }
        }
    }

    /// Say over the app's bottom row that it did not get its input.
    fn draw_input_notice(&self, id: WindowId, content: &mut crate::buffer::CellBuffer, w: i32, h: i32) {
        if let Some((outcome, at)) = self.input_refused.get(&id) {
            if at.elapsed() < crate::inputnotice::SHOWN_FOR {
                crate::inputnotice::draw(content, w, h, *outcome);
            }
        }
    }

    /// Point the desktop at a specific directory and reload (integration tests).
    #[doc(hidden)]
    pub fn set_desktop_dir_for_test(&mut self, dir: std::path::PathBuf) {
        self.desktop = crate::desktop::DesktopIcons::new(dir);
        self.reload_desktop();
        // Re-baseline the mtime watch against the new folder so a stale mtime
        // from the previous desktop dir doesn't trigger a spurious reload.
        self.desktop_last_mtime = None;
        self.desktop_last_poll = std::time::Instant::now();
    }

    /// The number of currently-selected desktop icons (integration tests).
    #[doc(hidden)]
    pub fn desktop_selection_len_for_test(&self) -> usize {
        self.desktop.selection().len()
    }

    /// The screen tile rect of desktop icon `idx` (integration tests).
    #[doc(hidden)]
    pub fn desktop_icon_tile_for_test(&self, idx: usize) -> crate::geometry::Rect {
        self.desktop.tile_rect(self.desktop.icons()[idx].cell)
    }

    /// Begin the desktop new-folder overlay directly (integration tests).
    #[doc(hidden)]
    pub fn begin_desktop_new_folder_for_test(&mut self) {
        self.desktop.begin_new_folder();
    }

    /// Whether the desktop has a rename / new-folder overlay open (so the client
    /// forwards typed characters as desktop overlay input).
    pub fn desktop_editing(&self) -> bool {
        self.desktop.is_editing()
    }

    /// Whether a window rename is in progress (so the client forwards typed
    /// characters to the rename buffer rather than the focused app).
    pub fn renaming(&self) -> bool {
        self.rename.is_some()
    }

    /// The menubar power-button label: the machine's host name + a ▾ chevron
    /// (the short host name, domain stripped, capped so it can't crowd the bar).
    fn host_power_label() -> String {
        let host = sysinfo::System::host_name().unwrap_or_else(|| "tuiui".into());
        let short: String = host.split('.').next().unwrap_or(&host).chars().take(20).collect();
        let short = if short.is_empty() { "tuiui".to_string() } else { short };
        format!(" {short} \u{25be} ")
    }

    /// True when no non-minimized window's rect contains `p` (a click here falls
    /// through to the desktop).
    fn window_at_is_none(&self, p: Point) -> bool {
        !self.wm.z_ordered().iter().any(|w| !w.minimized && w.rect.contains(p))
    }

    /// Return the id of the topmost non-minimized window whose **titlebar row**
    /// contains `p`, provided `p` is NOT on a control button (min/max/close).
    /// Used by the double-click handler to start a rename.
    fn topmost_window_titlebar_at(&self, p: Point) -> Option<WindowId> {
        // z_ordered is bottom-to-top; last match is the topmost.
        self.wm
            .z_ordered()
            .iter()
            .filter(|w| {
                !w.minimized
                    && w.rect.y == p.y
                    && p.x >= w.rect.x
                    && p.x < w.rect.x + w.rect.w
                    && w.control_at(p).is_none()
            })
            .map(|w| w.id)
            .next_back()
    }

    /// The topmost non-minimized window whose **content area** contains `p`, with
    /// that content rect. `z_ordered` is bottom-to-top, so the last match is on top.
    fn topmost_window_content_at(&self, p: Point) -> Option<(WindowId, Rect)> {
        self.wm
            .z_ordered()
            .iter()
            .filter(|w| !w.minimized && w.content_rect().contains(p))
            .map(|w| (w.id, w.content_rect()))
            .next_back()
    }

    /// Fire any pending Updates-section action (Check / Install), from either
    /// the keyboard or the mouse path.
    fn drain_settings_action(&mut self) {
        match self.focused_settings_mut().and_then(|s| s.take_action()) {
            Some(crate::settings::SettingsAction::CheckUpdates) => {
                let branch = self.cfg.update_branch.clone();
                let msg = check_for_updates(&branch);
                crate::dbg_log(&format!(
                    "update: check (branch {branch}, running v{}) -> {msg}",
                    crate::VERSION
                ));
                if let Some(s) = self.focused_settings_mut() {
                    s.set_update_status(msg);
                }
            }
            Some(crate::settings::SettingsAction::RestartApphost) => {
                // It closes every app, so the dialog asks first.
                if self.host_app_count() > 0 {
                    self.open_compat_dialog();
                } else {
                    self.restart_apphost();
                }
            }
            Some(crate::settings::SettingsAction::InstallUpdate) => {
                // Remember to reopen Settings on the Updates screen after the
                // reload, so the user isn't dumped back on the bare desktop.
                write_reopen_hint(Ui_SETTINGS_UPDATES);
                let cmd = update_command(&self.cfg.update_branch);
                crate::dbg_log(&format!(
                    "update: install requested (branch {}, running v{}, exe {:?}); running in a window",
                    self.cfg.update_branch,
                    crate::VERSION,
                    std::env::current_exe().ok()
                ));
                self.launch("update tuiui".into(), "sh".into(), vec!["-lc".into(), cmd]);
            }
            None => {}
        }
    }

    /// Called by the daemon after connecting to the apphost: if the running app
    /// server predates this binary's minimum-compatible protocol AND owns live
    /// apps, raise the safety dialog instead of silently misbehaving — the user
    /// gets a chance to save and close work before restarting the app server.
    ///
    /// tsk-b7wpsh item 4: a busy app server of ANOTHER build is not replaced (its
    /// running apps must not be closed), so Settings must still show that the app
    /// server is on the older version. `apphost_outdated` is set for that case too
    /// (without the safety dialog: the protocol is compatible, the build is just
    /// stale), so the Settings "Restart app server" row appears.
    pub fn check_apphost_compat(&mut self) {
        let proto = self.apphost.proto_version();
        let min = crate::apphost::proto::MIN_COMPAT;
        if needs_apphost_restart(proto, min, self.host_app_count()) {
            crate::dbg_log(&format!(
                "compat: apphost proto {proto} < required {min} with {} app(s) - raising safety dialog",
                self.host_app_count()
            ));
            self.open_compat_dialog();
            self.set_apphost_outdated(true);
            return;
        }
        // tsk-b7wpsh review item 4: a remote app server that declares protocol
        // < 11 (a 0.3.0-era server reports no `build` and an old `proto`) must
        // still raise the Settings "older version" row. The old code only looked
        // at `Some(build)`, so a build-None server showed nothing. The in-process
        // host is unaffected: it reports the CURRENT proto via the trait default,
        // so `proto < REPLACE_IF_IDLE_PROTO` is never true for it.
        if proto < crate::apphost::proto::REPLACE_IF_IDLE_PROTO {
            crate::dbg_log(&format!(
                "compat: apphost proto {proto} < {} - Settings shows it is on the older version",
                crate::apphost::proto::REPLACE_IF_IDLE_PROTO
            ));
            self.set_apphost_outdated(true);
            return;
        }
        // Another build that was not replaced (busy, or too old to answer the
        // replace request): show it in Settings, no safety dialog. Only a host
        // that REPORTS a build counts: the in-process host (and test fakes) have
        // nothing to compare and report `None`, which is not "another build".
        if let Some(build) = self.apphost.build_version() {
            if build != crate::VERSION {
                crate::dbg_log(&format!(
                    "compat: apphost build {build} != this build {} - Settings shows it is on the older version",
                    crate::VERSION
                ));
                self.set_apphost_outdated(true);
            }
        }
    }

    /// Set the flag and the open Settings panel's copy of it together, so the
    /// "Restart app server" row never outlives its reason.
    fn set_apphost_outdated(&mut self, outdated: bool) {
        self.apphost_outdated = outdated;
        for c in self.contents.values_mut() {
            if let WinContent::Settings(panel) = c {
                panel.set_apphost_outdated(outdated);
            }
        }
    }

    /// tsk-b7wpsh item 4: swap the app server this session is backed by. The
    /// daemon calls this only after an idle old-build app server has exited and
    /// the current build is up (see `daemon::step_replacement`), so the
    /// session owns no apps at this moment and there is no per-app state to
    /// migrate: the window map, titles and per-app input clock are cleared, and
    /// the new host's roster repopulates them on the next
    /// `restore_windows_from_host` if anything is still listed.
    pub fn set_apphost(&mut self, apphost: Box<dyn AppHost>) {
        self.apphost = apphost;
        self.apphost.wake_on_change(&self.wakers);
        // It asked about the apps of the server that is gone.
        self.compat_dialog = false;
        // tsk-b7wpsh review 13436 item B: `set_apphost` is only ever called to
        // swap in a replacement after an old-build app server has exited, so a
        // swap means a replacement has been performed this daemon life. Record
        // it here so `apphost_replace_pending()` stops the replace loop when the
        // server that came up STILL reports another build (the service runs a
        // different binary): log it once (done by the pump), keep it, show the
        // Settings row, and do not ask again for the life of this daemon.
        self.replace_attempted = true;
        // tsk-b7wpsh review item 1: drop ONLY the app windows. The old
        // wholesale `contents.clear()` also removed the built-in panels
        // (Settings/Store/Files/Logs/Activity), but their wm windows stayed, so
        // the frame loop drew them as empty buffers. Collect the app windows
        // first (the host is already swapped, so `close`'s kill/remove target
        // the new host and no-op), close each through `wm.close` (which moves
        // focus to the next-highest window, so an open Settings stays focused),
        // then clear only the per-app state keyed by window.
        let app_windows: Vec<WindowId> = self
            .contents
            .iter()
            .filter(|(_, c)| matches!(c, WinContent::App(_)))
            .map(|(w, _)| *w)
            .collect();
        for id in app_windows {
            self.close(id, CloseCause::AppExited);
        }
        self.last_app_input.clear();
        self.app_image_ids.clear();
        self.set_apphost_outdated(false);
        // tsk-b7wpsh review item 9: the replacement app server counts app ids
        // from 1 again, so a seat's remembered `running_app` / `handled_app` can
        // match its NEW app by accident (the old server's id 2 vs the new
        // server's id 2). The seat watch only calls `note_start` when the id is
        // NEW, so a stale match would skip the start note and leave the restart
        // count reading the OLD start time. Clear both ids for every seat so the
        // first step against the new server is always a fresh start.
        for seat_entry in &mut self.seat_watch.entries {
            seat_entry.entry.running_app = None;
            seat_entry.entry.handled_app = None;
        }
        self.persist_seat_watch();
    }

    /// Mutable access to the app host (tsk-b7wpsh item 4: the daemon's deferred
    /// replace needs to ask the running app server to exit and check its build).
    pub fn apphost_mut(&mut self) -> &mut dyn AppHost {
        self.apphost.as_mut()
    }

    /// The build the current app server reports on its roster (tsk-b7wpsh review
    /// 13573 item 3: the pump logs whether the new server is the current build or
    /// still another build, so it needs to read the build without taking a
    /// mutable borrow of the host).
    pub fn apphost_build_version(&self) -> Option<String> {
        self.apphost.build_version()
    }

    /// Restart the app server (CLOSES every running app — only ever offered via
    /// the safety dialog / Settings row, after the user was warned): stop the
    /// apphost and reload the frontend; the fresh daemon spawns a new-binary
    /// apphost.
    fn restart_apphost(&mut self) {
        crate::dbg_log(&format!("stop: restart of the app server, confirmed on screen: all {} apps", self.host_app_count()));
        write_reopen_hint(Ui_SETTINGS_UPDATES);
        self.apphost.shutdown_host();
        self.compat_dialog = false;
        self.apphost_outdated = false;
        self.reload = true;
    }

    /// Ask whether the app server may restart, with "Keep apps" selected.
    fn open_compat_dialog(&mut self) {
        self.compat_dialog = true;
        self.compat_yes = false;
    }

    /// "Keep apps": the restart stays available in Settings > Updates.
    fn keep_apps(&mut self) {
        crate::dbg_log("compat: user chose to keep apps for now");
        self.compat_dialog = false;
    }

    /// Whether the post-update compat dialog is showing (modal).
    pub fn compat_dialog_open(&self) -> bool {
        self.compat_dialog
    }

    /// Render the dock context menu (empty when closed). Uses the same
    /// geometry fns as the hit-testing so they can never drift.
    fn render_dock_ctx(&self) -> Vec<crate::compositor::Layer> {
        let Some((_, ax)) = self.dock_ctx else { return Vec::new() };
        let t = crate::theme::current();
        let d = dock_ctx_rect(ax, self.w, self.h);
        let mut buf = crate::buffer::CellBuffer::new(d.w, d.h);
        buf.fill(crate::cell::Cell { ch: ' ', fg: t.text, bg: t.window_bg, attrs: Default::default() });
        let b = |ch: char| crate::cell::Cell { ch, fg: t.border, bg: t.window_bg, attrs: Default::default() };
        for x in 0..d.w {
            buf.set(x, 0, b('\u{2500}'));
            buf.set(x, d.h - 1, b('\u{2500}'));
        }
        for y in 0..d.h {
            buf.set(0, y, b('\u{2502}'));
            buf.set(d.w - 1, y, b('\u{2502}'));
        }
        buf.set(0, 0, b('\u{256D}'));
        buf.set(d.w - 1, 0, b('\u{256E}'));
        buf.set(0, d.h - 1, b('\u{2570}'));
        buf.set(d.w - 1, d.h - 1, b('\u{256F}'));
        for (i, label) in DOCK_CTX_ROWS.iter().enumerate() {
            let fg = if i == 2 { t.close_fg } else { t.text };
            buf.write_str(1, 1 + i as i32, &format!(" {label}"), fg, t.window_bg);
        }
        vec![crate::compositor::Layer { z: 5300, origin: Point::new(d.x, d.y), buf, opacity: 1.0, scissor: None }]
    }

    /// Render the post-update safety dialog (empty when closed).
    fn render_compat_dialog(&self) -> Vec<crate::compositor::Layer> {
        if !self.compat_dialog {
            return Vec::new();
        }
        let t = crate::theme::current();
        let d = compat_dialog_rect(self.w, self.h);
        let mut buf = crate::buffer::CellBuffer::new(d.w, d.h);
        buf.fill(crate::cell::Cell { ch: ' ', fg: t.text, bg: t.window_bg, attrs: Default::default() });
        for x in 0..d.w {
            buf.set(x, 0, crate::cell::Cell { ch: ' ', fg: t.title_fg, bg: t.title_focus, attrs: Default::default() });
        }
        buf.write_str(2, 0, " tuiui update ", t.title_fg, t.title_focus);
        let b = |ch: char| crate::cell::Cell { ch, fg: t.border, bg: t.window_bg, attrs: Default::default() };
        for y in 1..d.h {
            buf.set(0, y, b('\u{2502}'));
            buf.set(d.w - 1, y, b('\u{2502}'));
        }
        for x in 0..d.w {
            buf.set(x, d.h - 1, b('\u{2500}'));
        }
        buf.set(0, d.h - 1, b('\u{2570}'));
        buf.set(d.w - 1, d.h - 1, b('\u{256F}'));
        let n = self.host_app_count();
        buf.write_str(2, 2, "Restart the app server for this update?", t.text, t.window_bg);
        buf.write_str(2, 3, &format!("Your {n} running app(s) will CLOSE when it restarts."), t.close_fg, t.window_bg);
        buf.write_str(2, 5, "Save your work first, then restart - or keep apps", t.dim, t.window_bg);
        buf.write_str(2, 6, "running for now (restart later in Settings > Updates).", t.dim, t.window_bg);
        let (keep, restart) = compat_dialog_buttons(self.w, self.h);
        let keep_s = format!("{:^width$}", "Keep apps", width = keep.w as usize);
        let (keep_c, restart_c) =
            if self.compat_yes { ((t.text, t.active_bg), t.picked_button()) } else { (t.picked_button(), (t.close_fg, t.active_bg)) };
        buf.write_str(keep.x - d.x, keep.y - d.y, &keep_s, keep_c.0, keep_c.1);
        let restart_l = if restart.w < 20 { "Restart" } else { "Restart app server" };
        let restart_s = format!("{:^width$}", restart_l, width = restart.w as usize);
        buf.write_str(restart.x - d.x, restart.y - d.y, &restart_s, restart_c.0, restart_c.1);
        vec![crate::compositor::Layer { z: 6500, origin: Point::new(d.x, d.y), buf, opacity: 1.0, scissor: None }]
    }

    /// On startup (fresh or post-reload), honour a one-shot reopen hint left by
    /// the in-app updater so Settings comes back on the Updates screen.
    pub fn reopen_ui_from_hint(&mut self) {
        if take_reopen_hint() == Some(Ui_SETTINGS_UPDATES) {
            self.open_settings();
            if let Some(s) = self.focused_settings_mut() {
                s.show_updates_section();
            }
            self.sync_settings();
        }
    }

    /// Scroll the scrollback of the PTY app window under `p`. No-op when the
    /// pointer isn't over an app window (native widgets handle their own scroll).
    fn scroll_app_at(&mut self, p: Point, lines: i32) {
        if let Some((id, _)) = self.topmost_window_content_at(p) {
            if let Some(WinContent::App(aid)) = self.contents.get(&id) {
                let aid = *aid;
                self.apphost.scroll(aid, lines);
            }
        }
    }

    /// Keyboard scrollback (see `crate::scrollkeys`): returns true when the key
    /// scrolled the focused app's history instead of being typed into it.
    fn page_key_scroll(&mut self, aid: AppId, bytes: &[u8]) -> bool {
        let Some(key) = crate::scrollkeys::classify(bytes) else { return false };
        let alt = self.apphost.mouse_mode(aid).alt_screen;
        // The apphost's real, clamped offset (an old apphost reports 0).
        let back = self.apphost.scroll_offset(aid) > 0;
        let page = self.apphost_dims(aid).1;
        use crate::scrollkeys::ScrollAction;
        match crate::scrollkeys::decide(key, alt, back, self.cfg.page_keys_scroll, page) {
            None => false,
            Some(ScrollAction::Lines(n)) => {
                self.apphost.scroll(aid, n);
                true
            }
            Some(ScrollAction::Top) => {
                // The apphost clamps to the oldest line.
                self.apphost.scroll(aid, i32::MAX / 2);
                true
            }
            Some(ScrollAction::Bottom) => {
                self.apphost.scroll(aid, -(i32::MAX / 2));
                true
            }
        }
    }

    /// Persist the desktop's current icon positions to the config.
    fn persist_desktop_positions(&mut self) {
        self.cfg.desktop_positions = self.desktop.positions();
        let _ = self.cfg.save();
    }

    /// Open an image file in a new ImageView window.
    fn open_image(&mut self, path: String) {
        crate::dbg_log(&format!("open_image: {}", path));
        let expanded = expand_tilde(&path);
        // Bound the decode to a screen-sized image (assume an 8×16 px cell).
        let id = self.images.load(&expanded, (self.w.max(1) as u32) * 8, (self.h.max(1) as u32) * 16);
        let dims = id.and_then(|i| self.images.dimensions(i)).unwrap_or((0, 0));
        let w = 60.min((self.w - 4).max(20));
        let h = 24.min((self.h - 4).max(8));
        let rect = Rect::new((self.w - w) / 2, 2, w, h);
        let label = format!("image: {}", path.rsplit('/').next().unwrap_or(&path));
        let id_win = self.wm.add_window(label.clone(), rect);
        self.app_keys.insert(id_win, label.clone());
        self.contents.insert(id_win, WinContent::ImageView(crate::imageview::ImageView::new(path, id, dims)));
        self.titles.push((id_win, label));
    }

    /// Whether the working-directory picker overlay is open.
    pub fn dirpicker_open(&self) -> bool {
        self.dirpicker.is_some()
    }

    /// Whether `win`'s content rect is fully unobstructed by any higher window
    /// (used to decide if an image placement is visible).
    fn fully_unobstructed(&self, win: &crate::window::Window) -> bool {
        let cr = win.content_rect();
        !self.wm.z_ordered().iter().any(|o| {
            !o.minimized && o.z > win.z && o.rect.intersect(cr).is_some()
        })
    }

    /// PNG bytes for an image id currently held in the store (for the daemon's
    /// blob bookkeeping).
    pub fn image_png(&self, id: u64) -> Option<Vec<u8>> {
        self.images.png_bytes(id).map(|b| b.to_vec())
    }

    /// Load any not-yet-loaded PNGs that hosted apps have transmitted into the
    /// shared `ImageStore`, mapping each `(window, kitty_id)` to its store id.
    ///
    /// Called by the daemon once per frame, before [`build_frame`](Self::build_frame).
    /// `build_frame` itself is `&self` and only reads the resulting map, so the
    /// `&mut self` loading happens here.
    pub fn refresh_app_graphics(&mut self) {
        // First pass: collect the (window, kitty_id, png) we still need to load,
        // cloning the PNG bytes so the app's graphics lock is released before we
        // mutably borrow `self.images`.
        let mut needed: Vec<(WindowId, u32, Vec<u8>)> = Vec::new();
        for (id, content) in &self.contents {
            if let WinContent::App(aid) = content {
                for pl in self.apphost.placements(*aid) {
                    if self.app_image_ids.contains_key(&(*id, pl.image_id)) {
                        continue;
                    }
                    if let Some(png) = self.apphost.image_png(*aid, pl.image_id) {
                        needed.push((*id, pl.image_id, png));
                    }
                }
            }
        }
        // Second pass: load + record (no app graphics borrow held).
        let bound_w = (self.w.max(1) as u32) * 8;
        let bound_h = (self.h.max(1) as u32) * 16;
        for (win, kitty_id, png) in needed {
            if let Some(img) = self.images.load_bytes(&png, bound_w, bound_h) {
                self.app_image_ids.insert((win, kitty_id), img);
            }
        }
    }

    /// Push each app window's current geometry/state to the apphost as opaque
    /// `meta`, but only when it changed. Called once per frame by the daemon.
    /// For the in-process `LocalAppHost` this just updates a local map (cheap);
    /// for `RemoteAppHost` it sends `SetMeta` so a restarted frontend can restore.
    pub fn sync_app_meta(&mut self) {
        self.apphost.ask_for_lost_pictures();
        let mut updates: Vec<(AppId, WindowId, Vec<u8>)> = Vec::new();
        for w in self.wm.z_ordered() {
            if let Some(WinContent::App(aid)) = self.contents.get(&w.id) {
                let title = self
                    .titles
                    .iter()
                    .find(|(i, _)| *i == w.id)
                    .map(|(_, t)| t.clone())
                    .unwrap_or_default();
                let app_key = self.app_keys.get(&w.id).cloned().unwrap_or_default();
                let token = self.window_tokens.get(&w.id).cloned();
                let user_renamed = self.user_renamed.contains(&w.id);
                let maximized = w.state == crate::window::WindowState::Maximized;
                let answers_unmatched = self.auto_unmatched.get(&w.id).cloned().unwrap_or_default();
                let meta = WinMeta { rect: w.rect, title, z: w.z, minimized: w.minimized, app_key, user_renamed, maximized, answers_unmatched, token };
                let bytes = serde_json::to_vec(&meta).unwrap_or_default();
                if self.last_meta.get(&w.id) != Some(&bytes) {
                    updates.push((*aid, w.id, bytes));
                }
            }
        }
        for (aid, win, bytes) in updates {
            self.apphost.set_meta(aid, bytes.clone());
            self.last_meta.insert(win, bytes);
        }
    }

    /// Let app windows' labels follow their app's own terminal title (OSC 0/2):
    /// always for Claude Code (whose title is its session name), for every
    /// app when `follow_app_titles` is set, and never for a window the user
    /// explicitly renamed. Called once per frame by the daemon.
    pub fn sync_app_titles(&mut self) {
        let mut changes: Vec<(WindowId, String)> = Vec::new();
        for (id, content) in &self.contents {
            let WinContent::App(aid) = content else { continue };
            if self.user_renamed.contains(id) {
                continue;
            }
            let key = self.app_keys.get(id).map(String::as_str).unwrap_or("");
            let cmd = self.apphost.launch_cmd(*aid).map(|(c, _)| c).unwrap_or_default();
            let claude = crate::claude::is_claude_app(&cmd, key);
            if !claude && !self.cfg.follow_app_titles {
                continue;
            }
            let Some(title) = self.apphost.title(*aid) else { continue };
            let label = if claude {
                crate::claude::label_from_title(&title)
            } else {
                Some(title.trim().to_string()).filter(|t| !t.is_empty())
            };
            let Some(label) = label else { continue };
            let current = self.titles.iter().find(|(i, _)| i == id).map(|(_, t)| t.as_str());
            if current != Some(label.as_str()) {
                changes.push((*id, label));
            }
        }
        for (id, label) in changes {
            if let Some((_, t)) = self.titles.iter_mut().find(|(i, _)| *i == id) {
                *t = label.clone();
            }
            self.wm.rename_window(id, label);
        }
        self.pump_respawns();
        self.pump_claude_renames();
        self.pump_auto_answers();
    }

    /// Advance pending `--answer` rules (see [`crate::autoanswer::AnswerRule`]).
    ///
    /// Stepped from the frame loop (a client attached) and from the daemon's
    /// idle loop (an unattended launch), so an answer does not depend on
    /// anyone watching. A rule fires at most once; every rule ends at its
    /// timeout; any key or paste from the person to the app ends all of that
    /// app's rules at once. Rules that end without matching are kept in the
    /// window meta (`answers_unmatched`, shown by `tuiui ps --json`).
    pub fn pump_auto_answers(&mut self) {
        use crate::autoanswer::Step;
        let wins: Vec<WindowId> = self.auto_answers.keys().copied().collect();
        let now = std::time::Instant::now();
        for win in wins {
            let Some(WinContent::App(aid)) = self.contents.get(&win) else {
                // The window is gone: drop its rules and unmatched list.
                self.auto_answers.remove(&win);
                self.auto_unmatched.remove(&win);
                continue;
            };
            let aid = *aid;
            // `last_app_input` is only set by real client input (keys, paste,
            // mouse); a script's `tuiui send` goes straight to the apphost and
            // never lands here, so it does not count as the person typing.
            let person_typed = self.last_app_input.contains_key(&aid);
            let grid = self.apphost.snapshot(aid);
            // Restart race guard (tsk-cwqmjh review 13185 must-fix 2): the
            // reader thread can apply `Respawned` AND the new run's first frame
            // between `pump_respawns()` and this pump, so the snapshot above may
            // already show the NEW run while the old rule is still armed. Drain
            // the respawn flag HERE, after the snapshot: the reader applies
            // `Respawned` before that frame, so if the snapshot shows the new
            // run the flag is already set. On true, end this window's rules (as
            // `pump_respawns` does) and skip matching, so nothing is sent into
            // the new program.
            if self.apphost.take_respawned(aid) {
                self.handle_respawn(win, aid);
                continue;
            }
            // A scrolled-back view shows history, not the live program: the
            // rule never matches from it (and stays reset), so a person reading
            // backscroll cannot trigger an answer for a prompt they are not on.
            let scrolled = self.apphost.scroll_offset(aid) != 0;
            let Some(rules) = self.auto_answers.get_mut(&win) else { continue };
            let mut finished: Vec<String> = Vec::new();
            rules.retain_mut(|rule| {
                match rule.step(grid.as_ref(), now, person_typed, scrolled) {
                    Step::Wait => true,
                    Step::Send(bytes) => {
                        crate::dbg_log(&format!("autoanswer: answering a question in window {win:?}"));
                        self.apphost.input(aid, &bytes);
                        false
                    }
                    Step::Finished => {
                        if rule.fired() {
                            false
                        } else {
                            let text = rule.text().to_string();
                            let why = if person_typed { "cancelled" } else { "expired" };
                            crate::dbg_log(&format!("autoanswer: a rule for window {win:?} {why}"));
                            finished.push(text);
                            false
                        }
                    }
                }
            });
            if rules.is_empty() {
                self.auto_answers.remove(&win);
            }
            if !finished.is_empty() {
                self.auto_unmatched.entry(win).or_default().extend(finished);
            }
        }
    }

    /// End the pending `--answer` rules and note a new seat start for any window
    /// whose app's child was replaced in place (`respawn` / `tuiui restart`)
    /// since the last pump (tsk-cwqmjh item 1). A respawn keeps the SAME
    /// `AppId`, so neither the seat watch's new-app-id branch nor `reap_dead`
    /// notices the run changed; without this a rule armed for the old run could
    /// fire into the new one. For each such window: the unfired rules move to
    /// `answers_unmatched` (they belong to the run that is gone, listed like a
    /// cancel or expiry so `tuiui ps` reports them) and, if the window stands for
    /// an enabled owned seat, the seat watch notes a new start (clearing a give-up
    /// and a pending restart, exactly as a fresh launch would). Called from the
    /// daemon's frame loop and the client loop, BEFORE `pump_auto_answers`, so a
    /// respawn that lands between two answer pumps still ends the rules before
    /// the next step can match text from the new run.
    pub fn pump_respawns(&mut self) {
        // Windows whose app respawned: drain the host's per-app flag first.
        let respawned: Vec<(WindowId, crate::apphost::AppId)> = self
            .contents
            .iter()
            .filter_map(|(w, c)| matches!(c, WinContent::App(_)).then_some((*w, c)))
            .filter_map(|(w, c)| match c {
                WinContent::App(a) => Some((w, *a)),
                _ => None,
            })
            .filter(|(_, aid)| self.apphost.take_respawned(*aid))
            .collect();
        for (win, aid) in respawned {
            self.handle_respawn(win, aid);
        }
    }

    /// End one window's pending `--answer` rules into `answers_unmatched` and
    /// note a new seat start when the window stands for an enabled owned seat.
    /// Shared by [`Self::pump_respawns`] (the periodic drain) and
    /// [`Self::pump_auto_answers`] (the race guard: the reader can apply
    /// `Respawned` + the new run's first frame between the two pumps, so the
    /// answer pump re-checks the flag AFTER its snapshot and ends the rules
    /// before it can read the new run's screen; tsk-cwqmjh review 13185).
    fn handle_respawn(&mut self, win: WindowId, aid: crate::apphost::AppId) {
        let now = epoch_now();
        // End the window's pending rules into answers_unmatched.
        if let Some(rules) = self.auto_answers.remove(&win) {
            let texts: Vec<String> = rules.iter().filter(|r| !r.fired()).map(|r| r.text().to_string()).collect();
            if !texts.is_empty() {
                crate::dbg_log(&format!("autoanswer: respawn ended {} pending rule(s) for window {win:?}", texts.len()));
                self.auto_unmatched.entry(win).or_default().extend(texts);
            }
        }
        // Note a new start if the window stands for an enabled owned seat.
        let seat_name = self.app_keys.get(&win).cloned();
        if let Some(name) = seat_name {
            let seats = self.seats_for_watch();
            let scope = crate::seats::Scope::current();
            if seats.seats.iter().any(|s| s.name == name && s.enabled && scope.owns(s)) {
                let entry = self.seat_watch.entry_mut(&name);
                entry.watch.note_start(now);
                entry.clear_restart();
                entry.running = true;
                entry.running_app = Some(aid.0);
                entry.handled_app = None;
                self.persist_seat_watch();
            }
        }
    }

    /// Advance pending Claude `/rename`s (see [`crate::claude::PendingRename`]).
    fn pump_claude_renames(&mut self) {
        use crate::claude::RenameStep;
        let wins: Vec<WindowId> = self.claude_renames.keys().copied().collect();
        for win in wins {
            let Some(WinContent::App(aid)) = self.contents.get(&win) else {
                self.claude_renames.remove(&win);
                continue;
            };
            let aid = *aid;
            let grid = self.apphost.snapshot(aid);
            let since = self
                .last_app_input
                .get(&aid)
                .map(|t| t.elapsed())
                .unwrap_or(std::time::Duration::from_secs(3600));
            let Some(p) = self.claude_renames.get_mut(&win) else { continue };
            match p.step(grid.as_ref(), since) {
                RenameStep::Wait => {}
                RenameStep::Type(bytes) => self.apphost.input(aid, &bytes),
                RenameStep::Finish(bytes) => {
                    self.apphost.input(aid, &bytes);
                    self.claude_renames.remove(&win);
                }
                RenameStep::Abandon => {
                    self.claude_renames.remove(&win);
                }
            }
        }
    }

    /// Whether the user explicitly renamed window `id` (tests).
    #[doc(hidden)]
    pub fn user_renamed_for_test(&self, id: WindowId) -> bool {
        self.user_renamed.contains(&id)
    }

    /// Number of entries in the last-meta cache (for tests).
    #[doc(hidden)]
    pub fn app_meta_count_for_test(&self) -> usize {
        self.last_meta.len()
    }

    /// Whether Settings would show the "app server is on the older version" row
    /// (for tests; tsk-b7wpsh review item 4).
    #[doc(hidden)]
    pub fn apphost_outdated_for_test(&self) -> bool {
        self.apphost_outdated
    }

    /// The `--answer` rules still pending for a window (for tests).
    #[doc(hidden)]
    pub fn auto_answers_for_test(&self, id: WindowId) -> usize {
        self.auto_answers.get(&id).map_or(0, Vec::len)
    }

    /// The seat watch's decision state for `name` (for tests): the pending
    /// restart and the exit count. `None` when the seat has no watch entry.
    #[doc(hidden)]
    pub fn seat_watch_for_test(&self, name: &str) -> Option<(Option<u64>, usize)> {
        self.seat_watch.entry(name).map(|e| (e.restart_at, e.watch.exit_count()))
    }

    /// Whether the watch believes `name` is running (for tests).
    #[doc(hidden)]
    pub fn seat_watch_running_for_test(&self, name: &str) -> bool {
        self.seat_watch.entry(name).is_some_and(|e| e.running)
    }

    /// Seed the seat watch's exit history for `name` (for tests), so a test can
    /// build up prior crashes before a healthy run and a crash.
    #[doc(hidden)]
    pub fn seed_seat_watch_exits_for_test(&mut self, name: &str, exits: &[u64]) {
        self.seat_watch.entry_mut(name).watch.seed_exits_for_test(exits);
    }

    /// Drive the seat watch with the seats and the app window the test supplies
    /// (for tests). `now` is the injected clock.
    #[doc(hidden)]
    pub fn step_seat_watch_for_test(&mut self, seats: crate::seats::Seats, now: u64) {
        self.seat_source_override = Some(seats);
        self.step_seat_watch_at(now);
        self.seat_source_override = None;
    }

    /// The `--answer` rules of a window that ended without matching (for
    /// tests; the same list `tuiui ps --json` reports as `answers_unmatched`).
    #[doc(hidden)]
    pub fn auto_unmatched_for_test(&self, id: WindowId) -> &[String] {
        self.auto_unmatched.get(&id).map_or(&[], Vec::as_slice)
    }

    /// Inject a placement + image directly into the most-recently-launched app's
    /// graphics state, then refresh the image map so a subsequent `build_frame`
    /// emits it (integration tests).
    #[doc(hidden)]
    pub fn inject_app_graphics_for_test(&mut self, png: &[u8]) {
        let app_id = self
            .titles
            .iter()
            .rev()
            .map(|(id, _)| *id)
            .find_map(|id| match self.contents.get(&id) {
                Some(WinContent::App(aid)) => Some(*aid),
                _ => None,
            });
        if let Some(aid) = app_id {
            self.apphost.inject_test_image(aid, png);
        }
        self.refresh_app_graphics();
    }

    /// Rebuild a window for every app the apphost already owns (after a frontend
    /// reload or crash). Returns the number of windows restored. Apps with no
    /// stored `meta` are skipped (they will still be reaped/closed normally if
    /// the user never had a window for them).
    pub fn restore_windows_from_host(&mut self) -> usize {
        // Snapshot ids first so we don't borrow the host across mutations.
        let ids: Vec<AppId> = self.apphost.list();
        let mut restored = 0;
        for aid in ids {
            // Skip if we already have a window bound to this app.
            if self.contents.values().any(|c| matches!(c, WinContent::App(a) if *a == aid)) {
                continue;
            }
            let Some(bytes) = self.apphost.meta(aid) else { continue };
            let Ok(meta) = serde_json::from_slice::<WinMeta>(&bytes) else { continue };
            let id = self.wm.add_window(meta.title.clone(), meta.rect);
            if meta.maximized {
                self.wm.maximize_toggle(id);
            }
            if meta.minimized {
                self.wm.minimize(id);
            }
            // Use stored app_key, falling back to title for old meta blobs.
            let key = if meta.app_key.is_empty() { meta.title.clone() } else { meta.app_key.clone() };
            self.app_keys.insert(id, key);
            if meta.user_renamed {
                self.user_renamed.insert(id);
            }
            if let Some(t) = meta.token.clone() {
                self.window_tokens.insert(id, t);
            }
            self.contents.insert(id, WinContent::App(aid));
            self.titles.push((id, meta.title));
            self.last_meta.insert(id, bytes);
            // The unmatched-answer list is part of the app's persisted state:
            // restore it so the next sync_app_meta does not wipe what
            // `tuiui ps --json` reported (tsk-4v3kbc item 6).
            if !meta.answers_unmatched.is_empty() {
                self.auto_unmatched.insert(id, meta.answers_unmatched);
            }
            restored += 1;
        }
        if restored > 0 {
            self.auto_tile_if_enabled();
        }
        restored
    }

    /// Drop all window bookkeeping while leaving the apphost's apps alive — used
    /// to simulate a fresh frontend in restore tests.
    #[doc(hidden)]
    pub fn forget_windows_for_test(&mut self) {
        let ids: Vec<WindowId> = self.contents.keys().copied().collect();
        for id in ids {
            self.wm.close(id);
        }
        self.contents.clear();
        self.titles.clear();
        self.app_keys.clear();
        self.window_tokens.clear();
        self.last_meta.clear();
    }

    /// Whether the picker's new-folder name input is active.
    pub fn dirpicker_creating(&self) -> bool {
        self.dirpicker.as_ref().map(|d| d.is_creating()).unwrap_or(false)
    }

    /// Whether the keyboard-shortcut help overlay is showing.
    pub fn help_open(&self) -> bool {
        self.help_open
    }

    /// Whether the full-screen "simple" view mode is active.
    pub fn simple_mode(&self) -> bool { self.simple }

    /// The work-area rect a full-screen app fills in simple mode (between the
    /// top menubar row and the bottom dock row).
    fn simple_content_rect(&self) -> crate::geometry::Rect {
        crate::geometry::Rect::new(0, 1, self.w.max(1), (self.h - 2).max(1))
    }

    /// Toggle between desktop and simple view. Resizes the focused app so it
    /// fills the screen (entering simple) or returns to its window size (leaving).
    pub fn toggle_simple(&mut self) {
        self.simple = !self.simple;
        // Re-sync every app window: in simple mode only the focused one becomes
        // full-screen (handled by sync_app_size); the rest go to their window size.
        let ids: Vec<WindowId> = self.contents.keys().copied().collect();
        for id in ids {
            self.sync_app_size(id);
        }
    }

    /// The current tray segments, laid out from the live snapshot.
    fn tray_segments_now(&self) -> Vec<crate::tray::Segment> {
        let st = self.tray_state.read().unwrap();
        crate::tray::tray_segments(&st, self.w, self.power_label.chars().count() as i32, self.tray.notif_count())
    }

    /// Apply a tray control intent: optimistically update the cached snapshot so
    /// the UI responds immediately, then run the (timeout-guarded) backend call.
    fn apply_intent(&mut self, intent: crate::system::ControlIntent) {
        use crate::system::ControlIntent as I;
        // Calendar navigation and notifications are session/tray UI state, not
        // OS controls.
        match intent {
            I::CalendarPrev => return self.tray.calendar_step(-1),
            I::CalendarNext => return self.tray.calendar_step(1),
            I::NotifFocus(raw) => {
                let id = WindowId(raw);
                self.tray.clear_notifs_for(raw);
                self.tray.close();
                if self.contents.contains_key(&id) {
                    self.wm.unminimize(id);
                    if self.simple { self.sync_app_size(id); }
                }
                return;
            }
            I::NotifClear => {
                self.tray.clear_notifs();
                self.tray.close();
                return;
            }
            _ => {}
        }
        if let Ok(mut s) = self.tray_state.write() {
            match &intent {
                I::VolumeUp => s.volume.level = s.volume.level.saturating_add(5).min(100),
                I::VolumeDown => s.volume.level = s.volume.level.saturating_sub(5),
                I::VolumeSet(l) => s.volume.level = (*l).min(100),
                I::ToggleMute => s.volume.muted = !s.volume.muted,
                I::WifiSetEnabled(on) => { if let Some(w) = s.wifi.as_mut() { w.enabled = *on; } }
                I::BtSetEnabled(on) => s.bluetooth.enabled = *on,
                _ => {}
            }
        }
        self.backend.apply(&intent);
    }

    /// Attach the daemon's shared system snapshot (written by the `SystemPoller`)
    /// so the menubar tray reflects live host state.
    pub fn attach_tray_state(
        &mut self,
        state: std::sync::Arc<std::sync::RwLock<crate::system::SystemState>>,
    ) {
        self.tray_state = state;
    }

    /// Wake these threads when something for this session happens on another one:
    /// an app shows something, a thumbnail or the next app server is ready.
    pub fn wake_on_change(&mut self, wakers: crate::apphost::wake::Wakers) {
        self.apphost.wake_on_change(&wakers);
        self.thumb_loader.wake_on_finish(&wakers);
        self.wakers = wakers;
    }

    /// Whether an app or the tray changed since the last call. Ask before
    /// draining the app events of a tick: what arrives after this answer counts
    /// for the next one.
    pub fn sources_changed(&mut self) -> bool {
        let host = self.apphost.change_count();
        let mut changed = host.is_none() || host != self.seen_host;
        self.seen_host = host;
        if let Ok(tray) = self.tray_state.read() {
            if *tray != self.seen_tray {
                self.seen_tray = tray.clone();
                changed = true;
            }
        }
        changed
    }

    /// Whether the session itself changed since the last call.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// `tuiui kill`, with the note that somebody confirmed it.
    pub fn stop_confirmed(&mut self) {
        self.shutdown = true;
    }

    /// Whether `tuiui kill` requested a full daemon shutdown.
    pub fn shutdown_requested(&self) -> bool { self.shutdown }

    /// Whether a frontend-only reload was requested (apps stay alive).
    pub fn reload_requested(&self) -> bool { self.reload }

    #[doc(hidden)]
    pub fn close_log_for_test(&self) -> &[String] {
        &self.close_log
    }

    /// Centre of confirm-dialog button `i` (0 Detach, 1 Kill, 2 Cancel).
    #[doc(hidden)]
    pub fn confirm_close_button_for_test(&self, i: usize) -> Point {
        self.confirm_close.button_center_for_test(i, self.w, self.h)
    }

    #[doc(hidden)]
    pub fn minimized_count_for_test(&self) -> usize {
        self.wm.z_ordered().iter().filter(|w| w.minimized).count()
    }

    /// Number of apps the host currently owns (regardless of whether the
    /// frontend has a window for each). The daemon uses this to decide whether
    /// this is a fresh start (auto-launch configured apps) or a reload/recovery
    /// against an apphost that already has apps (restore, don't re-launch).
    pub fn host_app_count(&self) -> usize {
        self.apphost.list().len()
    }

    /// Whether every app window has its grid available yet. After a reload the
    /// daemon waits on this so the first painted frame already shows app content
    /// (the apphost streams frames asynchronously into the host cache, so a
    /// freshly-restored window is briefly blank until its first frame lands).
    /// `true` when there are no app windows.
    pub fn app_windows_ready(&self) -> bool {
        self.contents.values().all(|c| match c {
            WinContent::App(aid) => self.apphost.snapshot(*aid).is_some(),
            _ => true,
        })
    }

    /// Clear the detach (quit) flag — called by the daemon after a client detaches
    /// so the next client doesn't immediately detach again.
    pub fn clear_quit(&mut self) {
        self.quit = false;
        self.detach_reason = None;
        self.switch_to = None;
    }

    /// The pending system switch, if the user picked one in the Systems menu.
    /// Shipped to the client in the frame that also carries the detach flag.
    pub fn switch_spec(&self) -> Option<crate::systems::SwitchSpec> {
        self.switch_to.clone()
    }

    /// Whether the power menu's Add Remote form is open (the client forwards
    /// typed characters / field navigation to it).
    pub fn power_form_editing(&self) -> bool {
        self.power_menu.form_open()
    }

    /// Keep whether a saved system is always connected to with ssh.
    /// Two of them can have the same name.
    fn set_ssh_only(&mut self, (name, host, port): (&str, &str, Option<u16>), ssh_only: bool) {
        match crate::systems::set_ssh_only(&mut self.systems, (name, host, port), ssh_only, crate::systems::save) {
            None => {}
            Some(Ok(())) => crate::dbg_log(&format!("systems: '{name}' ({host}) ssh_only={ssh_only}")),
            Some(Err(e)) => crate::dbg_log(&format!("systems: '{name}' ({host}) ssh_only={ssh_only}, save failed: {e}")),
        }
    }

    /// Carry out a confirmed power-menu outcome (button click or form submit).
    fn apply_power_outcome(&mut self, outcome: PowerOutcome) {
        match outcome {
            PowerOutcome::Detach => self.quit = true,
            PowerOutcome::Reload => self.reload = true,
            PowerOutcome::Shutdown => {
                crate::dbg_log(&format!("stop: the desktop's Shut Down dialog, confirmed on screen: the app server and {} apps", self.apphost.list().len()));
                self.shutdown = true;
            }
            PowerOutcome::SshOnly { name, host, port, ssh_only } => self.set_ssh_only((&name, &host, port), ssh_only),
            PowerOutcome::Switch(spec) => {
                crate::dbg_log(&format!("systems: switch to '{}' ({})", spec.name, spec.host));
                self.switch_to = Some(spec);
                self.quit = true; // detach locally; apps keep running
            }
            PowerOutcome::AddAndConnect { system, password } => {
                let mut spec = crate::systems::SwitchSpec::connect(&system);
                spec.setup = true;
                spec.password = password; // setup-only; never persisted
                crate::dbg_log(&format!(
                    "systems: add '{}' ({}) theme={:?} → saving + first-time setup",
                    system.name, system.host, system.theme
                ));
                self.systems.retain(|s| s.name != system.name);
                self.systems.push(system);
                if let Err(e) = crate::systems::save(&self.systems) {
                    crate::dbg_log(&format!("systems: save failed: {e}"));
                }
                self.switch_to = Some(spec);
                self.quit = true;
            }
            PowerOutcome::Forget { name, revoke } => {
                crate::dbg_log(&format!("systems: forget '{name}' (revoke={})", revoke.is_some()));
                self.systems.retain(|s| s.name != name);
                if let Err(e) = crate::systems::save(&self.systems) {
                    crate::dbg_log(&format!("systems: save failed: {e}"));
                }
                // Optionally strip our key from the remote — best-effort, on a
                // background thread so an unreachable host can't stall the UI.
                if let Some(sys) = revoke {
                    Self::revoke_remote_key(sys);
                }
            }
        }
    }

    /// Strip this machine's SSH key from a forgotten system's remote
    /// `authorized_keys` (the inverse of the key copy that adding it performed).
    /// Runs on a detached thread: ssh can take seconds or hang on an unreachable
    /// host, and the render loop must never wait on the network. Best-effort —
    /// every outcome is logged for the in-app Logs viewer, nothing is surfaced.
    fn revoke_remote_key(sys: crate::systems::RemoteSystem) {
        std::thread::spawn(move || {
            crate::dbg_log(&format!("systems: revoking key on '{}' ({})", sys.name, sys.host));
            let script = crate::systems::revoke_script(&sys.host, sys.port);
            match crate::system::run_capped("sh", &["-c", &script], 15) {
                Some(out) => {
                    let tail = out.trim();
                    crate::dbg_log(&format!(
                        "systems: revoke on '{}' done{}",
                        sys.name,
                        if tail.is_empty() { String::new() } else { format!(" — {tail}") }
                    ));
                }
                None => crate::dbg_log(&format!(
                    "systems: revoke on '{}' did not complete (host unreachable, auth refused, \
or a remote-side error — its authorized_keys was left untouched)",
                    sys.name
                )),
            }
        });
    }

    /// Build the launcher's app list: the configured apps (with categories filled
    /// in from the catalog where missing), plus any known TUIs detected on `$PATH`
    /// that aren't already listed.
    fn build_launcher_apps(cfg: &Config, systems: &[crate::systems::RemoteSystem]) -> Vec<AppEntry> {
        // Pinned tuiui actions first (open the store / settings windows).
        let mut apps = vec![
            AppEntry { name: "Store".into(), command: "@store".into(), args: vec![], category: Some("tuiui".into()), requires_cwd: None, cwd: None, cli: None, warn: None },
            AppEntry { name: "Settings".into(), command: "@settings".into(), args: vec![], category: Some("tuiui".into()), requires_cwd: None, cwd: None, cli: None, warn: None },
            AppEntry { name: "Files".into(), command: "@files".into(), args: vec![], category: Some("tuiui".into()), requires_cwd: None, cwd: None, cli: None, warn: None },
            AppEntry { name: "Logs".into(), command: "@logs".into(), args: vec![], category: Some("tuiui".into()), requires_cwd: None, cwd: None, cli: None, warn: None },
            AppEntry { name: "Activity".into(), command: "@activity".into(), args: vec![], category: Some("tuiui".into()), requires_cwd: None, cwd: None, cli: None, warn: None },
        ];
        // One remote file browser per saved system (Systems category).
        for sys in systems {
            apps.push(AppEntry {
                name: format!("Files on {}", sys.name),
                command: "@rfiles".into(),
                args: vec![sys.name.clone()],
                category: Some("Systems".into()),
                requires_cwd: None,
                cwd: None,
                cli: None,
                warn: None,
            });
        }
        apps.extend(cfg.launcher_apps());
        for a in &mut apps {
            if a.category.is_none() {
                a.category = crate::catalog::category_for(&a.name)
                    .or_else(|| crate::catalog::category_for(&a.command));
            }
            // Backfill the cwd-prompt flag from the catalog (by name, then binary)
            // when a config entry doesn't set it explicitly, so a known cwd-app
            // gets its working-directory picker without the user remembering the flag.
            if a.requires_cwd.is_none() {
                a.requires_cwd = crate::catalog::requires_cwd_for(&a.name)
                    .or_else(|| crate::catalog::requires_cwd_for(&a.command));
            }
            // Backfill the CLI flag from the catalog the same way, so a config
            // entry that just names a known CLI tool still gets the badge and
            // the `sh -lc` launch wrapper without repeating the flag by hand.
            if a.cli.is_none() {
                a.cli = Some(
                    crate::catalog::is_cli(&a.name) || crate::catalog::is_cli(&a.command),
                );
            }
        }
        for detected in crate::catalog::detect_installed() {
            if !apps.iter().any(|a| a.name.eq_ignore_ascii_case(&detected.name)) {
                apps.push(detected);
            }
        }
        apps
    }

    /// Re-scan `$PATH` and rebuild the launcher's app list when it is about to
    /// open, so a newly-installed app appears without a daemon restart.
    fn refresh_launcher_if_closed(&mut self) {
        if !self.launcher.is_open() {
            crate::catalog::refresh_installed();
            self.launcher.set_items(Self::build_launcher_apps(&self.cfg, &self.systems));
        }
    }

    /// Whether the launcher (menu or Spotlight) is currently open.
    pub fn launcher_open(&self) -> bool {
        self.launcher.is_open()
    }

    /// Whether the launcher is open (integration tests).
    #[doc(hidden)]
    pub fn launcher_open_for_test(&self) -> bool {
        self.launcher.is_open()
    }

    /// Whether the Spotlight overlay specifically is open (the loop routes typed
    /// characters to the query only in this mode).
    pub fn spotlight_open(&self) -> bool {
        self.launcher.mode() == Some(crate::launcher::LauncherMode::Spotlight)
    }

    /// Whether the user has requested quit (Exit from the power menu).
    /// The render loop polls this each tick and exits when it returns `true`.
    pub fn quit_requested(&self) -> bool { self.quit }

    /// Why the client is being detached: `Some("takeover")` for a takeover,
    /// `None` for a normal user detach.
    pub fn detach_reason(&self) -> Option<String> {
        self.detach_reason.clone()
    }

    /// The attached client's capabilities (proto, client name, touch screen,
    /// kitty graphics). Returns `Default` when no client has attached yet.
    pub fn client_caps(&self) -> &ClientCapsInfo {
        &self.client_caps
    }

    /// Whether the top-right power menu (dropdown or confirm dialog) is open.
    pub fn power_menu_open(&self) -> bool { self.power_menu.is_open() }

    /// Whether the confirm-close dialog is showing (the client routes Enter/Esc
    /// and y/n to it while open).
    pub fn confirm_close_open(&self) -> bool { self.confirm_close.is_open() }

    /// Whether the launch-warning dialog is showing (the client routes
    /// Enter/Esc and y/n to it while open).
    pub fn launch_warn_open(&self) -> bool { self.launch_warn.is_open() }

    /// Return the number of live windows (app instances spawned successfully).
    pub fn window_count(&self) -> usize { self.contents.len() }

    /// Return the currently focused [`WindowId`], if any.
    pub fn focused(&self) -> Option<WindowId> { self.wm.focused() }

    /// Test helper: the (cols, rows) of every hosted app's terminal grid.
    #[doc(hidden)]
    pub fn app_sizes_for_test(&self) -> Vec<(i32, i32)> {
        let ids = self.apphost.list();
        ids.iter()
            .filter_map(|id| self.apphost.snapshot(*id))
            .map(|b| (b.width(), b.height()))
            .collect()
    }

    /// Test helper: the focused window's outer rect (titlebar + borders).
    #[doc(hidden)]
    pub fn focused_window_rect_for_test(&self) -> Option<crate::geometry::Rect> {
        self.wm.focused().and_then(|id| self.wm.get(id)).map(|w| w.rect)
    }

    /// Return the screen-space hit regions for every dock pill.
    ///
    /// Each tuple is `(pill_index, Rect)` where the rect is a 1-row slice on the
    /// bottom screen row.  Used by callers that need to detect dock clicks
    /// without going through the full mouse-routing path.
    pub fn dock_regions(&self) -> Vec<(usize, Rect)> {
        let items = self.dock_items();
        dock_hit_regions(self.w, self.h, &items)
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    /// Build the current list of dock pills, grouping windows by app_key.
    fn dock_items(&self) -> Vec<DockItem> {
        let focused = self.wm.focused();
        let mut order: Vec<String> = Vec::new();
        let mut groups: std::collections::HashMap<String, Vec<WindowId>> = std::collections::HashMap::new();
        for (id, _) in &self.titles {
            let key = self.app_keys.get(id).cloned().unwrap_or_else(|| {
                self.titles.iter().find(|(i, _)| i == id).map(|(_, t)| t.clone()).unwrap_or_default()
            });
            if !groups.contains_key(&key) { order.push(key.clone()); }
            groups.entry(key).or_default().push(*id);
        }
        order.into_iter().map(|key| {
            let wins = groups.remove(&key).unwrap_or_default();
            let badge = crate::badge::badge_for(&key, &self.cfg.dock_badges);
            let is_focused = wins.iter().any(|w| Some(*w) == focused);
            let attention = wins.iter().any(|w| self.tray.has_notif_for(w.0));
            if wins.len() == 1 {
                let id = wins[0];
                let label = self.titles.iter().find(|(i, _)| *i == id).map(|(_, t)| t.clone()).unwrap_or_else(|| key.clone());
                DockItem { kind: DockKind::Single(id), label, count: 1, badge_letter: badge.letter, badge_color: badge.color, focused: is_focused, attention }
            } else {
                let count = wins.len();
                DockItem { kind: DockKind::Group(key.clone(), wins), label: key, count, badge_letter: badge.letter, badge_color: badge.color, focused: is_focused, attention }
            }
        }).collect()
    }

    /// Test helper: number of dock pills (after grouping).
    #[doc(hidden)]
    pub fn dock_pill_count_for_test(&self) -> usize {
        self.dock_items().len()
    }

    /// Test helper: the full dock-item list (after grouping).
    #[doc(hidden)]
    pub fn dock_items_for_test(&self) -> Vec<DockItem> {
        self.dock_items()
    }

    /// Test helper: the focused window's current dock/title label.
    #[doc(hidden)]
    pub fn focused_label_for_test(&self) -> String {
        self.wm
            .focused()
            .and_then(|id| self.titles.iter().find(|(i, _)| *i == id))
            .map(|(_, t)| t.clone())
            .unwrap_or_default()
    }

    /// Test hook: has the focused app enabled bracketed paste (DECSET 2004)?
    #[doc(hidden)]
    pub fn focused_app_bracketed_paste_for_test(&self) -> bool {
        let Some(id) = self.wm.focused() else { return false };
        match self.contents.get(&id) {
            Some(WinContent::App(aid)) => self.apphost.bracketed_paste(*aid),
            _ => false,
        }
    }

    /// Test helper: the focused window's actual spawned command + args, as
    /// recorded by the (in-process) apphost — lets launch tests assert on the
    /// real `sh -lc …` wrapper rewrite for CLI-flagged apps.
    #[doc(hidden)]
    pub fn focused_app_launch_cmd_for_test(&self) -> Option<(String, Vec<String>)> {
        let id = self.wm.focused()?;
        match self.contents.get(&id)? {
            WinContent::App(aid) => Some(self.apphost_launch_cmd(*aid)),
            _ => None,
        }
    }

    /// Collect the rows for the open dock-group popup (badge, label per window).
    fn dock_popup_rows(&self) -> Vec<(WindowId, char, crate::cell::Rgba, String)> {
        let Some(ref key) = self.dock_popup else { return Vec::new() };
        let focused = self.wm.focused();
        let badge = crate::badge::badge_for(key, &self.cfg.dock_badges);
        self.titles
            .iter()
            .filter(|(id, _)| self.app_keys.get(id).map(|k| k == key).unwrap_or(false))
            .map(|(id, label)| {
                let _ = focused;
                (*id, badge.letter, badge.color, label.clone())
            })
            .collect()
    }

    /// Compute the popup position and call `render_dock_popup`, returning layers
    /// + row rects for hit-testing. Used in both `handle_mouse` and `build_frame`.
    fn render_popup_for_hit_test(
        &self,
        rows: &[(WindowId, char, crate::cell::Rgba, String)],
    ) -> (Vec<crate::compositor::Layer>, Vec<(WindowId, Rect)>) {
        let Some(ref key) = self.dock_popup else {
            return (Vec::new(), Vec::new());
        };
        // Find the pill's x position so the popup anchors to it
        let items = self.dock_items();
        let regions = dock_hit_regions(self.w, self.h, &items);
        let pill_x = items
            .iter()
            .enumerate()
            .find(|(_, it)| match &it.kind {
                DockKind::Group(k, _) => k == key,
                DockKind::Single(_) => false,
            })
            .and_then(|(i, it)| {
                regions.iter().find(|(idx, _)| *idx == i).map(|(_, r)| (r.x, it.count))
            });
        let (px, pill_w) = pill_x.map(|(x, c)| (x, c as i32)).unwrap_or((0, 2));
        let focused = self.wm.focused();
        crate::chrome::render_dock_popup(self.w, self.h, px, pill_w, rows, focused)
    }

    // ── Public apply ─────────────────────────────────────────────────────────

    /// Apply a single client message, mutating internal state.
    ///
    /// This is the **only** way external code drives the session.  The method
    /// dispatches to private sub-handlers so that none of the internal
    /// machinery (WM, PTY handles, drag state) leaks through the public API.
    pub fn apply(&mut self, msg: ClientMsg) {
        self.changed = true;
        if !self.quiet_apply
            && !matches!(
                msg,
                ClientMsg::MouseDown(_)
                    | ClientMsg::MouseUp(_)
                    | ClientMsg::MouseDrag(_)
                    | ClientMsg::MouseInput(_)
                    | ClientMsg::Resize { .. }
                    | ClientMsg::Key(_)
                    | ClientMsg::RenameChar(_)
                    | ClientMsg::RenameBackspace
                    // One line per character gives away a password's length.
                    | ClientMsg::PowerFormChar(_)
                    | ClientMsg::PowerFormBackspace
            )
        {
            crate::dbg_log(&format!("apply {}", msg.log_form()));
        }
        match msg {
            ClientMsg::Launch { name, command, args, cwd, maximized, answers, answer_timeout, token } => {
                // The `tuiui launch` escape hatch (CLI / assistant / dock pins).
                // A bare launch of a catalog-flagged CLI tool would open a window
                // that prints usage and instantly dies, so give it the same
                // help-then-shell wrapper as the launcher menu. Explicit args mean
                // an intentional invocation (`tuiui launch gum choose a b`) --
                // run those as given.
                let (command, args) = if args.is_empty()
                    && (crate::catalog::is_cli(&command) || crate::catalog::is_cli(&name))
                {
                    cli_wrap(&command, &args)
                } else {
                    (command, args)
                };
                let cwd = cwd.map(std::path::PathBuf::from);
                // Remember the token as pending now (before the app server may
                // be busy), so the control thread can answer `waiting` and the
                // `tuiui launch` caller does not mistake "not answered yet" for
                // an old desktop.
                if let Some(t) = &token {
                    self.launch_records.record(t, None, None, None);
                }
                self.open_app(Launch { name, command, args, cwd, maximized, answers, answer_timeout, token });
            }
            // A token question from `tuiui launch`. The control thread answers
            // it from the shared records; it never reaches a window here.
            ClientMsg::LaunchResult { .. } => {}
            ClientMsg::MouseDown(p) => {
                self.cursor = p;
                self.handle_mouse(MouseKind::Down, p);
            }
            ClientMsg::MouseDrag(p) => {
                // While dragging a window, drop a "teleport" report — a motion
                // event that jumps more than half the screen vertically in one
                // step. You can't teleport mid-drag, so this is a spurious/garbage
                // terminal mouse report that would fling the window off-screen.
                // (Only applied during an active drag — a plain click on a bottom-
                // row control like the dock "+" must always go through.)
                if self.drag.is_some() && self.is_spurious_jump(p) {
                    return; // keep the last good cursor; ignore this event
                }
                self.cursor = p;
                self.handle_mouse(MouseKind::Drag, p);
            }
            ClientMsg::MouseUp(p) => {
                // End a drag at the last good position if the release coordinate
                // is itself a spurious teleport (don't snap the window to it).
                let p = if self.drag.is_some() && self.is_spurious_jump(p) { self.cursor } else { p };
                self.cursor = p;
                self.handle_mouse(MouseKind::Up, p);
            }
            ClientMsg::Key(bytes) => {
                // If the confirm-close dialog is open, handle navigation keys here
                // BEFORE any app routing. Right/Tab -> select_next, Left/BackTab -> select_prev.
                // Any other key is swallowed (never typed into the app while modal is open).
                let switch = matches!(bytes.as_slice(), b"\x1b[C" | b"\x1b[D" | b"\x1b[Z" | b"\t");
                if self.compat_dialog {
                    self.compat_yes ^= switch;
                    return;
                }
                if self.power_menu.confirm_open() {
                    if switch {
                        self.power_menu.confirm_switch();
                    }
                    return;
                }
                if self.power_menu.system_dialog_open() {
                    return;
                }
                if self.confirm_close.is_open() {
                    match bytes.as_slice() {
                        b"\x1b[C" | b"\t" => { // Right arrow or Tab
                            self.confirm_close.select_next();
                        }
                        b"\x1b[D" | b"\x1b[Z" => { // Left arrow or BackTab (Shift+Tab)
                            self.confirm_close.select_prev();
                        }
                        _ => {
                            // Swallow all other keys while the modal is open.
                        }
                    }
                    return;
                }
                if let Some(id) = self.wm.focused() {
                    if let Some(WinContent::App(aid)) = self.contents.get(&id) {
                        let aid = *aid;
                        if self.page_key_scroll(aid, &bytes) {
                            return;
                        }
                        self.last_app_input.insert(aid, std::time::Instant::now());
                        let bytes = crate::paste::prepare_paste(&bytes, self.apphost.bracketed_paste(aid));
                        self.apphost.input(aid, &bytes);
                    }
                }
            }
            ClientMsg::Resize { w, h } => {
                self.w = w;
                self.h = h;
                self.wm.set_work_area(Rect::new(0, 1, w, h - 2));
                // Re-fit the desktop grid so icons stay anchored top-right.
                self.desktop.layout(w, h);
                // Re-fit any maximized window and its app to the new work area.
                self.sync_all_app_sizes();
                self.auto_tile_if_enabled();
                if self.cfg.auto_tile {
                    // Every window just got a new tile, so a drag that began on
                    // the old screen ends here: its first tile no longer exists.
                    self.end_drag();
                }
                if self.simple {
                    if let Some(fid) = self.wm.focused() {
                        self.sync_app_size(fid);
                    }
                }
            }
            ClientMsg::MaximizeFocused => {
                if let Some(id) = self.wm.focused() {
                    self.wm.maximize_toggle(id);
                    self.sync_app_size(id);
                }
            }
            ClientMsg::MinimizeFocused => {
                if let Some(id) = self.wm.focused() {
                    self.wm.minimize(id);
                }
            }
            ClientMsg::SnapFocused(zone) => {
                if let Some(id) = self.wm.focused() {
                    self.wm.snap(id, zone);
                    self.sync_app_size(id);
                }
            }
            ClientMsg::MoshWorks { name, host, port } => self.set_ssh_only((&name, &host, port), false),
            ClientMsg::TileAll => {
                let grid = self.grid();
                self.wm.tile_all(grid, self.cfg.tile_gap);
                self.sync_all_app_sizes();
            }
            ClientMsg::ToggleAutoTile => {
                self.cfg.auto_tile = !self.cfg.auto_tile;
                let _ = self.cfg.save();
                if self.cfg.auto_tile {
                    let grid = self.grid();
                    self.wm.tile_all(grid, self.cfg.tile_gap);
                    self.sync_all_app_sizes();
                }
            }
            ClientMsg::SendToCell(n) => {
                let grid = self.grid();
                if n >= 1 && n <= grid.cells() {
                    if let Some(id) = self.wm.focused() {
                        let (row, col) = grid.row_col(n - 1);
                        self.wm.send_to_cell(id, grid, row, col, self.cfg.tile_gap);
                        self.sync_app_size(id);
                    }
                }
            }
            ClientMsg::ToggleMenu => {
                self.refresh_launcher_if_closed();
                self.launcher.toggle_menu();
            }
            ClientMsg::ToggleSpotlight => {
                self.refresh_launcher_if_closed();
                self.launcher.toggle_spotlight();
            }
            ClientMsg::LauncherChar(c) => self.launcher.type_char(c),
            ClientMsg::LauncherBackspace => self.launcher.backspace(),
            ClientMsg::LauncherUp => self.launcher.move_up(),
            ClientMsg::LauncherDown => self.launcher.move_down(),
            ClientMsg::LauncherLeft => self.launcher.collapse(),
            ClientMsg::LauncherRight => self.launcher.expand(),
            ClientMsg::LauncherEnter => {
                match self.launcher.mode() {
                    Some(crate::launcher::LauncherMode::Menu) => {
                        if let Some(app) = self.launcher.activate() {
                            self.launcher.close();
                            self.launch_entry(app);
                        }
                    }
                    Some(crate::launcher::LauncherMode::Spotlight) => {
                        if let Some(app) = self.launcher.selected_entry() {
                            self.launcher.close();
                            self.launch_entry(app);
                        }
                    }
                    None => {}
                }
            }
            ClientMsg::LauncherEsc => self.launcher.close(),
            ClientMsg::OpenStore => self.open_store(),
            ClientMsg::StoreUp => { if let Some(s) = self.focused_store_mut() { s.move_up(); } }
            ClientMsg::StoreDown => { if let Some(s) = self.focused_store_mut() { s.move_down(); } }
            ClientMsg::StorePrevCategory => { if let Some(s) = self.focused_store_mut() { s.prev_category(); } }
            ClientMsg::StoreNextCategory => { if let Some(s) = self.focused_store_mut() { s.next_category(); } }
            ClientMsg::StoreChar(c) => { if let Some(s) = self.focused_store_mut() { s.type_char(c); } }
            ClientMsg::StoreBackspace => { if let Some(s) = self.focused_store_mut() { s.backspace(); } }
            ClientMsg::StoreActivate => self.store_activate(),
            ClientMsg::StoreClose => {
                if let Some(id) = self.wm.focused() {
                    if matches!(self.contents.get(&id), Some(WinContent::Store(_))) {
                        self.close(id, CloseCause::Panel);
                    }
                }
            }
            ClientMsg::OpenSettings => self.open_settings(),
            ClientMsg::SettingsUp => { if let Some(s) = self.focused_settings_mut() { s.move_up(); } }
            ClientMsg::SettingsDown => { if let Some(s) = self.focused_settings_mut() { s.move_down(); } }
            ClientMsg::SettingsPrevSection => { if let Some(s) = self.focused_settings_mut() { s.prev_section(); } }
            ClientMsg::SettingsNextSection => { if let Some(s) = self.focused_settings_mut() { s.next_section(); } }
            ClientMsg::SettingsLeft => { if let Some(s) = self.focused_settings_mut() { s.left(); } self.sync_settings(); }
            ClientMsg::SettingsRight => { if let Some(s) = self.focused_settings_mut() { s.right(); } self.sync_settings(); }
            ClientMsg::SettingsToggle => {
                if let Some(s) = self.focused_settings_mut() {
                    s.toggle();
                }
                self.drain_settings_action();
                self.sync_settings();
            }
            ClientMsg::SettingsChar(c) => { if let Some(s) = self.focused_settings_mut() { s.type_char(c); } }
            ClientMsg::SettingsBackspace => { if let Some(s) = self.focused_settings_mut() { s.backspace(); } }
            ClientMsg::SettingsCancelEdit => { if let Some(s) = self.focused_settings_mut() { s.cancel_edit(); } }
            ClientMsg::SettingsClose => {
                if let Some(id) = self.wm.focused() {
                    if matches!(self.contents.get(&id), Some(WinContent::Settings(_))) {
                        self.close(id, CloseCause::Panel);
                    }
                }
            }
            ClientMsg::OpenFileManager => self.open_filemanager(),
            ClientMsg::FileManagerUp => {
                if let Some(f) = self.focused_filemanager_mut() {
                    // While the context menu is open, Up/Down move its
                    // highlight instead of the file cursor underneath.
                    if f.context_menu_open() { f.context_menu_up(); } else { f.move_cursor(0, -1); }
                }
            }
            ClientMsg::FileManagerDown => {
                if let Some(f) = self.focused_filemanager_mut() {
                    if f.context_menu_open() { f.context_menu_down(); } else { f.move_cursor(0, 1); }
                }
            }
            ClientMsg::FileManagerLeft => { if let Some(f) = self.focused_filemanager_mut() { f.move_cursor(-1, 0); } }
            ClientMsg::FileManagerRight => { if let Some(f) = self.focused_filemanager_mut() { f.move_cursor(1, 0); } }
            ClientMsg::FileManagerActivate => {
                if let Some(f) = self.focused_filemanager_mut() { f.activate(); }
                self.drain_fm_action();
            }
            ClientMsg::FileManagerBack => { if let Some(f) = self.focused_filemanager_mut() { f.go_back(); } }
            ClientMsg::FileManagerParent => { if let Some(f) = self.focused_filemanager_mut() { f.go_parent(); } }
            ClientMsg::FileManagerToggleView => {
                if let Some(f) = self.focused_filemanager_mut() { f.cycle_view(); }
            }
            ClientMsg::FileManagerViewIcon => {
                if let Some(f) = self.focused_filemanager_mut() {
                    f.set_view(crate::filemanager::ViewMode::Icon);
                }
            }
            ClientMsg::FileManagerViewList => {
                if let Some(f) = self.focused_filemanager_mut() {
                    f.set_view(crate::filemanager::ViewMode::List);
                }
            }
            ClientMsg::FileManagerViewColumns => {
                if let Some(f) = self.focused_filemanager_mut() {
                    f.set_view(crate::filemanager::ViewMode::Columns);
                }
            }
            ClientMsg::FileManagerTogglePreview => {
                if let Some(f) = self.focused_filemanager_mut() { f.toggle_preview(); }
            }
            ClientMsg::FileManagerToggleHidden => { if let Some(f) = self.focused_filemanager_mut() { f.toggle_hidden(); } }
            ClientMsg::FileManagerNewFolder => { if let Some(f) = self.focused_filemanager_mut() { f.begin_new_folder(); } }
            ClientMsg::FileManagerRename => { if let Some(f) = self.focused_filemanager_mut() { f.begin_rename(); } }
            ClientMsg::FileManagerDelete => { if let Some(f) = self.focused_filemanager_mut() { f.begin_delete(); } }
            ClientMsg::FileManagerCopy => {
                // Record the copy in the session-level transfer clipboard too, so
                // pasting into a window on a DIFFERENT system scp's the files.
                let backend = self.focused_fm_backend();
                if let Some(f) = self.focused_filemanager_mut() {
                    f.copy_selection();
                    let paths = f.selected_paths();
                    if !paths.is_empty() {
                        self.transfer = Some((backend, paths));
                    }
                }
            }
            ClientMsg::FileManagerCut => { if let Some(f) = self.focused_filemanager_mut() { f.cut_selection(); } }
            ClientMsg::FileManagerPaste => self.fm_paste(),
            ClientMsg::FileManagerChar(c) => { if let Some(f) = self.focused_filemanager_mut() { f.overlay_char(c); } }
            ClientMsg::FileManagerBackspace => { if let Some(f) = self.focused_filemanager_mut() { f.overlay_backspace(); } }
            ClientMsg::FileManagerCommit => {
                // Commit an edit overlay, a delete confirmation, or (Enter on
                // an open context menu) the highlighted menu action.
                if let Some(f) = self.focused_filemanager_mut() {
                    match f.overlay() {
                        Some(crate::filemanager::Overlay::ConfirmDelete { .. }) => f.confirm_delete(),
                        Some(crate::filemanager::Overlay::Context { .. }) => f.context_menu_commit(),
                        _ => f.overlay_commit(),
                    }
                }
                // The "Open" menu action can queue an OpenImage/RunApp action,
                // same as FileManagerActivate.
                self.drain_fm_action();
            }
            ClientMsg::FileManagerCancel => { if let Some(f) = self.focused_filemanager_mut() { f.cancel_overlay(); } }
            ClientMsg::FileManagerClose => {
                if let Some(id) = self.wm.focused() {
                    if matches!(self.contents.get(&id), Some(WinContent::FileManager(_))) {
                        self.close(id, CloseCause::Panel);
                    }
                }
            }
            ClientMsg::FileManagerNewTab => { if let Some(f) = self.focused_filemanager_mut() { f.new_tab(); } }
            ClientMsg::FileManagerCloseTab => { if let Some(f) = self.focused_filemanager_mut() { f.close_tab(); } }
            ClientMsg::FileManagerNextTab => { if let Some(f) = self.focused_filemanager_mut() { f.next_tab(); } }
            ClientMsg::OpenActivity => self.open_activity(),
            ClientMsg::ActivityUp => { if let Some(a) = self.focused_activity_mut() { a.move_up(); } }
            ClientMsg::ActivityDown => { if let Some(a) = self.focused_activity_mut() { a.move_down(); } }
            ClientMsg::ActivityKill => {
                if let Some(a) = self.focused_activity_mut() {
                    if let Some(app_id) = a.request_kill_selected() {
                        if self.disable_seat_for_app(app_id) {
                            self.log_stop(AppId(app_id), "the Activity Monitor");
                            self.apphost.kill(AppId(app_id));
                        }
                    }
                }
            }
            ClientMsg::ActivityConfirmKill => {
                if let Some(a) = self.focused_activity_mut() {
                    if let Some(app_id) = a.request_kill_selected() {
                        if self.disable_seat_for_app(app_id) {
                            self.log_stop(AppId(app_id), "the Activity Monitor");
                            self.apphost.kill(AppId(app_id));
                        }
                    }
                }
            }
            ClientMsg::ActivityCancelKill => {
                if let Some(a) = self.focused_activity_mut() { a.cancel_kill(); }
            }
            ClientMsg::ActivityKillDead => {
                if let Some(a) = self.focused_activity_mut() {
                    for app_id in a.kill_dead() {
                        self.apphost.kill(AppId(app_id));
                    }
                }
            }
            ClientMsg::ActivityRefresh => self.refresh_activity(),
            ClientMsg::ActivityClose => {
                if let Some(id) = self.activity_win.take() {
                    if matches!(self.contents.get(&id), Some(WinContent::Activity(_))) {
                        self.close(id, CloseCause::Panel);
                    }
                }
            }
            ClientMsg::ToggleHelp => self.help_open = !self.help_open,
            ClientMsg::OpenImage(p) => self.open_image(p),
            ClientMsg::DirPickerUp => { if let Some(d) = self.dirpicker.as_mut() { d.move_up(); } }
            ClientMsg::DirPickerDown => { if let Some(d) = self.dirpicker.as_mut() { d.move_down(); } }
            ClientMsg::DirPickerExpand => { if let Some(d) = self.dirpicker.as_mut() { d.expand(); } }
            ClientMsg::DirPickerCollapse => { if let Some(d) = self.dirpicker.as_mut() { d.collapse(); } }
            ClientMsg::DirPickerToggleHidden => { if let Some(d) = self.dirpicker.as_mut() { d.toggle_hidden(); } }
            ClientMsg::DirPickerNewFolder => { if let Some(d) = self.dirpicker.as_mut() { d.begin_create(); } }
            ClientMsg::DirPickerChar(c) => { if let Some(d) = self.dirpicker.as_mut() { d.create_type(c); } }
            ClientMsg::DirPickerBackspace => { if let Some(d) = self.dirpicker.as_mut() { d.create_backspace(); } }
            ClientMsg::DirPickerCancel => {
                // Cancel the new-folder input first; only then close the picker.
                match self.dirpicker.as_mut() {
                    Some(d) if d.is_creating() => d.cancel_create(),
                    _ => self.dirpicker = None,
                }
            }
            ClientMsg::DirPickerConfirm => {
                // Enter commits the new-folder name, else launches in the dir.
                if self.dirpicker.as_ref().map(|d| d.is_creating()).unwrap_or(false) {
                    if let Some(d) = self.dirpicker.as_mut() { d.commit_create(); }
                } else {
                    self.confirm_dirpicker();
                }
            }
            ClientMsg::MouseRightDown(p) => {
                self.cursor = p;
                // Right-clicking a dock pill opens its context menu (minimise /
                // maximise / close / reset size). Groups target the focused
                // window of the group, else the first. Only when no other
                // menu/modal is already showing: its click-capture block runs
                // before the other modal routing, so opening it underneath a
                // higher-z overlay would let a hidden menu silently eat the
                // next click. Same overlay set as `app_mouse_area`.
                let overlay_open = self.launcher.is_open()
                    || self.help_open
                    || self.dirpicker.is_some()
                    || self.power_menu.is_open()
                    || self.confirm_close.is_open()
                    || self.launch_warn.is_open()
                    || self.compat_dialog
                    || self.rename.is_some()
                    || self.tray.open().is_some()
                    || self.desktop.overlay_rect().is_some();
                if !overlay_open && p.y == self.h - 1 {
                    let items = self.dock_items();
                    let hit = crate::chrome::dock_hit_regions(self.w, self.h, &items)
                        .into_iter()
                        .find(|(_, r)| r.contains(p));
                    if let Some((idx, r)) = hit {
                        let focused = self.wm.focused();
                        let target = match &items[idx].kind {
                            DockKind::Single(id) => Some(*id),
                            DockKind::Group(_, wins) => wins
                                .iter()
                                .copied()
                                .find(|w| Some(*w) == focused)
                                .or_else(|| wins.first().copied()),
                        };
                        if let Some(id) = target {
                            self.dock_popup = None;
                            self.dock_ctx = Some((id, r.x));
                        }
                        return;
                    }
                }
                // Right-clicking inside a file-manager window's content area
                // opens its context menu (rename / delete / …) on the entry
                // under the cursor. Same overlay guard as the dock branch
                // above; a non-entry hit (toolbar/sidebar/empty area) does
                // nothing (v1) rather than falling through to the desktop.
                if !overlay_open {
                    if let Some((id, cr)) = self.topmost_window_content_at(p) {
                        if matches!(self.contents.get(&id), Some(WinContent::FileManager(_))) {
                            self.wm.raise(id);
                            let local = Point::new(p.x - cr.x, p.y - cr.y);
                            if let Some(WinContent::FileManager(f)) = self.contents.get_mut(&id) {
                                if let Some(crate::filemanager::Target::Entry(i)) = f.hit_test(local, cr.w, cr.h) {
                                    // Anchor the menu at the exact click point (mirrors the
                                    // desktop's right_click), not the tile origin.
                                    f.begin_context_at(i, local);
                                }
                            }
                            return;
                        }
                    }
                }
                self.handle_desktop_right(p);
            }
            ClientMsg::MouseDouble(p) => {
                self.cursor = p;
                // If the launcher is open, route the double-click to it (a second
                // fast click on the brand dismisses the menu rather than falling
                // through to titlebar/desktop handling — and must not launch the
                // selected row).
                if self.launcher.is_open() {
                    if let Some(app) = self.launcher.click(p) {
                        self.launcher.close();
                        self.launch_entry(app);
                    } else {
                        self.launcher.close();
                    }
                    return;
                }
                // Double-click on a window's titlebar (not on a control button)
                // starts a rename of that window. Check this before desktop/content.
                if let Some(id) = self.topmost_window_titlebar_at(p) {
                    // Start with an empty buffer — type the new name fresh; an
                    // empty commit (or Esc) keeps the current name.
                    self.rename = Some((id, String::new()));
                } else if self.cfg.desktop_enabled && self.window_at_is_none(p) {
                    self.desktop.double_click(p);
                    self.drain_desktop_action();
                } else if let Some((id, cr)) = self.topmost_window_content_at(p) {
                    // Double-click inside a file-manager window opens the entry
                    // under the cursor (navigate into a folder / open a file).
                    let local = Point::new(p.x - cr.x, p.y - cr.y);
                    let mut acted = false;
                    if let Some(WinContent::FileManager(f)) = self.contents.get_mut(&id) {
                        acted = f.double_click(local, cr.w, cr.h);
                    }
                    if acted {
                        self.drain_fm_action();
                    }
                }
            }
            ClientMsg::DesktopChar(c) => self.desktop.overlay_char(c),
            ClientMsg::DesktopBackspace => self.desktop.overlay_backspace(),
            ClientMsg::DesktopCommit => self.desktop_commit(),
            ClientMsg::DesktopCancel => self.desktop.cancel_overlay(),
            ClientMsg::RenameFocused => {
                if let Some(id) = self.wm.focused() {
                    self.rename = Some((id, String::new()));
                }
            }
            ClientMsg::RenameChar(c) => {
                if !c.is_control() {
                    if let Some((_, buf)) = &mut self.rename {
                        buf.push(c);
                    }
                }
            }
            ClientMsg::RenameBackspace => {
                if let Some((_, buf)) = &mut self.rename {
                    buf.pop();
                }
            }
            ClientMsg::RenameCommit => {
                if let Some((id, buf)) = self.rename.take() {
                    if !buf.is_empty() {
                        // Update the dock label.
                        if let Some((_, label)) = self.titles.iter_mut().find(|(i, _)| *i == id) {
                            *label = buf.clone();
                        }
                        // An explicit name sticks: the label stops following
                        // the app's own title from now on.
                        self.user_renamed.insert(id);
                        // Claude Code windows: rename the session to match once
                        // it's safe (no-op unless a Claude session runs in that
                        // tree). Replacing an older pending rename cancels it.
                        if let Some(WinContent::App(aid)) = self.contents.get(&id) {
                            if let Some(pid) = self.apphost.pid(*aid) {
                                self.claude_renames.insert(id, crate::claude::PendingRename::start(pid, buf.clone()));
                            }
                        }
                        // Update the window titlebar title.
                        self.wm.rename_window(id, buf);
                    }
                }
            }
            ClientMsg::RenameCancel => {
                self.rename = None;
            }
            ClientMsg::ConfirmCloseYes if self.compat_dialog => {
                if self.compat_yes {
                    self.restart_apphost();
                } else {
                    self.keep_apps();
                }
            }
            ClientMsg::ConfirmCloseYes if self.power_menu.confirm_open() => {
                if let Some(outcome) = self.power_menu.confirm_key() {
                    self.apply_power_outcome(outcome);
                }
            }
            ClientMsg::ConfirmCloseNo if self.compat_dialog => self.keep_apps(),
            ClientMsg::ConfirmCloseNo if self.power_menu.confirm_open() => self.power_menu.close(),
            ClientMsg::ConfirmCloseYes if self.power_menu.system_dialog_open() => {
                if let Some(outcome) = self.power_menu.system_dialog_enter() {
                    self.apply_power_outcome(outcome);
                }
            }
            ClientMsg::ConfirmCloseNo if self.power_menu.system_dialog_open() => self.power_menu.back_to_systems(),
            ClientMsg::ConfirmCloseYes => {
                if let Some(action) = self.confirm_close.confirm() {
                    match action {
                        CloseAction::Detach(id) => self.detach(id),
                        CloseAction::Kill(id) => {
                            // Refuse the kill when the seat cannot be disabled:
                            // a killed-but-enabled seat is restarted (tsk-cednkh).
                            if self.disable_seat_for_window(id) {
                                self.close(id, CloseCause::ConfirmKey);
                            }
                        }
                        CloseAction::Cancel => {}
                    }
                }
            }
            ClientMsg::ConfirmCloseNo => self.confirm_close.cancel(),
            ClientMsg::LaunchWarnYes => {
                if let Some(l) = self.launch_warn.confirm() {
                    self.launch_resolved(l.name, l.command, l.args, l.cli, l.requires_cwd, l.cwd);
                }
            }
            ClientMsg::LaunchWarnNo => self.launch_warn.cancel(),
            ClientMsg::StopRefused(said) => {
                let time = crate::poller::local_time();
                self.tray.notify(0, said, time);
                self.changed = true;
            }
            ClientMsg::SeatsClosed => self.say_why_seats_are_closed(&crate::protocol::socket_dir()),
            // A stop with a note never gets here, see `stop_confirmed`.
            ClientMsg::Shutdown | ClientMsg::AskShutdown => self.power_menu.ask_shutdown(),
            ClientMsg::Reload => self.reload = true,
            ClientMsg::DetachClient => {
                self.quit = true;
                self.detach_reason = Some("takeover".to_string());
                self.client_caps = ClientCapsInfo::default();
            }
            ClientMsg::AttachStatus => {}
            ClientMsg::ClientCaps { kitty_graphics, proto, client, touch } => {
                // Sanitise client: drop control characters (including newlines) and
                // cap at 64 chars. Empty means "terminal" in the log.
                let client_sanitised: String = client
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect();
                let client_display = if client_sanitised.is_empty() {
                    "terminal".to_string()
                } else {
                    client_sanitised.clone()
                };
                self.client_caps = ClientCapsInfo {
                    proto,
                    client: client_sanitised,
                    touch,
                    kitty_graphics,
                };
                crate::dbg_log(&format!("client: {client_display} proto={proto} touch={touch} kitty={kitty_graphics}"));
                crate::icons::set_cell_tiles(!kitty_graphics);
            }
            ClientMsg::MouseInput(m) => self.forward_mouse_to_app(m),
            ClientMsg::ScrollAt { p, lines } => self.scroll_app_at(p, lines),
            ClientMsg::PowerFormChar(c) => self.power_menu.form_char(c),
            ClientMsg::PowerFormBackspace => self.power_menu.form_backspace(),
            ClientMsg::PowerFormNext => self.power_menu.form_next(),
            ClientMsg::PowerFormPrev => self.power_menu.form_prev(),
            ClientMsg::PowerFormLeft => self.power_menu.form_left(),
            ClientMsg::PowerFormRight => self.power_menu.form_right(),
            ClientMsg::PowerFormCommit => {
                if let PowerClick::Act(outcome) = self.power_menu.form_commit() {
                    self.apply_power_outcome(outcome);
                }
            }
            ClientMsg::PowerFormCancel => self.power_menu.form_cancel(),
            ClientMsg::LogsUp => { if let Some(l) = self.focused_logs_mut() { l.scroll_by(-1); } }
            ClientMsg::LogsDown => { if let Some(l) = self.focused_logs_mut() { l.scroll_by(1); } }
            ClientMsg::LogsPageUp => {
                if let Some(l) = self.focused_logs_mut() {
                    let n = l.page_size() as i32;
                    l.scroll_by(-n);
                }
            }
            ClientMsg::LogsPageDown => {
                if let Some(l) = self.focused_logs_mut() {
                    let n = l.page_size() as i32;
                    l.scroll_by(n);
                }
            }
            ClientMsg::LogsCopy => {
                if let Some(l) = self.focused_logs_mut() {
                    let payload = l.copy_payload();
                    self.pending_clipboard = Some(payload);
                }
            }
            ClientMsg::LogsRefresh => { if let Some(l) = self.focused_logs_mut() { l.reload(); } }
            ClientMsg::LogsClose => {
                if let Some(id) = self.wm.focused() {
                    if matches!(self.contents.get(&id), Some(WinContent::Logs(_))) {
                        self.close(id, CloseCause::Panel);
                    }
                }
            }
            ClientMsg::SetTheme(name) => {
                crate::dbg_log(&format!("theme: set '{name}' (client attach / TUIUI_THEME)"));
                crate::theme::set(&name);
                self.cfg.theme = name;
                if let Err(e) = self.cfg.save() {
                    crate::dbg_log(&format!("theme: config save failed: {e}"));
                }
            }
        }
        // Refresh thumbnails after any message that may have changed the focused
        // file manager's listing (cheap: ImageStore loads are content-hash cached).
        if self.focused_is_filemanager() {
            self.refresh_fm_thumbnails();
        }
    }

    /// Resolve the open picker: launch its pending app in the chosen directory
    /// and record the directory in the recent list.
    fn confirm_dirpicker(&mut self) {
        let Some(picker) = self.dirpicker.take() else { return };
        let (pending, path) = picker.confirm();
        // Record in the MRU (most-recent first, deduped, capped at 10).
        let p = path.to_string_lossy().to_string();
        self.cfg.recent_dirs.retain(|d| d != &p);
        self.cfg.recent_dirs.insert(0, p);
        self.cfg.recent_dirs.truncate(10);
        let _ = self.cfg.save();
        self.launch_in(pending.name, pending.command, pending.args, Some(path), false);
    }

    /// Launch an app, first opening the working-directory picker when it is
    /// flagged `requires_cwd` and has no fixed directory.
    fn launch_maybe_cwd(&mut self, name: String, command: String, args: Vec<String>, requires_cwd: bool, fixed: Option<String>) {
        if let Some(dir) = fixed {
            self.launch_in(name, command, args, Some(expand_tilde(&dir)), false);
        } else if requires_cwd {
            self.dirpicker = Some(crate::dirpicker::DirPicker::new(
                self.picker_root(),
                crate::dirpicker::PendingLaunch { name, command, args },
            ));
        } else {
            self.launch(name, command, args);
        }
    }

    /// The directory the picker opens at: the configured project dir (tilde
    /// expanded) or the user's home.
    fn picker_root(&self) -> std::path::PathBuf {
        self.cfg
            .default_project_dir
            .as_deref()
            .map(expand_tilde)
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| std::path::PathBuf::from("/"))
    }

    /// Open the settings window, or focus it if it's already open.
    fn open_settings(&mut self) {
        if let Some(id) = self.settings_win {
            if self.contents.contains_key(&id) {
                self.wm.unminimize(id);
                return;
            }
        }
        let w = 60.min((self.w - 4).max(40));
        let h = 16.min((self.h - 4).max(10));
        let rect = Rect::new((self.w - w) / 2, 3, w, h);
        let id = self.wm.add_window("Settings".into(), rect);
        self.app_keys.insert(id, "Settings".into());
        let mut panel = Settings::new(self.cfg.clone());
        panel.set_apphost_outdated(self.apphost_outdated);
        self.contents.insert(id, WinContent::Settings(Box::new(panel)));
        self.titles.push((id, "Settings".into()));
        self.settings_win = Some(id);
    }

    /// `true` when the focused window hosts the settings panel.
    pub fn focused_is_settings(&self) -> bool {
        self.wm
            .focused()
            .and_then(|id| self.contents.get(&id))
            .map(|c| matches!(c, WinContent::Settings(_)))
            .unwrap_or(false)
    }

    /// `true` when the focused settings panel is in a text-entry field (Apps add
    /// form), so the client should forward typed characters rather than treat
    /// them as navigation.
    pub fn settings_editing(&self) -> bool {
        matches!(
            self.wm.focused().and_then(|id| self.contents.get(&id)),
            Some(WinContent::Settings(s)) if s.is_editing()
        )
    }

    fn focused_settings_mut(&mut self) -> Option<&mut Settings> {
        let id = self.wm.focused()?;
        match self.contents.get_mut(&id)? {
            WinContent::Settings(s) => Some(s),
            _ => None,
        }
    }

    /// Copy the focused settings panel's edited config into the live config and
    /// persist it to disk. Changes (snapping, shadows) then take effect next frame.
    fn sync_settings(&mut self) {
        let cfg = match self.wm.focused().and_then(|id| self.contents.get(&id)) {
            Some(WinContent::Settings(s)) => Some(s.config().clone()),
            _ => None,
        };
        if let Some(cfg) = cfg {
            // Rebuilding the launcher rescans $PATH, so only do it when the
            // custom-app list actually changed (not on every shadow/theme tweak).
            let launcher_changed = cfg.launcher != self.cfg.launcher;
            self.cfg = cfg;
            crate::theme::set(&self.cfg.theme);
            let _ = self.cfg.save();
            if launcher_changed {
                self.launcher = Launcher::new(Self::build_launcher_apps(&self.cfg, &self.systems));
            }
        }
    }

    /// Open the store window, or focus it if it's already open.
    fn open_store(&mut self) {
        if let Some(id) = self.store_win {
            if self.contents.contains_key(&id) {
                self.wm.unminimize(id);
                return;
            }
        }
        let w = 84.min((self.w - 4).max(40));
        let h = 28.min((self.h - 4).max(12));
        let rect = Rect::new((self.w - w) / 2, 2, w, h);
        let id = self.wm.add_window("Store".into(), rect);
        self.app_keys.insert(id, "Store".into());
        self.contents.insert(id, WinContent::Store(Store::new()));
        self.titles.push((id, "Store".into()));
        self.store_win = Some(id);
    }

    /// `true` when the focused window hosts the store browser (the front-end
    /// routes keyboard input to the store in this case).
    pub fn focused_is_store(&self) -> bool {
        self.wm
            .focused()
            .and_then(|id| self.contents.get(&id))
            .map(|c| matches!(c, WinContent::Store(_)))
            .unwrap_or(false)
    }

    fn focused_store_mut(&mut self) -> Option<&mut Store> {
        let id = self.wm.focused()?;
        match self.contents.get_mut(&id)? {
            WinContent::Store(s) => Some(s),
            _ => None,
        }
    }

    /// Assign already-loaded thumbnails to the focused file manager's image
    /// entries and queue any not-yet-loaded ones on the background loader. Never
    /// blocks on file I/O (a slow/offloaded image can no longer freeze the loop).
    /// Non-image entries get the same pre-generated per-role tile the desktop
    /// uses (`self.role_icon_ids`) — no disk I/O, no per-entry PNG generation.
    fn refresh_fm_thumbnails(&mut self) {
        let (reqs, role_reqs) = match self.focused_filemanager_mut() {
            Some(f) => (f.thumbnail_requests(), f.role_icon_requests()),
            None => return,
        };
        let mut ready: Vec<(usize, u64)> = Vec::new();
        for (idx, path) in reqs {
            if let Some(&id) = self.thumb_ids.get(&path) {
                ready.push((idx, id));
            } else {
                // Icon tile's image area is (TILE_W - 2) cells wide by
                // (TILE_H - 1) tall; cells are ~8x16px. Sized to match the
                // enlarged Icon-view tile (was a 1-row-tall request before
                // the icon tile grew to mirror the desktop's).
                let iw = (crate::filemanager::TILE_W - 2).max(2) * 8;
                let ih = (crate::filemanager::TILE_H - 1).max(1) * 16;
                self.thumb_loader.request(path, iw as u32, ih as u32);
            }
        }
        for (idx, role) in role_reqs {
            if let Some(&id) = self.role_icon_ids.get(&role) {
                ready.push((idx, id));
            }
        }
        if let Some(f) = self.focused_filemanager_mut() {
            for (idx, id) in ready {
                f.set_thumb(idx, id);
            }
        }
    }

    /// The assistant panel's window, if one exists (found by app key so it
    /// survives frontend reloads, where the window is restored from the apphost
    /// roster).
    fn assistant_window(&self) -> Option<WindowId> {
        self.app_keys.iter().find(|(_, k)| k.as_str() == "Assistant").map(|(id, _)| *id)
    }

    /// The ✦ menubar button: toggle the assistant chat panel. Focused → hide
    /// (minimize; the agent keeps running); hidden/blurred → show + focus;
    /// absent → spawn the configured agent CLI in a right-docked panel.
    fn toggle_assistant(&mut self) {
        if let Some(id) = self.assistant_window() {
            let minimized = self.wm.get(id).map(|w| w.minimized).unwrap_or(false);
            if self.wm.focused() == Some(id) && !minimized {
                self.wm.minimize(id);
            } else {
                self.wm.unminimize(id);
                if self.simple {
                    self.sync_app_size(id);
                }
            }
            return;
        }
        self.open_assistant();
    }

    /// Spawn the assistant agent (opencode by default) in a persistent
    /// right-side panel. The agent is a normal apphost app (survives
    /// detach/reload); its briefing is stamped as `AGENTS.md` in a dedicated
    /// working directory, which opencode reads on startup.
    fn open_assistant(&mut self) {
        let Some((command, args)) =
            crate::assistant::resolve_agent(self.cfg.assistant_command.as_deref(), &self.cfg.assistant_args)
        else {
            crate::dbg_log(&format!(
                "assistant: '{}' not found (install it, or set assistant_command in config.toml)",
                crate::assistant::DEFAULT_AGENT
            ));
            // Point the user at the AI category instead of failing silently.
            self.open_store();
            return;
        };
        let Some(dir) = crate::assistant::workdir() else { return };
        let host = self.power_label.trim().trim_end_matches('\u{25be}').trim().to_string();
        if let Err(e) = crate::assistant::write_briefing(&dir, &host, &self.systems) {
            crate::dbg_log(&format!("assistant: briefing write failed: {e}"));
        }
        crate::dbg_log(&format!(
            "assistant: starting '{command}' ({}) in {}",
            self.cfg.assistant_mode,
            dir.display()
        ));
        self.start_assistant(command, args, dir);
    }

    fn start_assistant(&mut self, command: String, args: Vec<String>, dir: std::path::PathBuf) {
        self.notice_lost_app_server();
        if self.between_servers() {
            self.launch_queue.push(Waiting::Assistant { command, args, dir });
            return;
        }
        // "panel": right-docked, full work height, 2/5 width (clamped readable).
        // "window": a regular floating window — the popped-out mode. Either way
        // it's a normal WM window, so the user can drag/resize/maximize it.
        let rect = if self.cfg.assistant_mode == "window" {
            let w = 84.min((self.w - 4).max(30));
            let h = 30.min((self.h - 4).max(8));
            Rect::new((self.w - w) / 2, ((self.h - h) / 2).max(1), w, h)
        } else {
            let panel_w = (self.w * 2 / 5).clamp(34.min(self.w), 70);
            Rect::new((self.w - panel_w).max(0), 1, panel_w, (self.h - 2).max(4))
        };
        let id = self.wm.add_window(ASSISTANT.into(), rect);
        let content = self.wm.get(id).unwrap().content_rect();
        match self.apphost.spawn(&command, &args, Some(&dir), content.w.max(1), content.h.max(1)) {
            Ok(app_id) => {
                self.app_keys.insert(id, ASSISTANT.into());
                self.contents.insert(id, WinContent::App(app_id));
                self.titles.push((id, ASSISTANT.into()));
                if self.simple {
                    self.sync_app_size(id);
                }
            }
            Err(e) => {
                crate::dbg_log(&format!("assistant: spawn '{command}' failed: {e}"));
                self.launch_queue.note_failed(ASSISTANT);
                self.wm.close(id);
            }
        }
    }

    /// Open (or re-focus) the Logs viewer window.
    fn open_logs(&mut self) {
        if let Some(id) = self.logs_win {
            if self.contents.contains_key(&id) {
                self.wm.unminimize(id);
                if let Some(WinContent::Logs(l)) = self.contents.get_mut(&id) {
                    l.reload();
                }
                return;
            }
        }
        let w = 100.min((self.w - 4).max(40));
        let h = 28.min((self.h - 4).max(10));
        let rect = Rect::new((self.w - w) / 2, 1, w, h);
        let id = self.wm.add_window("Logs".into(), rect);
        self.app_keys.insert(id, "Logs".into());
        self.contents.insert(id, WinContent::Logs(crate::logsview::LogsView::new()));
        self.titles.push((id, "Logs".into()));
        self.logs_win = Some(id);
    }

    /// `true` when the focused window hosts the logs viewer (keyboard routing).
    pub fn focused_is_logs(&self) -> bool {
        matches!(
            self.wm.focused().and_then(|id| self.contents.get(&id)),
            Some(WinContent::Logs(_))
        )
    }

    fn focused_logs_mut(&mut self) -> Option<&mut crate::logsview::LogsView> {
        let id = self.wm.focused()?;
        match self.contents.get_mut(&id)? {
            WinContent::Logs(l) => Some(l),
            _ => None,
        }
    }

    /// Text the client should put on the HOST terminal clipboard via OSC 52
    /// (one-shot; cleared on take).
    pub fn take_clipboard(&mut self) -> Option<String> {
        self.pending_clipboard.take()
    }

    fn open_filemanager(&mut self) {
        let root = self.picker_root();
        self.open_filemanager_root(root);
    }

    /// Open (or re-focus) the file manager rooted at `root`, then load thumbnails.
    fn open_filemanager_root(&mut self, root: std::path::PathBuf) {
        crate::dbg_log(&format!("open_filemanager_root: {}", root.display()));
        if let Some(id) = self.filemanager_win {
            if self.contents.contains_key(&id) {
                self.wm.unminimize(id);
                return;
            }
        }
        let w = 90.min((self.w - 4).max(40));
        let h = 30.min((self.h - 4).max(12));
        let rect = Rect::new((self.w - w) / 2, 2, w, h);
        let id = self.wm.add_window("Files".into(), rect);
        self.app_keys.insert(id, "Files".into());
        self.contents.insert(
            id,
            WinContent::FileManager(crate::filemanager::DynFileManager::new_local(root, self.cfg.default_apps.clone())),
        );
        self.titles.push((id, "Files".into()));
        self.filemanager_win = Some(id);
        self.refresh_fm_thumbnails();
    }

    /// Open the file manager rooted at an arbitrary directory (test support).
    #[doc(hidden)]
    pub fn open_filemanager_at(&mut self, dir: std::path::PathBuf) {
        // Replace any existing FM so the new root takes effect.
        if let Some(id) = self.filemanager_win.take() {
            self.contents.remove(&id);
            self.titles.retain(|(tid, _)| *tid != id);
            self.wm.close(id);
        }
        self.open_filemanager_root(dir);
    }

    /// Open (or re-focus) a remote file browser for the saved system `name`.
    /// Resolving the remote home blocks briefly (one capped ssh call); failures
    /// open nothing and log the reason.
    fn open_remote_files(&mut self, name: &str) {
        // Re-focus an existing browser for this system.
        if let Some((&id, _)) = self.remote_fms.iter().find(|(_, (n, _, _))| n == name) {
            if self.contents.contains_key(&id) {
                self.wm.unminimize(id);
                return;
            }
        }
        let Some(sys) = self.systems.iter().find(|s| s.name == name).cloned() else {
            crate::dbg_log(&format!("rfiles: unknown system '{name}'"));
            return;
        };
        crate::dbg_log(&format!("rfiles: opening {} ({})", sys.name, sys.host));
        let fs = crate::fileops::SshFs::new(sys.host.clone(), sys.port);
        let Some(home) = fs.remote_home() else {
            crate::dbg_log(&format!(
                "rfiles: {} unreachable (no key auth / offline) — set it up via Systems → Add Remote",
                sys.host
            ));
            return;
        };
        let w = 90.min((self.w - 4).max(40));
        let h = 30.min((self.h - 4).max(12));
        let rect = Rect::new((self.w - w) / 2, 2, w, h);
        let title = format!("Files on {}", sys.name);
        let id = self.wm.add_window(title.clone(), rect);
        self.app_keys.insert(id, title.clone());
        self.contents.insert(
            id,
            WinContent::FileManager(crate::filemanager::DynFileManager::new_remote(
                sys.host.clone(),
                sys.port,
                home,
                self.cfg.default_apps.clone(),
            )),
        );
        self.titles.push((id, title));
        self.remote_fms.insert(id, (sys.name.clone(), sys.host, sys.port));
    }

    /// The ssh backend of the focused file-manager window (`None` = local).
    fn focused_fm_backend(&self) -> FmBackend {
        let id = self.wm.focused()?;
        self.remote_fms.get(&id).map(|(_, target, port)| (target.clone(), *port))
    }

    /// `true` when the focused window hosts the file manager.
    pub fn focused_is_filemanager(&self) -> bool {
        matches!(
            self.wm.focused().and_then(|id| self.contents.get(&id)),
            Some(WinContent::FileManager(_))
        )
    }

    /// `true` when the focused file manager has a text overlay open (new-folder /
    /// rename), so the client forwards typed characters as overlay input.
    pub fn filemanager_editing(&self) -> bool {
        matches!(
            self.wm.focused().and_then(|id| self.contents.get(&id)),
            Some(WinContent::FileManager(f)) if f.is_editing()
        )
    }

    /// Whether the focused file manager has its context (right-click) menu
    /// open; the client redirects Up/Down/Enter/Esc to the menu instead of
    /// normal navigation while this is true.
    pub fn filemanager_context(&self) -> bool {
        matches!(
            self.wm.focused().and_then(|id| self.contents.get(&id)),
            Some(WinContent::FileManager(f))
                if matches!(f.overlay(), Some(crate::filemanager::Overlay::Context { .. }))
        )
    }

    /// Alias kept for integration-test readability.
    #[doc(hidden)]
    pub fn focused_fm_context_open_for_test(&self) -> bool {
        self.filemanager_context()
    }

    fn focused_filemanager_mut(&mut self) -> Option<&mut crate::filemanager::DynFileManager> {
        let id = self.wm.focused()?;
        match self.contents.get_mut(&id)? {
            WinContent::FileManager(f) => Some(f),
            _ => None,
        }
    }

    /// Paste into the focused file manager. Same backend → the manager's own
    /// clipboard; different backend (local↔remote) → background `scp -r`.
    fn fm_paste(&mut self) {
        let dest_backend = self.focused_fm_backend();
        let cross = match (&self.transfer, &dest_backend) {
            (Some((src, _)), dst) => src != dst,
            (None, _) => false,
        };
        if !cross {
            if let Some(f) = self.focused_filemanager_mut() {
                f.paste();
            }
            return;
        }
        let Some((source, paths)) = self.transfer.clone() else { return };
        let Some(f) = self.focused_filemanager_mut() else { return };
        let cwd = f.cwd().to_path_buf();
        // Build one scp invocation per path; remote↔remote uses scp -3 (via us).
        let mut cmds: Vec<Vec<String>> = Vec::new();
        for p in &paths {
            // `None` is handled by the non-cross path.
            cmds.extend(scp_args(source.as_ref(), dest_backend.as_ref(), p, &cwd));
        }
        f.set_status(format!("transferring {} item(s) in the background (scp)…", cmds.len()));
        crate::dbg_log(&format!("scp transfer: {} item(s) → {}", cmds.len(), cwd.display()));
        std::thread::spawn(move || {
            for args in cmds {
                crate::dbg_log(&format!("scp {}", args.join(" ")));
                match std::process::Command::new("scp")
                    .args(&args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                {
                    Ok(st) if st.success() => crate::dbg_log("scp: ok"),
                    Ok(st) => crate::dbg_log(&format!("scp: FAILED ({st}) — args: {}", args.join(" "))),
                    Err(e) => crate::dbg_log(&format!("scp: could not run: {e}")),
                }
            }
        });
    }

    /// Open (or re-focus) the activity-monitor window, then immediately refresh
    /// its row list so the user sees live data on first render.
    fn open_activity(&mut self) {
        if let Some(id) = self.activity_win {
            if self.contents.contains_key(&id) {
                self.wm.unminimize(id);
                self.refresh_activity();
                return;
            }
        }
        let w = 84.min((self.w - 4).max(40));
        let h = 22.min((self.h - 4).max(10));
        let rect = Rect::new((self.w - w) / 2, 2, w, h);
        let id = self.wm.add_window("Activity Monitor".into(), rect);
        self.app_keys.insert(id, "Activity".into());
        self.contents.insert(id, WinContent::Activity(Activity::new()));
        self.titles.push((id, "Activity Monitor".into()));
        self.activity_win = Some(id);
        self.refresh_activity();
    }

    /// `true` when the focused window hosts the activity monitor.
    pub fn focused_is_activity(&self) -> bool {
        matches!(
            self.wm.focused().and_then(|id| self.contents.get(&id)),
            Some(WinContent::Activity(_))
        )
    }

    /// `true` when the activity monitor's kill-confirm overlay is up; the
    /// client uses this to route Enter / Esc / y / n to the panel.
    pub fn activity_confirming(&self) -> bool {
        self.focused_activity()
            .map(|a| a.has_pending_kill())
            .unwrap_or(false)
    }

    fn focused_activity_mut(&mut self) -> Option<&mut Activity> {
        let id = self.wm.focused()?;
        match self.contents.get_mut(&id)? {
            WinContent::Activity(a) => Some(a),
            _ => None,
        }
    }

    fn focused_activity(&self) -> Option<&Activity> {
        let id = self.wm.focused()?;
        match self.contents.get(&id)? {
            WinContent::Activity(a) => Some(a),
            _ => None,
        }
    }

    /// Rebuild the activity monitor's row list from the current `AppHost`.
    /// Called every frame so the table stays live — but only does any work when
    /// the panel is actually *visible*. Probing every hosted app each frame is
    /// costly (`apphost_dims` clones a whole app grid via `snapshot`), so we must
    /// not pay it when the rows aren't on screen: otherwise every render —
    /// including each step of a window drag — stalls behind N full grid copies,
    /// which is what makes dragging feel sticky/jerky. A minimized panel (skipped
    /// by `build_frame`), or a non-focused one in simple mode (hidden by
    /// `build_frame_simple`), counts as not visible.
    pub fn refresh_activity(&mut self) {
        let win = match self.activity_win {
            Some(id)
                if matches!(self.contents.get(&id), Some(WinContent::Activity(_)))
                    && self.wm.get(id).is_some_and(|w| {
                        !w.minimized && (!self.simple || self.wm.focused() == Some(id))
                    }) =>
            {
                id
            }
            _ => return,
        };
        let entries: Vec<crate::apphost::AppListEntry> = self
            .apphost
            .list()
            .into_iter()
            .map(|id| {
                let alive = self.apphost.is_alive(id);
                let pid = self.apphost.pid(id);
                let age_secs = self
                    .apphost
                    .spawn_time(id)
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(0);
                let (cols, rows) = self.apphost_dims(id);
                let (cmd, args) = self.apphost_launch_cmd(id);
                crate::apphost::AppListEntry {
                    app: id.0,
                    cmd,
                    args,
                    pid,
                    cols,
                    rows,
                    age_secs,
                    alive,
                    meta: Vec::new(),
                    title: None,
                    cwd: None,
                }
            })
            .collect();
        if let Some(WinContent::Activity(a)) = self.contents.get_mut(&win) {
            a.set_rows(entries);
        }
    }

    /// Recover the launch command + args for `id` via the `AppHost` trait's
    /// own `launch_cmd` (both `LocalAppHost` and `RemoteAppHost` track it);
    /// empty strings when the host has no record (e.g. an unknown id).
    fn apphost_launch_cmd(&self, id: AppId) -> (String, Vec<String>) {
        if let Some((cmd, args)) = self.apphost.launch_cmd(id) {
            (cmd, args)
        } else {
            (String::new(), Vec::new())
        }
    }

    fn apphost_dims(&self, id: AppId) -> (i32, i32) {
        if let Some(snap) = self.apphost.snapshot(id) {
            (snap.width(), snap.height())
        } else {
            (0, 0)
        }
    }

    /// The cwd of the focused file manager (for launching an app in-place).
    fn focused_fm_cwd(&self) -> Option<std::path::PathBuf> {
        match self.wm.focused().and_then(|id| self.contents.get(&id)) {
            Some(WinContent::FileManager(f)) => Some(f.cwd().to_path_buf()),
            _ => None,
        }
    }

    /// Turn a pending [`FileManagerAction`] from the focused file manager into a
    /// real effect: open the builtin image viewer, or launch a TUI app in the
    /// file manager's current directory.
    fn drain_fm_action(&mut self) {
        // Compute everything that borrows `self` immutably first, so the
        // subsequent `&mut self` calls (open_image / launch_in) don't conflict.
        let action = self.focused_filemanager_mut().and_then(|f| f.take_action());
        let cwd = self.focused_fm_cwd();
        match action {
            Some(crate::filemanager::FileManagerAction::OpenImage(path)) => {
                crate::dbg_log(&format!("fm action: OpenImage {}", path.display()));
                self.open_image(path.to_string_lossy().to_string());
            }
            Some(crate::filemanager::FileManagerAction::RunApp { command, args }) => {
                crate::dbg_log(&format!("fm action: RunApp {}", command));
                let name = args
                    .last()
                    .and_then(|a| a.rsplit('/').next())
                    .unwrap_or(&command)
                    .to_string();
                self.launch_in(name, command, args, cwd, false);
            }
            None => {}
        }
    }

    /// Turn a pending [`DesktopAction`] from the desktop model into a real effect:
    /// open a folder in Files, open an image, launch an app for a file, run a pin,
    /// or unpin a shortcut. Mirrors [`drain_fm_action`](Self::drain_fm_action).
    fn drain_desktop_action(&mut self) {
        // Take the action first so the desktop borrow is dropped before the
        // subsequent `&mut self` effect calls.
        let action = self.desktop.take_action();
        match action {
            Some(crate::desktop::DesktopAction::Open(path)) => {
                crate::dbg_log(&format!("desktop action: Open {}", path.display()));
                let is_dir = path.is_dir();
                match crate::openwith::resolve(&path, is_dir, &self.cfg.default_apps) {
                    crate::openwith::OpenAction::Navigate => self.open_filemanager_root(path),
                    crate::openwith::OpenAction::Builtin("@image") => {
                        self.open_image(path.to_string_lossy().to_string());
                    }
                    crate::openwith::OpenAction::Builtin(_) => {}
                    crate::openwith::OpenAction::RunApp { command, args } => {
                        let name = args
                            .last()
                            .and_then(|a| a.rsplit('/').next())
                            .unwrap_or(&command)
                            .to_string();
                        let cwd = path.parent().map(|p| p.to_path_buf());
                        self.launch_in(name, command, args, cwd, false);
                    }
                    crate::openwith::OpenAction::OpenWithMenu => {}
                }
            }
            Some(crate::desktop::DesktopAction::Run { command, args }) => {
                crate::dbg_log(&format!("desktop action: Run {}", command));
                self.launch_entry(AppEntry {
                    name: command.clone(),
                    command,
                    args,
                    category: None,
                    requires_cwd: None,
                    cwd: None,
                    cli: None,
                    warn: None,
                });
            }
            Some(crate::desktop::DesktopAction::Unpin(cmd)) => {
                crate::dbg_log(&format!("desktop action: Unpin {}", cmd));
                self.cfg.desktop_pins.retain(|p| p.command != cmd);
                let _ = self.cfg.save();
                self.reload_desktop();
            }
            None => {}
        }
    }

    /// Right-click on the desktop: open a context (icon) or empty-desktop menu,
    /// but only for clicks that fall through to the desktop (no window hit).
    fn handle_desktop_right(&mut self, p: Point) {
        if self.cfg.desktop_enabled && self.window_at_is_none(p) {
            self.desktop.right_click(p);
        }
    }

    /// Commit the desktop's rename / new-folder overlay, reloading on success.
    fn desktop_commit(&mut self) {
        if self.desktop.overlay_commit() {
            self.reload_desktop();
        }
    }

    /// Enter on a store row: launch the app if installed, else install it (the
    /// install command runs visibly in a new shell window).
    fn store_activate(&mut self) {
        let app = self.focused_store_mut().and_then(|s| s.selected_app());
        let Some(app) = app else { return };
        if let Some(program) = crate::catalog::command_of(app) {
            // Coding agents (flagged, or in the AI category) prompt for a dir.
            let requires_cwd = crate::catalog::recipe(&app.name).map(|r| r.requires_cwd).unwrap_or(false)
                || app.category == "AI";
            // CLI-flagged apps get the same `sh -lc … --help; exec $SHELL` wrapper
            // as launcher-driven launches (see `cli_wrap` / `launch_entry`).
            let (command, args) = if app.cli { cli_wrap(&program, &[]) } else { (program, Vec::new()) };
            self.launch_maybe_cwd(app.name.clone(), command, args, requires_cwd, None);
        } else {
            // Run the install visibly, then drop into a shell so the output (and
            // any errors) stay on screen. Closing the window triggers a $PATH
            // re-scan + launcher rebuild (see `reap_dead`).
            let cmd = store::install_command(app);
            let wrapped = format!(
                "{cmd}; echo; echo '── install finished — close this window (✕) to refresh ──'; exec \"$SHELL\""
            );
            self.launch(format!("install: {}", app.name), "sh".into(), vec!["-lc".into(), wrapped]);
        }
    }

    /// Activate a launcher entry: open the store/settings for the pinned tuiui
    /// actions, otherwise spawn the app (prompting for a working directory when
    /// the entry is flagged `requires_cwd` and has no fixed `cwd`).
    fn launch_entry(&mut self, e: AppEntry) {
        match e.command.as_str() {
            "@store" => self.open_store(),
            "@settings" => self.open_settings(),
            "@files" => self.open_filemanager(),
            "@logs" => self.open_logs(),
            "@rfiles" => {
                if let Some(name) = e.args.first().cloned() {
                    self.open_remote_files(&name);
                }
            }
            "@activity" => self.open_activity(),
            "@image" => { if let Some(p) = e.args.first().cloned() { self.open_image(p); } }
            _ => {
                let cli = e.cli.unwrap_or(false);
                let requires_cwd = e.requires_cwd.unwrap_or(false);
                if let Some(message) = e.warn {
                    // A warn-flagged entry (e.g. the Claude Code "skip
                    // permissions" variant) opens the modal first instead of
                    // launching; `LaunchWarnYes` replays the exact same launch
                    // via `launch_resolved`.
                    self.launch_warn.open(
                        crate::launchwarn::PendingLaunch {
                            name: e.name,
                            command: e.command,
                            args: e.args,
                            cli,
                            requires_cwd,
                            cwd: e.cwd,
                        },
                        message,
                    );
                } else {
                    self.launch_resolved(e.name, e.command, e.args, cli, requires_cwd, e.cwd);
                }
            }
        }
    }

    /// The tail of `launch_entry`'s default arm: apply the CLI
    /// help-then-shell wrapper (if flagged) and hand off to
    /// `launch_maybe_cwd`. Shared by the direct launch path and the
    /// launch-warning dialog's confirm action, so a warned launch proceeds
    /// exactly as it would have without the prompt.
    fn launch_resolved(&mut self, name: String, command: String, args: Vec<String>, cli: bool, requires_cwd: bool, cwd: Option<String>) {
        // CLI-flagged apps launch through the `sh -lc … --help; exec $SHELL`
        // wrapper instead of the bare binary (see `cli_wrap`); the window
        // title still shows the app name, and `requires_cwd`/`cwd` keep
        // working since the shell itself starts in the picked directory.
        let (command, args) = if cli { cli_wrap(&command, &args) } else { (command, args) };
        self.launch_maybe_cwd(name, command, args, requires_cwd, cwd)
    }

    /// Spawn a new PTY-backed window.
    ///
    /// If spawning fails, the window is removed, no dock entry is added and a
    /// line on the desktop names the app.
    fn launch(&mut self, name: String, command: String, args: Vec<String>) {
        self.launch_in(name, command, args, None, false);
    }

    /// Open a new shell window (the dock "+" button / quick-launch). Uses `$SHELL`
    /// (falling back to the user's login shell from passwd); the window groups
    /// under the "Shell" app key.
    fn open_shell(&mut self) {
        let shell = crate::usershell::shell_command(
            std::env::var("SHELL").ok(),
            crate::usershell::login_shell,
        );
        crate::dbg_log(&format!("open_shell shell={}", shell));
        self.launch("Shell".into(), shell, Vec::new());
    }

    /// Spawn a new PTY-backed window, starting the child in `cwd` (or the user's
    /// home when `None`).
    fn launch_in(&mut self, name: String, command: String, args: Vec<String>, cwd: Option<std::path::PathBuf>, maximized: bool) {
        self.open_app(Launch { name, command, args, cwd, maximized, answers: Vec::new(), answer_timeout: 0, token: None });
    }

    /// Open an app window, or keep the launch while no app server can take it.
    fn open_app(&mut self, launch: Launch) {
        self.notice_lost_app_server();
        if self.between_servers() {
            crate::dbg_log(&format!("launch {}: waits for the next app server", launch.name));
            self.launch_queue.push(Waiting::App(launch));
            return;
        }
        let Launch { name, command, args, cwd, maximized, answers, answer_timeout, token } = launch;
        crate::dbg_log(&format!("launch {} cmd={}", name, command));
        // Cascade new windows with a generous offset so each one is clearly
        // visible (not buried under the previous window), clamped so the whole
        // window stays on-screen within the work area.
        let n = self.titles.len() as i32;
        // Default large enough that demanding apps (e.g. btop needs 80×24
        // content → 82×26 outer) fit without complaint, clamped to the screen.
        let win_w = 84.min((self.w - 4).max(20));
        let win_h = 30.min((self.h - 4).max(6));
        let max_x = (self.w - win_w - 1).max(0);
        let max_y = (self.h - 1 - win_h).max(1); // keep above the dock row
        let x = (2 + n * 6).min(max_x);
        let y = (2 + n * 3).min(max_y);
        let rect = Rect::new(x, y, win_w, win_h);
        let id = self.wm.add_window(name.clone(), rect);
        // Optionally open maximized (fills the work area) before sizing the PTY.
        if self.cfg.launch_maximized || maximized {
            self.wm.maximize_toggle(id);
        }
        let content = self.wm.get(id).unwrap().content_rect();
        match self.apphost.spawn(&command, &args, cwd.as_deref(), content.w.max(1), content.h.max(1)) {
            Ok(app_id) => {
                if let Some(t) = &token {
                    // Keep the token with the window (its WinMeta) and answer
                    // LaunchResult with the app that now exists. It may exit at
                    // any moment after this; the number/pid are still correct.
                    self.window_tokens.insert(id, t.clone());
                    let pid = self.apphost.pid(app_id);
                    self.launch_records.record(t, Some(app_id.0), pid, None);
                }
                self.app_keys.insert(id, name.clone());
                self.contents.insert(id, WinContent::App(app_id));
                self.titles.push((id, name));
                self.auto_tile_if_enabled();
                if self.simple {
                    self.sync_app_size(id);
                }
                // `--answer` rules: pending until they fire, time out, or the
                // person types into the app. Off unless asked for; no built-ins.
                if !answers.is_empty() {
                    let secs = crate::autoanswer::timeout_secs(answer_timeout);
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
                    crate::dbg_log(&format!("autoanswer: {} rule(s) pending for window {id:?}", answers.len()));
                    let mut rules = Vec::with_capacity(answers.len());
                    for spec in answers {
                        rules.push(crate::autoanswer::AnswerRule::new(spec, deadline));
                    }
                    self.auto_answers.insert(id, rules);
                }
            }
            Err(e) => {
                crate::dbg_log(&format!("launch {name}: failed: {e}"));
                if let Some(t) = &token {
                    self.launch_records.record(t, None, None, Some(e.to_string()));
                }
                self.launch_queue.note_failed(&name);
                self.wm.close(id);
            }
        }
    }

    /// Whether `p` is more than half the screen *vertically* away from the last
    /// cursor position — a physically impossible single-event jump that indicates
    /// a spurious terminal mouse report. (Vertical only: the observed bad reports
    /// teleport to the bottom row, and horizontal jumps are legit — e.g. clicking
    /// the far-left brand then the far-right power button on the menubar. Off-
    /// screen horizontal motion is handled by `wm::move_to` clamping instead.)
    fn is_spurious_jump(&self, p: Point) -> bool {
        (p.y - self.cursor.y).abs() > self.h / 2
    }

    /// Route a mouse event through dock hit-testing then the WM input router.
    fn handle_mouse(&mut self, kind: MouseKind, p: Point) {
        // The help overlay is modal: any click dismisses it.
        if kind == MouseKind::Down && self.help_open {
            self.help_open = false;
            return;
        }

        // The post-update compat dialog is the topmost modal of all: nothing
        // else reacts until the user picks "keep apps" or "restart app server".
        if kind == MouseKind::Down && self.compat_dialog {
            let (keep, restart) = compat_dialog_buttons(self.w, self.h);
            if restart.contains(p) {
                self.restart_apphost();
            } else if keep.contains(p) || !compat_dialog_rect(self.w, self.h).contains(p) {
                self.keep_apps();
            }
            return;
        }

        // The dock context menu captures the next click: a row applies its
        // action; anywhere else dismisses (consuming the click, like the
        // other transient menus).
        if kind == MouseKind::Down && self.dock_ctx.is_some() {
            if let Some((id, ax)) = self.dock_ctx.take() {
                let row = (0..DOCK_CTX_ROWS.len())
                    .find(|&i| dock_ctx_row_rect(ax, self.w, self.h, i).contains(p));
                match row {
                    Some(0) => self.wm.minimize(id),
                    Some(1) => {
                        self.wm.unminimize(id);
                        self.wm.maximize_toggle(id);
                        self.sync_app_size(id);
                    }
                    Some(2) => self.request_close(id),
                    Some(3) => {
                        // Reset: centre at half the work area's width/height —
                        // the rescue hatch for a mis-sized or stranded window.
                        self.wm.unminimize(id);
                        let work = self.wm.work_area();
                        let (nw, nh) = ((work.w / 2).max(20), (work.h / 2).max(5));
                        self.wm.move_to(id, work.x + (work.w - nw) / 2, work.y + (work.h - nh) / 2);
                        self.wm.resize_to(id, nw, nh);
                        self.sync_app_size(id);
                    }
                    _ => {}
                }
            }
            return;
        }

        // The power menu (dropdown / confirm dialog) is modal while open: route
        // the click to it and act on a confirmed choice.
        if kind == MouseKind::Down && self.power_menu.is_open() {
            match self.power_menu.on_click(p, self.w, self.h, &self.systems) {
                PowerClick::Act(outcome) => self.apply_power_outcome(outcome),
                PowerClick::Consumed => {}
            }
            return;
        }

        // The confirm-close dialog is modal while open: route the click to it and
        // close the window if confirmed.
        if kind == MouseKind::Down && self.confirm_close.is_open() {
            match self.confirm_close.on_click(p, self.w, self.h) {
                Some(CloseAction::Detach(id)) => self.detach(id),
                Some(CloseAction::Kill(id)) => {
                    // Refuse the kill when the seat cannot be disabled:
                    // a killed-but-enabled seat is restarted (tsk-cednkh).
                    if self.disable_seat_for_window(id) {
                        self.close(id, CloseCause::ConfirmClick);
                    }
                }
                Some(CloseAction::Cancel) | None => {}
            }
            return;
        }

        // The launch-warning dialog is modal while open: route the click to it
        // and run the pending launch if confirmed.
        if kind == MouseKind::Down && self.launch_warn.is_open() {
            if let Some(l) = self.launch_warn.on_click(p, self.w, self.h) {
                self.launch_resolved(l.name, l.command, l.args, l.cli, l.requires_cwd, l.cwd);
            }
            return;
        }

        // The working-directory picker captures clicks while open: a click on a
        // row selects + expands it; a click outside the box cancels.
        if kind == MouseKind::Down && self.dirpicker.is_some() {
            let (w, h) = (self.w, self.h);
            let hit = self.dirpicker.as_ref().and_then(|d| d.row_at(p, w, h));
            match hit {
                Some(i) => {
                    if let Some(d) = self.dirpicker.as_mut() {
                        d.select(i);
                        d.expand();
                    }
                }
                None => self.dirpicker = None,
            }
            return;
        }

        // An open launcher captures all clicks/moves: in Menu mode a move flies
        // out the hovered submenu and a click descends/launches; in Spotlight a
        // click launches the hit row. Nothing leaks through to window routing.
        if self.launcher.is_open() {
            match (self.launcher.mode(), kind) {
                (Some(crate::launcher::LauncherMode::Menu), MouseKind::Drag) => {
                    self.launcher.hover(p);
                    return;
                }
                (Some(crate::launcher::LauncherMode::Menu), MouseKind::Down) => {
                    if let Some(app) = self.launcher.click(p) {
                        self.launcher.close();
                        self.launch_entry(app);
                    } else if !self.launcher.point_in_menu(p) {
                        self.launcher.close();
                    }
                    return;
                }
                (Some(crate::launcher::LauncherMode::Menu), _) => return,
                (Some(crate::launcher::LauncherMode::Spotlight), MouseKind::Down) => {
                    let rendered = self.launcher.render(self.w, self.h);
                    let hit = rendered
                        .items
                        .into_iter()
                        .find(|(_, r)| r.contains(p))
                        .map(|(entry, _)| entry);
                    self.launcher.close();
                    if let Some(entry) = hit {
                        self.launch_entry(entry);
                    }
                    return;
                }
                _ => {}
            }
        }

        // An open tray popover captures the next click: apply its intent, or
        // dismiss when the click misses every hot-zone.
        if kind == MouseKind::Down && self.tray.open().is_some() {
            let rendered = { let st = self.tray_state.read().unwrap(); self.tray.render(self.w, self.h, &st) };
            if let Some(intent) = self.tray.on_popover_click(p, &rendered) {
                self.apply_intent(intent);
                return;
            }
            self.tray.close();
            return;
        }

        // Menubar brand opens the launcher dropdown; quit button, tray segments,
        // and dock clicks are checked before normal window routing.
        if kind == MouseKind::Down {
            if menubar_mode_region().contains(p) {
                self.launcher.close();
                self.power_menu.close();
                self.toggle_simple();
                return;
            }
            if menubar_assistant_region().contains(p) {
                self.launcher.close();
                self.power_menu.close();
                self.toggle_assistant();
                return;
            }
            if menubar_brand_region().contains(p) {
                self.power_menu.close();
                self.launcher.toggle_menu();
                return;
            }
            if menubar_power_region(self.w, &self.power_label).contains(p) {
                self.launcher.close();
                self.power_menu.toggle();
                return;
            }
            let segs = self.tray_segments_now();
            if self.tray.on_menubar_click(p, &segs) {
                return;
            }

            // If a dock group popup is open, hit-test it first (modal for
            // clicks while it is showing). A click on a row focuses that
            // window; a click anywhere else dismisses the popup.
            if self.dock_popup.is_some() {
                let popup_rows = self.dock_popup_rows();
                let (_layers, row_rects) = self.render_popup_for_hit_test(&popup_rows);
                for (win_id, row_rect) in &row_rects {
                    if row_rect.contains(p) {
                        let id = *win_id;
                        self.dock_popup = None;
                        self.wm.unminimize(id);
                        if self.simple { self.sync_app_size(id); }
                        return;
                    }
                }
                // Click outside popup → dismiss it, then continue normal routing
                self.dock_popup = None;
                return;
            }

            // The bottom-left "+" button opens a new shell window.
            if crate::chrome::dock_new_shell_region(self.h).contains(p) {
                self.dock_popup = None;
                self.open_shell();
                return;
            }

            let items = self.dock_items();
            for (idx, r) in self.dock_regions() {
                if r.contains(p) {
                    match &items[idx].kind {
                        DockKind::Single(id) => {
                            let id = *id;
                            self.dock_popup = None;
                            self.wm.unminimize(id);
                            if self.simple { self.sync_app_size(id); }
                        }
                        DockKind::Group(key, _) => {
                            let key = key.clone();
                            self.dock_popup = if self.dock_popup.as_deref() == Some(key.as_str()) {
                                None
                            } else {
                                Some(key)
                            };
                        }
                    }
                    return;
                }
            }
        }
        // An open desktop menu floats above the windows: a left press first tries
        // a menu item, else dismisses the menu, before any window routing.
        if kind == MouseKind::Down && self.cfg.desktop_enabled && self.desktop.overlay().is_some() {
            self.handle_desktop_menu_click(p);
            return;
        }

        // A desktop drag in progress captures motion + release (the icon drag is
        // tracked inside the desktop model, separate from window `self.drag`).
        if self.desktop.dragging() {
            match kind {
                MouseKind::Drag => {
                    self.desktop.drag_to(p);
                    return;
                }
                MouseKind::Up => {
                    if self.desktop.end_drag(p) {
                        self.persist_desktop_positions();
                    }
                    return;
                }
                MouseKind::Down | MouseKind::Move => {}
            }
        }

        // Minimized windows are hidden, so they never receive mouse events.
        let windows: Vec<_> = self
            .wm
            .z_ordered()
            .into_iter()
            .filter(|w| !w.minimized)
            .cloned()
            .collect();
        let action = route_mouse(kind, p, &windows, self.drag);
        // A left press that hits no window and no chrome falls through to the
        // desktop: begin a drag on an icon (which also selects it), else clear
        // the selection. A plain press-without-move still leaves the icon
        // selected; a drag moves + persists.
        if self.cfg.desktop_enabled
            && matches!(action, Action::None)
            && self.drag.is_none()
            && kind == MouseKind::Down
        {
            match self.desktop.icon_at(p) {
                Some(_) => self.desktop.begin_drag(p),
                None => self.desktop.click(p, false),
            }
            return;
        }
        self.exec(action, p);
    }

    /// A click while a desktop context / desktop menu is open: act on the menu
    /// item under `p`, or dismiss the menu if the click missed it.
    fn handle_desktop_menu_click(&mut self, p: Point) {
        let item = self.desktop.menu_item_at(p);
        let idx = self.desktop.context_idx();
        match item {
            Some(crate::desktop::DesktopMenuItem::Open) => {
                self.desktop.cancel_overlay();
                if let Some(i) = idx {
                    let r = self.desktop.tile_rect(self.desktop.icons()[i].cell);
                    self.desktop.double_click(Point::new(r.x + 1, r.y));
                    self.drain_desktop_action();
                }
            }
            Some(crate::desktop::DesktopMenuItem::OpenWith) => self.desktop.cancel_overlay(),
            Some(crate::desktop::DesktopMenuItem::Rename) => {
                if let Some(i) = idx {
                    self.desktop.begin_rename(i);
                }
            }
            Some(crate::desktop::DesktopMenuItem::Trash) => {
                if self.desktop.trash_selection() {
                    self.reload_desktop();
                }
            }
            Some(crate::desktop::DesktopMenuItem::Unpin) => {
                let cmd = idx.and_then(|i| self.desktop.icon_command(i));
                self.desktop.cancel_overlay();
                if let Some(cmd) = cmd {
                    self.cfg.desktop_pins.retain(|p| p.command != cmd);
                    let _ = self.cfg.save();
                    self.reload_desktop();
                }
            }
            Some(crate::desktop::DesktopMenuItem::NewFolder) => self.desktop.begin_new_folder(),
            Some(crate::desktop::DesktopMenuItem::CleanUp) => {
                self.desktop.cancel_overlay();
                self.desktop.clean_up();
                self.persist_desktop_positions();
            }
            None => self.desktop.cancel_overlay(),
        }
    }

    /// Forget the drag in progress, if any; windows stay where they are.
    fn end_drag(&mut self) {
        self.drag = None;
        self.drag_start = None;
        self.drag_from = None;
        self.drag_armed = false;
        self.drag_preview = None;
    }

    /// Execute a resolved [`Action`] against the window manager and app state.
    fn exec(&mut self, action: Action, p: Point) {
        match action {
            Action::BeginMove(id) => {
                self.wm.raise(id);
                let w = self.wm.get(id).unwrap();
                let r = w.rect;
                // A maximized window hands over the tile it had before that, not
                // the whole work area: what a second maximize would restore.
                self.drag_from = Some(match w.state {
                    WindowState::Maximized => w.before_max.unwrap_or((w.restore_rect, WindowState::Floating)),
                    state => (r, state),
                });
                self.drag = Some(Hit::Moving {
                    id,
                    grab_dx: p.x - r.x,
                    grab_dy: p.y - r.y,
                });
                self.drag_start = Some(p);
                self.drag_armed = false;
            }
            Action::BeginResize(id) => {
                self.wm.raise(id);
                self.drag = Some(Hit::Resizing { id });
                self.drag_start = Some(p);
                self.drag_armed = false;
            }
            Action::MoveTo { id, x, y } => {
                // Ignore sub-threshold motion so a plain click (or jitter) on a
                // titlebar never untiles/moves the window — only a real drag does.
                if !self.drag_armed {
                    let moved = self.drag_start
                        .map(|s| (p.x - s.x).abs() + (p.y - s.y).abs() >= DRAG_THRESHOLD)
                        .unwrap_or(true);
                    if !moved {
                        return;
                    }
                    self.drag_armed = true;
                }
                self.wm.move_to(id, x, y);
                // Show a target-cell highlight when the pointer nears an edge.
                let work = Rect::new(0, 1, self.w, self.h - 2);
                self.drag_preview = if self.cfg.snapping_enabled && near_edge(p, work, self.cfg.snap_threshold) {
                    let grid = self.grid();
                    let (row, col) = grid.cell_at(work, p);
                    Some(grid.cell_rect(work, row, col, self.cfg.tile_gap))
                } else {
                    None
                };
            }
            Action::ResizeTo { id, w, h } => {
                // Same drag threshold: a plain click on a window edge must not
                // resize/untile it; only a real drag does.
                if !self.drag_armed {
                    let moved = self.drag_start
                        .map(|s| (p.x - s.x).abs() + (p.y - s.y).abs() >= DRAG_THRESHOLD)
                        .unwrap_or(true);
                    if !moved {
                        return;
                    }
                    self.drag_armed = true;
                }
                let r = self.wm.get(id).unwrap().rect;
                self.wm.resize_to(id, w - r.x + 1, h - r.y + 1);
                self.sync_app_size(id);
            }
            Action::Close(id) => self.request_close(id),
            Action::Minimize(id) => self.wm.minimize(id),
            Action::ToggleMaximize(id) => {
                self.wm.maximize_toggle(id);
                self.sync_app_size(id);
            }
            Action::FocusAndForward { id, local } => {
                self.wm.raise(id);
                // The store handles content clicks (category/row/install); PTY apps
                // are keyboard-first for now, so raising is enough for them.
                let cr = self.wm.get(id).map(|w| w.content_rect());
                let mut store_activate = false;
                let mut settings_changed = false;
                let mut fm_clicked = false;
                let mut activity_kill: Option<u64> = None;
                if let Some(cr) = cr {
                    match self.contents.get_mut(&id) {
                        Some(WinContent::Store(s)) => store_activate = s.handle_click(local, cr.w, cr.h),
                        Some(WinContent::Settings(s)) => settings_changed = s.handle_click(local, cr.w, cr.h),
                        // The mouse path carries no modifiers, so a click is a plain
                        // single-select / toolbar-nav (Ctrl/Shift-select and
                        // double-click-to-open are keyboard-driven for v1).
                        // While the context menu is open it captures every click
                        // (item → act, elsewhere → dismiss) before normal FM
                        // click handling ever sees it.
                        Some(WinContent::FileManager(f)) => {
                            fm_clicked = if f.context_menu_open() {
                                f.context_menu_click(local, cr.w, cr.h)
                            } else {
                                f.handle_click(local, cr.w, cr.h, false, false)
                            };
                        }
                        Some(WinContent::Activity(a)) => activity_kill = a.handle_click(local, cr.w),
                        // A click inside an app's content area is the person taking
                        // over (tsk-4v3kbc item 2): record it as person input so
                        // pending --answer rules end exactly like typing. Apps with
                        // mouse reporting capture clicks earlier and record it
                        // themselves; this is the keyboard-first path.
                        Some(WinContent::App(aid)) => {
                            self.last_app_input.insert(*aid, std::time::Instant::now());
                        }
                        _ => {}
                    }
                }
                if let Some(app_id) = activity_kill {
                    self.log_stop(AppId(app_id), "the Activity Monitor");
                    self.apphost.kill(AppId(app_id));
                }
                if store_activate {
                    self.store_activate();
                }
                if settings_changed {
                    // A click can have armed an Updates action (Check / Install);
                    // fire it on the mouse path too, not just the keyboard one.
                    self.drain_settings_action();
                    self.sync_settings();
                }
                if fm_clicked {
                    self.drain_fm_action();
                }
            }
            Action::EndDrag => {
                // Only consider drop-to-snap if the drag actually moved (armed);
                // a plain titlebar click leaves a tiled window exactly as it was.
                if let (Some(Hit::Moving { id, .. }), true) = (self.drag, self.drag_armed) {
                    let work = Rect::new(0, 1, self.w, self.h - 2);
                    if self.cfg.snapping_enabled && near_edge(p, work, self.cfg.snap_threshold) {
                        let grid = self.grid();
                        let (row, col) = grid.cell_at(work, p);
                        // In auto-tile mode, dropping onto an occupied cell swaps
                        // the two windows; otherwise place into the target cell.
                        match self.window_in_cell(grid, row, col, id) {
                            Some(other) if self.cfg.auto_tile => {
                                if let Some(from) = self.drag_from {
                                    self.wm.swap_cells(id, other, from);
                                    self.sync_app_size(id);
                                    self.sync_app_size(other);
                                }
                            }
                            _ => {
                                self.wm.send_to_cell(id, grid, row, col, self.cfg.tile_gap);
                                self.sync_app_size(id);
                            }
                        }
                    }
                }
                self.end_drag();
            }
            Action::None => {}
        }
    }

    /// The configured tiling grid (clamped to 1..=6 on each axis).
    fn grid(&self) -> crate::geometry::Grid {
        crate::geometry::Grid {
            rows: self.cfg.grid_rows.clamp(1, 6),
            cols: self.cfg.grid_cols.clamp(1, 6),
        }
    }

    /// The id of a non-`except` window currently tiled in cell `(row, col)`.
    fn window_in_cell(&self, _grid: crate::geometry::Grid, row: u8, col: u8, except: WindowId) -> Option<WindowId> {
        self.wm
            .z_ordered()
            .into_iter()
            .find(|w| w.id != except && w.state == crate::window::WindowState::Tiled { row, col })
            .map(|w| w.id)
    }

    /// Re-tile all windows into the grid when auto-tile is on (called after a
    /// window opens, closes, or the screen resizes).
    fn auto_tile_if_enabled(&mut self) {
        if self.cfg.auto_tile {
            let grid = self.grid();
            self.wm.tile_all(grid, self.cfg.tile_gap);
            self.sync_all_app_sizes();
        }
    }

    /// Resize every window's hosted app to its current content rect (after a
    /// bulk re-tile).
    fn sync_all_app_sizes(&mut self) {
        let ids: Vec<WindowId> = self.wm.z_ordered().iter().map(|w| w.id).collect();
        for id in ids {
            self.sync_app_size(id);
        }
    }

    /// Tell the app instance for `id` to resize to match the window's current
    /// content rect (or the full work area when in simple mode and focused).
    fn sync_app_size(&mut self, id: WindowId) {
        let target = if self.simple && self.wm.focused() == Some(id) {
            self.simple_content_rect()
        } else if let Some(w) = self.wm.get(id) {
            w.content_rect()
        } else {
            return;
        };
        if let Some(WinContent::App(aid)) = self.contents.get(&id) {
            let aid = *aid;
            self.apphost.resize(aid, target.w.max(1), target.h.max(1));
        }
    }

    /// Kill a window's content, remove its dock entry, and close the WM window.
    /// Handle a close request from the titlebar ✕. App windows (whose close kills
    /// a running process) raise a modal confirm dialog first; built-in panels
    /// (Store / Settings / File Manager) close immediately.
    fn request_close(&mut self, id: WindowId) {
        if matches!(self.contents.get(&id), Some(WinContent::App(_))) {
            let title = self
                .titles
                .iter()
                .find(|(i, _)| *i == id)
                .map(|(_, t)| t.clone())
                .unwrap_or_default();
            self.confirm_close.open(id, title);
        } else {
            self.close(id, CloseCause::Panel);
        }
    }

    /// The log line of an app a person ends on screen. One that has ended
    /// already is only cleared away, which is no stop.
    fn log_stop(&mut self, aid: AppId, by: &str) {
        if self.apphost.is_alive(aid) {
            let cmd = self.apphost.launch_cmd(aid).map(|(c, _)| c).unwrap_or_default();
            let cmd = crate::stopask::plain(cmd.rsplit('/').next().unwrap_or(&cmd));
            crate::dbg_log(&format!("stop: {by}, confirmed on screen: app {} ({cmd})", aid.0));
        }
    }

    /// Detach from an app window: minimize it, the app keeps running. Not a
    /// close, so it is logged separately and never touches the close log.
    fn detach(&mut self, id: WindowId) {
        crate::dbg_log(&format!("detach window {id:?} (minimized, app kept)"));
        self.wm.minimize(id);
    }

    /// Close a window. The ONLY place a close is logged, once, with its cause.
    fn close(&mut self, id: WindowId, cause: CloseCause) {
        // An install window is kept alive (it `exec`s a shell after the install so
        // the output stays readable), so it never trips `reap_dead`; instead we
        // refresh here when the user closes it, so the new app appears immediately.
        let was_install = self
            .titles
            .iter()
            .any(|(i, t)| *i == id && t.starts_with("install:"));
        let mut line = format!("close window {id:?} cause={}", cause.token());
        if cause == CloseCause::AppExited {
            if let Some(WinContent::App(aid)) = self.contents.get(&id) {
                if let Some((cmd, _)) = self.apphost.launch_cmd(*aid) {
                    line.push_str(&format!(" cmd={cmd}"));
                }
            }
        }
        if was_install {
            line.push_str(" (install)");
        }
        crate::dbg_log(&line);
        self.close_log.push(line);
        if self.close_log.len() > CLOSE_LOG_CAP {
            self.close_log.remove(0);
        }
        if let Some(WinContent::App(aid)) = self.contents.remove(&id) {
            // An app server that is only out of reach keeps its apps.
            if cause != CloseCause::AppServerLost {
                if matches!(cause, CloseCause::ConfirmClick | CloseCause::ConfirmKey) {
                    self.log_stop(aid, "the close dialog");
                }
                self.apphost.kill(aid);
                self.apphost.remove(aid);
            }
        }
        if self.store_win == Some(id) {
            self.store_win = None;
        }
        if self.settings_win == Some(id) {
            self.settings_win = None;
        }
        if self.filemanager_win == Some(id) {
            self.filemanager_win = None;
        }
        if self.logs_win == Some(id) {
            self.logs_win = None;
        }
        if self.activity_win == Some(id) {
            self.activity_win = None;
        }
        self.remote_fms.remove(&id);
        self.titles.retain(|(i, _)| *i != id);
        self.app_keys.remove(&id);
        self.window_tokens.remove(&id);
        self.user_renamed.remove(&id);
        self.claude_renames.remove(&id);
        // Drop this window's `--answer` state. The pump only revisits windows
        // that still have pending rules, so an unmatched list left behind here
        // would otherwise never be cleaned up.
        self.auto_answers.remove(&id);
        self.auto_unmatched.remove(&id);
        // Close popup if its group no longer exists after this window closes.
        if let Some(ref key) = self.dock_popup.clone() {
            let still_has_group = self.app_keys.values().any(|k| k == key);
            if !still_has_group {
                self.dock_popup = None;
            }
        }
        self.wm.close(id);
        if was_install {
            self.refresh_installed_apps();
        }
        self.auto_tile_if_enabled();
    }

    /// Re-scan `$PATH` for newly-installed binaries and rebuild the launcher so a
    /// just-installed app appears without a daemon restart. Shared by `close`
    /// (install window dismissed) and `reap_dead` (install process exited).
    fn refresh_installed_apps(&mut self) {
        crate::catalog::refresh_installed();
        self.launcher = Launcher::new(Self::build_launcher_apps(&self.cfg, &self.systems));
    }

    // ── Frame builder ─────────────────────────────────────────────────────────

    /// Render the rename text-entry overlay over a window's titlebar row.
    ///
    /// Returns a single 1-row [`Layer`] at high z (2000) drawn over the title
    /// area of the window, showing the current buffer and a cursor block.
    fn render_rename_overlay(&self, win: &crate::window::Window, buf: &str) -> Vec<Layer> {
        let t = crate::theme::current();
        let r = win.rect;
        // Title area: skip the 2-cell left indent; leave room for control buttons.
        let btn_reserve = if r.w >= 9 { 9 } else { 4 };
        let title_start = r.x + 2;
        let title_w = (r.w - 2 - btn_reserve).max(1);
        let mut row = crate::buffer::CellBuffer::new(title_w, 1);
        // Fill background.
        row.fill(crate::cell::Cell { ch: ' ', fg: t.title_fg, bg: t.title_focus, attrs: Default::default() });
        // Draw the buffer text (truncated to fit).
        let display: String = buf.chars().take(title_w as usize).collect();
        for (i, ch) in display.chars().enumerate() {
            row.set(i as i32, 0, crate::cell::Cell { ch, fg: t.title_fg, bg: t.title_focus, attrs: Default::default() });
        }
        // Draw cursor block after the text.
        let cursor_x = display.chars().count().min((title_w - 1) as usize) as i32;
        row.set(cursor_x, 0, crate::cell::Cell { ch: ' ', fg: t.title_focus, bg: t.title_fg, attrs: Default::default() });
        vec![Layer { z: 2000, origin: Point::new(title_start, r.y), buf: row, opacity: 1.0, scissor: None }]
    }

    /// Build the [`Flags`](crate::protocol::Flags) the daemon sends with every
    /// frame: which overlay owns input, plus the daemon's client protocol
    /// version in `proto`.
    pub fn frame_flags(&self) -> crate::protocol::Flags {
        crate::protocol::Flags {
            proto: crate::protocol::CLIENT_PROTO,
            launcher_open: self.launcher_open(),
            spotlight_open: self.spotlight_open(),
            store_focused: self.focused_is_store(),
            settings_focused: self.focused_is_settings(),
            settings_editing: self.settings_editing(),
            dirpicker_open: self.dirpicker_open(),
            dirpicker_creating: self.dirpicker_creating(),
            help_open: self.help_open(),
            filemanager_focused: self.focused_is_filemanager(),
            filemanager_editing: self.filemanager_editing(),
            filemanager_context: self.filemanager_context(),
            desktop_editing: self.desktop_editing(),
            renaming: self.renaming(),
            confirm_close: self.confirm_close_open() || self.power_menu.confirm_open() || self.power_menu.system_dialog_open() || self.compat_dialog,
            confirm_close_nav: self.confirm_close_open() || self.power_menu.confirm_open() || self.compat_dialog,
            launch_warn: self.launch_warn_open(),
            power_editing: self.power_form_editing(),
            logs_focused: self.focused_is_logs(),
            activity_focused: self.focused_is_activity(),
            activity_confirming: self.activity_confirming(),
            detach: self.quit_requested(),
            reload: self.reload_requested(),
            app_area: self.app_mouse_area(),
            detach_reason: self.detach_reason(),
        }
    }

    /// Build a complete [`Frame`] from the current session state.
    ///
    /// The frame contains (bottom to top):
    /// 1. Window shadow + body layers for every open window (z-ordered).
    /// 2. The menubar layer (z = 1000).
    /// 3. The dock layer (z = 1000).
    ///
    /// The cursor is set to the last known mouse position.
    pub fn build_frame(&self) -> Frame {
        if self.simple {
            return self.build_frame_simple();
        }
        let mut layers: Vec<Layer> = Vec::new();
        let focused = self.wm.focused();

        // The desktop icon layer sits at z=0, beneath every window (z≥1).
        if self.cfg.desktop_enabled {
            let buf = self.desktop.render(self.w, self.h);
            layers.push(Layer { z: 0, origin: Point::new(0, 0), buf, opacity: 1.0, scissor: None });
        }

        for w in self.wm.z_ordered() {
            if w.minimized {
                continue; // hidden to the dock
            }
            let cr = w.content_rect();
            let mut content = self.contents.get(&w.id)
                .map(|c| c.render(self.apphost.as_ref(), cr.w, cr.h, Some(w.id) == focused))
                .unwrap_or_else(|| crate::buffer::CellBuffer::new(cr.w, cr.h));
            // The last row above the dock, if the window reaches below it.
            self.draw_input_notice(w.id, &mut content, cr.w, cr.h.min(self.h - 1 - cr.y));
            layers.extend(render_window(w, &content, Some(w.id) == focused, self.cfg.window_shadows));
        }

        // Drag-to-cell preview: a translucent highlight of the target cell,
        // above the windows but below the chrome.
        if let Some(r) = self.drag_preview {
            let t = crate::theme::current();
            let mut buf = crate::buffer::CellBuffer::new(r.w, r.h);
            let mut tint = t.accent;
            tint.a = 70; // translucent so the windows below show through
            buf.fill(crate::cell::Cell { ch: ' ', fg: crate::cell::Rgba::TRANSPARENT, bg: tint, attrs: Default::default() });
            layers.push(Layer { z: 900, origin: Point::new(r.x, r.y), buf, opacity: 1.0, scissor: None });
        }

        // Window rename overlay: draw the edit buffer over the target window's
        // titlebar row at high z (above the window chrome, below floating menus).
        if let Some((ren_id, ren_buf)) = &self.rename {
            if let Some(win) = self.wm.get(*ren_id) {
                layers.extend(self.render_rename_overlay(win, ren_buf));
            }
        }

        let app_name = focused
            .and_then(|id| self.titles.iter().find(|(i, _)| *i == id))
            .map(|(_, t)| t.clone())
            .unwrap_or_default();

        let segs = {
            let st = self.tray_state.read().unwrap();
            crate::tray::tray_segments(&st, self.w, self.power_label.chars().count() as i32, self.tray.notif_count())
        };
        layers.push(render_menubar(self.w, &app_name, &segs, false, &self.power_label));
        layers.push(render_dock(self.w, self.h, &self.dock_items()));
        layers.extend(self.render_dock_ctx());

        // The desktop context / rename menu floats above the windows (but below
        // the launcher / help overlays) on its own high-z layer.
        if self.cfg.desktop_enabled {
            if let Some(buf) = self.desktop.overlay_buffer(self.w, self.h) {
                layers.push(Layer { z: 850, origin: Point::new(0, 0), buf, opacity: 1.0, scissor: None });
            }
        }

        // From here on come the floating, panel-sized overlays (launcher, tray,
        // dir-picker, help, power menu). Record where they start so we can collect
        // their rects and suppress only the desktop icons they actually cover —
        // terminals draw the icon graphics over text, so an icon under a menu
        // would otherwise hide it. (Panel-sized layers give precise rects; the
        // full-screen desktop-overlay layer above is handled via overlay_rect().)
        let overlay_start = layers.len();
        layers.extend(self.launch_queue.render(self.w, self.h));

        // Dock group chooser popup (above dock, below the floating menus).
        if self.dock_popup.is_some() {
            let rows = self.dock_popup_rows();
            if !rows.is_empty() {
                let (popup_layers, _) = self.render_popup_for_hit_test(&rows);
                layers.extend(popup_layers);
            }
        }

        // Launcher (dropdown / Spotlight) renders above all chrome.
        layers.extend(self.launcher.render(self.w, self.h).layers);

        // An open tray popover renders above everything else.
        {
            let st = self.tray_state.read().unwrap();
            layers.extend(self.tray.render(self.w, self.h, &st).layers);
        }

        // The working-directory picker renders on top of the whole desktop.
        if let Some(d) = &self.dirpicker {
            layers.extend(d.render(self.w, self.h));
        }

        // The help overlay is the topmost layer of all.
        if self.help_open {
            layers.extend(crate::help::render_help(self.w, self.h));
        }

        // The power menu (dropdown + confirm dialog) renders above all chrome.
        {
            let online = self.tray_state.read().map(|st| st.remotes_online.clone()).unwrap_or_default();
            layers.extend(self.power_menu.render(self.w, self.h, &self.systems, &online));
        }

        // The confirm-close / compat-restart / launch-warning dialogs stack on
        // top of everything else, in that order (launch-warning is the topmost
        // modal of all, by z).
        layers.extend(self.confirm_close.render(self.w, self.h));
        layers.extend(self.render_compat_dialog());
        layers.extend(self.launch_warn.render(self.w, self.h));

        // Screen rects of the floating overlays now showing (empty when none open).
        let overlay_rects: Vec<crate::geometry::Rect> = layers[overlay_start..]
            .iter()
            .map(|l| crate::geometry::Rect::new(l.origin.x, l.origin.y, l.buf.width(), l.buf.height()))
            .collect();

        // Image placements for ImageView windows (visible only when their content
        // rect is fully unobstructed; the placeholder cells show otherwise).
        let mut images = Vec::new();
        for w in self.wm.z_ordered() {
            if w.minimized {
                continue;
            }
            let id = match self.contents.get(&w.id) {
                Some(WinContent::ImageView(v)) => v.image_id(),
                _ => None,
            };
            if let Some(id) = id {
                let cr = w.content_rect();
                images.push(crate::protocol::ImagePlacement {
                    id,
                    rect: cr,
                    cols: cr.w.max(1) as u16,
                    rows: cr.h.max(1) as u16,
                    visible: self.fully_unobstructed(w),
                });
            }
        }

        // Thumbnail placements for visible file-manager windows (Icon view).
        for w in self.wm.z_ordered() {
            if w.minimized {
                continue;
            }
            if let Some(WinContent::FileManager(f)) = self.contents.get(&w.id) {
                let cr = w.content_rect();
                let vis = self.fully_unobstructed(w);
                images.extend(f.thumbnail_placements(cr, vis));
            }
        }

        // Image placements for desktop icons (photo thumbnails or generated
        // file-type icons) not covered by a window. (Menu/overlay overlap is
        // handled uniformly for ALL images by the suppression pass below.)
        if self.cfg.desktop_enabled {
            let occluded = |r: crate::geometry::Rect| {
                self.wm
                    .z_ordered()
                    .iter()
                    .any(|w| !w.minimized && w.rect.intersect(r).is_some())
            };
            images.extend(self.desktop.icon_placements(&self.role_icon_ids, |r| !occluded(r)));
        }

        // Image placements transmitted by hosted apps (A2 Kitty-graphics passthrough),
        // offset to the window's content rect and clipped to it. The PNGs were loaded
        // into `self.images` by `refresh_app_graphics` (called before this frame).
        for w in self.wm.z_ordered() {
            if w.minimized {
                continue;
            }
            let aid = match self.contents.get(&w.id) {
                Some(WinContent::App(aid)) => *aid,
                _ => continue,
            };
            let placements = self.apphost.placements(aid);
            if placements.is_empty() {
                continue;
            }
            let cr = w.content_rect();
            let vis = self.fully_unobstructed(w);
            for pl in &placements {
                if let Some(&img) = self.app_image_ids.get(&(w.id, pl.image_id)) {
                    let x = cr.x + pl.col as i32;
                    let y = cr.y + pl.row as i32;
                    if x >= cr.x + cr.w || y >= cr.y + cr.h {
                        continue;
                    }
                    let cols = pl.cols.min((cr.x + cr.w - x).max(1) as u16);
                    let rows = pl.rows.min((cr.y + cr.h - y).max(1) as u16);
                    images.push(crate::protocol::ImagePlacement {
                        id: img,
                        rect: crate::geometry::Rect::new(x, y, cols as i32, rows as i32),
                        cols,
                        rows,
                        visible: vis,
                    });
                }
            }
        }

        // Terminals composite images OVER text, so any image sitting under a
        // floating menu/overlay would hide it. Drop every image (desktop icon,
        // FM thumbnail, image viewer, or hosted-app graphic) that intersects an
        // open overlay's rect — the launcher/power-menu/help/tray panels and the
        // desktop context menu. Only icons actually under a menu are removed, so
        // a top-left launcher leaves the top-right icons as image tiles.
        let mut menu_rects = overlay_rects;
        if let Some(dm) = self.desktop.overlay_rect() {
            menu_rects.push(dm);
        }
        if !menu_rects.is_empty() {
            images.retain(|p| menu_rects.iter().all(|o| o.intersect(p.rect).is_none()));
        }
        sanitize_images(&mut images, self.w, self.h);

        Frame { layers, cursor: Some(self.cursor), images }
    }

    /// Build the frame for simple (full-screen single-app) view: the focused
    /// window's content fills the work area with no decorations; the menubar and
    /// dock stay; the desktop and other windows are hidden.
    fn build_frame_simple(&self) -> Frame {
        use crate::geometry::Point;
        let t = crate::theme::current();
        let wa = self.simple_content_rect();
        let mut layers: Vec<Layer> = Vec::new();
        let focused = self.wm.focused();

        // Focused window full-screen (no chrome), or a hint when nothing is open.
        if let Some(fid) = focused {
            if let Some(content) = self.contents.get(&fid) {
                let mut buf = content.render(self.apphost.as_ref(), wa.w, wa.h, true);
                self.draw_input_notice(fid, &mut buf, wa.w, wa.h);
                layers.push(Layer { z: 1, origin: Point::new(wa.x, wa.y), buf, opacity: 1.0, scissor: None });
            }
        } else {
            let mut buf = crate::buffer::CellBuffer::new(wa.w, wa.h);
            buf.fill(crate::cell::Cell { ch: ' ', fg: t.dim, bg: t.desktop_bg, attrs: Default::default() });
            let hint = "Press Go to launch an app";
            let hx = ((wa.w - hint.chars().count() as i32) / 2).max(0);
            let hy = wa.h / 2;
            buf.write_str(hx, hy, hint, t.dim, t.desktop_bg);
            layers.push(Layer { z: 1, origin: Point::new(wa.x, wa.y), buf, opacity: 1.0, scissor: None });
        }

        // Chrome: menubar (simple glyph) + dock.
        let app_name = focused
            .and_then(|id| self.titles.iter().find(|(i, _)| *i == id))
            .map(|(_, t)| t.clone())
            .unwrap_or_default();
        let segs = {
            let st = self.tray_state.read().unwrap();
            crate::tray::tray_segments(&st, self.w, self.power_label.chars().count() as i32, self.tray.notif_count())
        };
        layers.push(render_menubar(self.w, &app_name, &segs, true, &self.power_label));
        layers.push(render_dock(self.w, self.h, &self.dock_items()));
        layers.extend(self.render_dock_ctx());

        // Overlays that must still work in simple mode.
        let overlay_start = layers.len();
        layers.extend(self.launch_queue.render(self.w, self.h));
        layers.extend(self.launcher.render(self.w, self.h).layers);
        {
            let st = self.tray_state.read().unwrap();
            layers.extend(self.tray.render(self.w, self.h, &st).layers);
        }
        if self.help_open {
            layers.extend(crate::help::render_help(self.w, self.h));
        }
        {
            let online = self.tray_state.read().map(|st| st.remotes_online.clone()).unwrap_or_default();
            layers.extend(self.power_menu.render(self.w, self.h, &self.systems, &online));
        }
        layers.extend(self.confirm_close.render(self.w, self.h));
        layers.extend(self.render_compat_dialog());

        // Images for the focused window only, mapped into the work area.
        let mut images = Vec::new();
        if let Some(fid) = focused {
            match self.contents.get(&fid) {
                Some(WinContent::App(aid)) => {
                    let aid = *aid;
                    for pl in self.apphost.placements(aid) {
                        if let Some(&img) = self.app_image_ids.get(&(fid, pl.image_id)) {
                            let x = wa.x + pl.col as i32;
                            let y = wa.y + pl.row as i32;
                            if x >= wa.x + wa.w || y >= wa.y + wa.h {
                                continue;
                            }
                            let cols = pl.cols.min((wa.x + wa.w - x).max(1) as u16);
                            let rows = pl.rows.min((wa.y + wa.h - y).max(1) as u16);
                            images.push(crate::protocol::ImagePlacement {
                                id: img,
                                rect: crate::geometry::Rect::new(x, y, cols as i32, rows as i32),
                                cols,
                                rows,
                                visible: true,
                            });
                        }
                    }
                }
                Some(WinContent::ImageView(v)) => {
                    if let Some(id) = v.image_id() {
                        images.push(crate::protocol::ImagePlacement {
                            id,
                            rect: wa,
                            cols: wa.w.max(1) as u16,
                            rows: wa.h.max(1) as u16,
                            visible: true,
                        });
                    }
                }
                Some(WinContent::FileManager(f)) => {
                    images.extend(f.thumbnail_placements(wa, true));
                }
                _ => {}
            }
        }

        // Drop any image under an open overlay (launcher / tray / help / power
        // menu / confirm-close dialog), since terminals composite graphics over
        // text and would otherwise bleed through the dialog.
        let overlay_rects: Vec<crate::geometry::Rect> = layers[overlay_start..]
            .iter()
            .map(|l| crate::geometry::Rect::new(l.origin.x, l.origin.y, l.buf.width(), l.buf.height()))
            .collect();
        images.retain(|p| overlay_rects.iter().all(|o| o.intersect(p.rect).is_none()));
        sanitize_images(&mut images, self.w, self.h);

        Frame { layers, cursor: Some(self.cursor), images }
    }

    // ── Lifecycle ─────────────────────────────────────────────────────────────

    /// Remove windows whose PTY child has exited.
    ///
    /// Call this once per render loop tick to keep the session consistent with
    /// process state.
    pub fn reap_dead(&mut self) {
        let app_windows: Vec<(WindowId, AppId)> = self
            .contents
            .iter()
            .filter_map(|(id, c)| match c {
                WinContent::App(aid) => Some((*id, *aid)),
                _ => None,
            })
            .collect();
        let dead: Vec<WindowId> = app_windows
            .into_iter()
            .filter(|(_, aid)| !self.apphost.is_alive(*aid))
            .map(|(id, _)| id)
            .collect();
        // If an install window finished, re-scan $PATH and rebuild the launcher so
        // the newly-installed app shows up (and the store sees it as installed)
        // without a daemon restart.
        let install_finished = dead.iter().any(|id| {
            self.titles.iter().any(|(i, t)| i == id && t.starts_with("install:"))
        });
        // Drain seat exits BEFORE the windows close (tsk-cednkh round-2 item 1,
        // the sw4 flake): the daemon steps the seat watch and then reaps in the
        // same tick, and an app that dies between the two `is_alive` checks
        // would otherwise be closed without the watch ever seeing its exit --
        // no restart would be scheduled and the seat was lost for the session.
        let now = epoch_now();
        for id in &dead {
            self.handle_seat_exit(*id, now);
        }
        for id in dead {
            self.changed = true;
            self.close(id, CloseCause::AppExited);
        }
        // A restart scheduled here must survive a daemon restart before the
        // next watch step persists it (tsk-cednkh round-2 item 2 reads it back).
        self.persist_seat_watch();
        if install_finished {
            self.refresh_installed_apps();
        }
    }

    /// Drain the exit of the app window `win` exactly once (tsk-cednkh
    /// round-2 item 1). Called by `step_seat_watch_at` AND by `reap_dead`, so
    /// an app that dies between the two `is_alive` checks is still handled
    /// before the window closes: a crash schedules a restart, a clean exit or
    /// a deliberate stop does not. A window that is not an enabled seat of
    /// this instance, or whose exit is already handled, changes nothing.
    fn handle_seat_exit(&mut self, win: WindowId, now: u64) {
        let aid = match self.contents.get(&win) {
            Some(WinContent::App(aid)) => *aid,
            _ => return,
        };
        let Some(name) = self.app_keys.get(&win).cloned() else { return };
        let seats = self.seats_for_watch();
        let scope = crate::seats::Scope::current();
        if !seats.seats.iter().any(|s| scope.owns(s) && s.enabled && s.name == name) {
            return;
        }
        {
            let entry = self.seat_watch.entry_mut(&name);
            if entry.handled_app == Some(aid.0) {
                return;
            }
            entry.handled_app = Some(aid.0);
            entry.running = false;
        }
        let code = self.apphost.take_exit_code(aid);
        let entry = self.seat_watch.entry_mut(&name);
        match code {
            Some(0) => {
                // Deliberate clean exit: not a crash, no restart, no count.
                crate::dbg_log(&format!("seatwatch: seat {name} exited cleanly (code 0); not restarted"));
            }
            Some(c) => {
                // A crash: schedule a restart or give up.
                let decision = entry.watch.note_exit(now);
                match decision {
                    crate::seatwatch::Decision::Restart(delay) => {
                        entry.restart_at = Some(now.saturating_add(delay));
                        crate::dbg_log(&format!(
                            "seatwatch: seat {name} exited by itself (code {c}); restart in {delay}s"
                        ));
                    }
                    crate::seatwatch::Decision::GiveUp => {
                        entry.restart_at = None;
                        crate::dbg_log(&format!(
                            "seatwatch: seat {name} exited by itself (code {c}) too often; giving up"
                        ));
                    }
                }
            }
            None => {
                // A deliberate stop, or an app server that sends no code:
                // never a crash to restart (rule 6).
                crate::dbg_log(&format!(
                    "seatwatch: seat {name} exited with no code (stopped or unknown); not restarted"
                ));
            }
        }
    }

    /// Step the seat restart watch (tsk-cednkh). Called by the daemon's detached
    /// tick AND by `serve_client`, so both paths share one decision and one state.
    ///
    /// For every ENABLED seat of this instance that has an app window:
    /// - the app is alive and this is a new app id -> note the start (clears a
    ///   give-up; covers `seat start` and `tuiui start`), remember the app id.
    /// - the app is dead and its exit has not been handled -> drain the exit code
    ///   ONCE. `Some(non-zero)` is a crash: schedule a restart (or give up).
    ///   `Some(0)` is a deliberate clean exit: no restart, no count. `None` (a
    ///   deliberate stop, or an app server that sends no code) is never restarted.
    /// - a restart whose time has come -> relaunch through the `seat start` path.
    ///
    /// Does not close windows itself: dead windows are closed by `reap_dead`
    /// (which drains seat exits first, so an exit between the two `is_alive`
    /// checks is still handled), and `fire_due_restarts` closes a seat's dead
    /// window right before relaunching it, so the relaunched app is the only
    /// window. The apphost removes exited apps from its own list on its side.
    /// Each exit is handled exactly once, shared with `reap_dead` via
    /// `handle_seat_exit`, through the `handled_app` id plus the draining
    /// `take_exit_code`.
    pub fn step_seat_watch(&mut self) {
        // Without an app server a restart could only fail; it runs on the next one.
        if self.between_servers() {
            return;
        }
        self.step_seat_watch_at(epoch_now())
    }

    /// [`step_seat_watch`](Self::step_seat_watch) with the clock supplied by the
    /// caller, so a test can drive the watch through a healthy run and a crash
    /// without waiting. The daemon always uses `epoch_now()`.
    pub fn step_seat_watch_at(&mut self, now: u64) {
        // The seats are re-read only when the file changed (a stat check), and
        // the daemon must not restart a seat a person just disabled.
        let seats = self.seats_for_watch();
        let scope = crate::seats::Scope::current();
        let enabled: Vec<crate::seats::Seat> =
            seats.seats.into_iter().filter(|s| scope.owns(s) && s.enabled).collect();
        if enabled.is_empty() {
            // Nothing to watch, but a pending restart may still be due.
            self.fire_due_restarts(&enabled, now);
            return;
        }
        for seat in &enabled {
            // The app window(s) this seat stands for, by launch name.
            let windows: Vec<WindowId> = self
                .contents
                .iter()
                .filter(|(w, _)| matches!(self.contents.get(w), Some(WinContent::App(_))) && self.app_keys.get(*w).map(String::as_str) == Some(seat.name.as_str()))
                .map(|(w, _)| *w)
                .collect();
            for win in windows {
                let aid = match self.contents.get(&win) {
                    Some(WinContent::App(aid)) => *aid,
                    _ => continue,
                };
                let alive = self.apphost.is_alive(aid);
                if alive {
                    let entry = self.seat_watch.entry_mut(&seat.name);
                    // Note the start only when this is a NEW app id for the
                    // seat (a start, or a restart): that clears a give-up and
                    // records the start for the ten-minute reset. A seat that
                    // simply keeps running is NOT re-noted, or `last_start`
                    // would stay one tick old and the reset would never fire
                    // (review 12750 MUST FIX 1). The app id is tracked apart
                    // from `handled_app` (the drained exit), so the same app
                    // stepping every tick is seen as one run.
                    if entry.running_app != Some(aid.0) {
                        entry.watch.note_start(now);
                        // A new run supersedes any pending restart (tsk-cednkh
                        // round-2 item 3): a manual `seat start` during a
                        // backoff must not be followed by the deadline firing
                        // a second instance.
                        entry.clear_restart();
                    }
                    entry.running = true;
                    entry.running_app = Some(aid.0);
                    entry.handled_app = None;
                    continue;
                }
                // Dead. Drain the exit once (shared with `reap_dead`, so an
                // exit the watch never sees is still handled at the reap).
                self.handle_seat_exit(win, now);
            }
        }
        // Fire any restart whose time has come (and clear the dead window's
        // bookkeeping so the relaunch is the only new window).
        self.fire_due_restarts(&enabled, now);
        self.persist_seat_watch();
    }

    /// Whether the detached loop needs to wake for the seat watch: an enabled
    /// seat has an app window whose exit is not handled yet, or a restart is
    /// waiting for its time. (Rule 1, robust reading: a death between ticks must
    /// still wake the loop, so an unhandled window counts, alive or dead.)
    pub fn seat_watch_needs_tick(&self) -> bool {
        let seats = self.seats_for_watch();
        let scope = crate::seats::Scope::current();
        // Any pending restart that is due or waiting?
        if seats.seats.iter().any(|s| {
            scope.owns(s)
                && s.enabled
                && self.seat_watch.entry(&s.name).is_some_and(|e| e.restart_at.is_some())
        }) {
            return true;
        }
        // Any enabled seat with an app window whose exit is not handled?
        for (w, content) in &self.contents {
            if !matches!(content, WinContent::App(_)) {
                continue;
            }
            let Some(name) = self.app_keys.get(w) else { continue };
            if !seats.seats.iter().any(|s| scope.owns(s) && s.enabled && s.name == *name) {
                continue;
            }
            let aid = match content {
                WinContent::App(aid) => *aid,
                _ => continue,
            };
            let handled = self
                .seat_watch
                .entry(name)
                .is_some_and(|e| e.handled_app == Some(aid.0) && !e.running);
            if !handled {
                return true;
            }
        }
        false
    }

    /// Fire every due restart: relaunch the seat through the `seat start` path
    /// (`ClientMsg::Launch`), clear the pending restart and the handled id, and
    /// note the start. The dead window is left open (rule 3/4); the relaunch adds
    /// a new window and the next step sees the new app id as a start.
    fn fire_due_restarts(&mut self, enabled: &[crate::seats::Seat], now: u64) {
        // Which enabled seats have a restart due? Collect the names first so no
        // borrow of `self.seat_watch` is held across the `self` calls below.
        // A seat with a LIVE window is skipped (tsk-cednkh round-2 item 3):
        // the pending restart was already superseded by a start, and firing
        // it would launch a second instance.
        let due: Vec<String> = enabled
            .iter()
            .filter(|s| {
                self.seat_watch.entry(&s.name).is_some_and(|e| e.restart_due(now))
                    && !self.contents.iter().any(|(w, c)| {
                        matches!(c, WinContent::App(aid)
                            if self.app_keys.get(w).map(String::as_str) == Some(s.name.as_str())
                                && self.apphost.is_alive(*aid))
                    })
            })
            .map(|s| s.name.clone())
            .collect();
        if due.is_empty() {
            return;
        }
        // `tuiui start` holds this lock from looking for a seat until its app
        // runs. Without it both could open the same seat; the next tick tries
        // again. Tests bring their own seats and have no file to lock.
        let _lock = if self.seat_source_override.is_some() || self.seats_file_override.is_some() {
            None
        } else {
            match crate::seats::Store::open().and_then(|s| s.try_lock()) {
                Ok(None) => return,
                Ok(lock) => lock,
                Err(e) => {
                    crate::dbg_log(&format!("seatwatch: restarting without the seats lock: {e}"));
                    None
                }
            }
        };
        for name in due {
            // Re-read the seats fresh BEFORE closing the dead window or
            // clearing the pending restart (tsk-cednkh final review item B):
            // `enabled` is the snapshot from the start of the tick, and a
            // person may have disabled, removed or edited the seat in
            // between. But when the fresh read FAILS the restart must not be
            // lost: keep `restart_at` and the dead window and retry next tick
            // (pre-fix both were cleared before the read, so a failed read
            // lost the restart forever).
            let scope = crate::seats::Scope::current();
            let fresh = match self.load_seats_checked() {
                Ok(seats) => seats,
                Err(e) => {
                    crate::dbg_log(&format!(
                        "seatwatch: seat {name} restart kept pending: seats could not be read ({e})"
                    ));
                    continue;
                }
            };
            // Close the dead window(s) for this seat first, so the relaunch
            // is the only window and the exited app is not left listed
            // forever (also when the seat is gone: the round-2 code closed
            // them before the fresh read either way).
            let dead: Vec<WindowId> = self
                .contents
                .iter()
                .filter(|(w, content)| {
                    matches!(content, WinContent::App(_))
                        && self.app_keys.get(w).map(String::as_str) == Some(name.as_str())
                        && match content {
                            WinContent::App(aid) => !self.apphost.is_alive(*aid),
                            _ => false,
                        }
                })
                .map(|(w, _)| *w)
                .collect();
            for w in dead {
                self.close(w, CloseCause::AppExited);
            }
            // Clear the pending restart and the handled id BEFORE relaunching, so
            // the relaunch's own window is not mistaken for another exit.
            {
                let entry = self.seat_watch.entry_mut(&name);
                entry.clear_restart();
                entry.handled_app = None;
            }
            let Some(seat) = fresh
                .seats
                .iter()
                .find(|s| scope.owns(s) && s.enabled && s.name == name)
            else {
                // The seat is no longer an enabled seat of this instance: the
                // pending restart is superseded, nothing to relaunch.
                continue;
            };
            match seat.launch_args() {
                Ok(la) => {
                    let msg = ClientMsg::Launch {
                        name: seat.name.clone(),
                        command: la.command.clone(),
                        args: la.args.clone(),
                        cwd: la.cwd.as_ref().map(|p| p.to_string_lossy().to_string()),
                        maximized: la.maximized,
                        answers: la.answers.clone(),
                        answer_timeout: la.answer_timeout,
                        token: None,
                    };
                    // Quiet: the seat is logged by name below; the `apply`
                    // dump would additionally print args and `--answer` rules
                    // on every restart (tsk-cednkh round-2 item 5).
                    self.quiet_apply = true;
                    self.apply(msg);
                    self.quiet_apply = false;
                    // Record the run if a window for the seat exists after
                    // the launch (tsk-cednkh round-2 item 4, corrected by
                    // final review item D): a failed spawn (no window) must
                    // not stick the seat with `running = true`, but a child
                    // that exits fast with code 0 DID spawn successfully, and
                    // reading its fast death as a failed launch would relaunch
                    // it on every backoff, forever. The check is that the
                    // window exists (launch_in only inserts it when the spawn
                    // succeeded); the dead window's clean exit is drained by
                    // the watch on the next tick (code 0, never restarted).
                    let launched = self
                        .contents
                        .iter()
                        .any(|(w, c)| matches!(c, WinContent::App(_))
                            && self.app_keys.get(w).map(String::as_str) == Some(seat.name.as_str()));
                    // The same restart event's second half (tsk-cednkh
                    // round-2 item 14): outcome only, no duplicate wording.
                    if launched {
                        crate::dbg_log(&format!("seatwatch: seat {} relaunched", seat.name));
                    } else {
                        crate::dbg_log(&format!(
                            "seatwatch: seat {} relaunch failed; retrying in {}s",
                            seat.name,
                            crate::seatwatch::FIRST_DELAY_S
                        ));
                    }
                    let entry = self.seat_watch.entry_mut(&name);
                    if launched {
                        entry.watch.note_start(now);
                        entry.running = true;
                    } else {
                        entry.running = false;
                        entry.restart_at = Some(now.saturating_add(crate::seatwatch::FIRST_DELAY_S));
                    }
                }
                Err(e) => {
                    crate::dbg_log(&format!("seatwatch: seat {name} could not be relaunched: {e}"));
                }
            }
        }
        // The names, before the lock goes: `tuiui start` looks for them.
        self.sync_app_meta();
    }

    /// Load the seats file fresh, telling "no file" from "could not read"
    /// (tsk-cednkh final review items B, C and E): a MISSING seats file
    /// holds no seats and is `Ok(empty)`; a file that cannot be read, statted,
    /// opened or parsed is an `Err`. The kill path must fail closed on the
    /// error (item E, like `tuiui kill-app`), the seat-watch fresh read must
    /// keep its pending restart on the error (item B), and the hot-path cache
    /// must not cache the error (item C). A test override (`seat_source_override`)
    /// always wins; a test file (`seats_file_override`) is read and parsed
    /// like the real one.
    fn load_seats_checked(&self) -> Result<crate::seats::Seats, String> {
        if let Some(ref override_seats) = self.seat_source_override {
            return Ok(override_seats.clone());
        }
        if let Some(ref path) = self.seats_file_override {
            return match std::fs::read_to_string(path) {
                Ok(text) => crate::seats::Seats::parse(&text)
                    .map_err(|e| format!("{}: {e}", path.display())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(crate::seats::Seats::default()),
                Err(e) => Err(format!("{}: {e}", path.display())),
            };
        }
        match crate::seats::Store::open() {
            Ok(store) => store.load(),
            Err(e) => Err(e),
        }
    }

    /// The seats file's stat for the freshness cache: `(mtime, length, inode)`,
    /// or `None` when the file is missing or cannot be statted. The override
    /// file is statted like the real one, so a test drives the real path.
    fn seats_file_stat(&self) -> Option<SeatsFileStat> {
        if let Some(ref path) = self.seats_file_override {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::metadata(path).ok()?;
            let mtime = meta.modified().ok()?;
            return Some((mtime, meta.len(), meta.ino()));
        }
        crate::seats::Store::open().ok()?.stat()
    }

    /// The seats file for the seat watch's hot path, re-read only when the file
    /// changed (tsk-cednkh round-2 item 6, replacing the old one-second time
    /// cache; fix round review 12750 MUST FIX 2). [`step_seat_watch_at`] and
    /// [`seat_watch_needs_tick`] both need the seats every tick; without this
    /// they each read `seats.toml`, so a running seat cost two reads a second.
    /// The cache is keyed on the file's stat (mtime, length, inode), so a
    /// healthy run costs one `stat` per tick instead of a read, and a change
    /// within the same second is picked up on the next tick. A clock that jumps
    /// backwards or forwards cannot make the watch serve a stale list (the old
    /// time cache could). A test override (`seat_source_override`) always wins,
    /// uncached. The cache is a `RefCell` so the `&self` reader
    /// (`seat_watch_needs_tick`) can refresh it; the borrow is dropped before
    /// the fresh read, so there is no nested borrow.
    fn seats_for_watch(&self) -> crate::seats::Seats {
        if let Some(ref override_seats) = self.seat_source_override {
            return override_seats.clone();
        }
        let stat = self.seats_file_stat();
        {
            let cache = self.seats_cache.borrow();
            if let Some((cached_stat, seats)) = cache.as_ref() {
                if *cached_stat == stat {
                    return seats.clone();
                }
            }
        }
        match self.load_seats_checked() {
            // A read that FAILED (a stat that succeeded but a read, open or
            // parse error) is answered empty for this tick but NOT cached:
            // caching it froze the watch on "no seats" for as long as the
            // file kept that stat (tsk-cednkh final review item C). A
            // missing file is `Ok(empty)` and caches as before (item 6).
            Ok(seats) => {
                *self.seats_cache.borrow_mut() = Some((stat, seats.clone()));
                seats
            }
            Err(_) => crate::seats::Seats::default(),
        }
    }

    /// Disable the saved seat an app window stands for, so a deliberate kill is
    /// not restarted (tsk-cednkh). Maps the window's app id to its launch name
    /// (`app_keys`), then to an ENABLED seat of this instance; a window that is
    /// not a seat, or a seat already disabled, changes nothing. Called BEFORE the
    /// kill on every kill path (close dialog, Activity Monitor).
    fn disable_seat_for_window(&mut self, win: WindowId) -> bool {
        let Some(name) = self.app_keys.get(&win).cloned() else { return true };
        self.disable_seat_for_name(&name)
    }

    /// Disable the ENABLED seat called `name` of this instance (tsk-cednkh). A
    /// name that is no seat, or a seat already disabled, changes nothing. Called
    /// BEFORE a deliberate kill so the daemon does not restart what a person
    /// stopped. Returns `false` when the disable failed (the caller must NOT
    /// kill the seat and must report the error); `true` when the seat was
    /// disabled or needed no action.
    ///
    /// Fails closed when the seats file cannot be read (tsk-cednkh final review
    /// item E): "could not check" is not "not a seat", and an enabled seat with
    /// an unreadable file may still be one the daemon owes a restart, so the
    /// kill is refused like `tuiui kill-app` does (bus 13037). A MISSING file
    /// holds no seats and stays fine.
    fn disable_seat_for_name(&mut self, name: &str) -> bool {
        let seats = match self.load_seats_checked() {
            Ok(seats) => seats,
            Err(e) => {
                let msg = format!(
                    "seatwatch: could not read the seats file before a kill (seat {name}): \
                     {e}; the kill was NOT sent"
                );
                crate::dbg_log(&msg);
                return false;
            }
        };
        let scope = crate::seats::Scope::current();
        let enabled = seats
            .seats
            .iter()
            .any(|s| scope.owns(s) && s.enabled && s.name == name);
        if !enabled {
            return true;
        }
        match crate::seats::Store::open() {
            Ok(store) => match store.disable(&scope, &[name.to_string()]) {
                Ok(_) => true,
                Err(e) => {
                    let msg = format!(
                        "seatwatch: could not disable seat {name} before a kill: {e}; \
                         the kill was NOT sent so the seat is not restarted unexpectedly"
                    );
                    crate::dbg_log(&msg);
                    false
                }
            },
            Err(e) => {
                let msg = format!(
                    "seatwatch: could not open the seats store before a kill (seat {name}): \
                     {e}; the kill was NOT sent"
                );
                crate::dbg_log(&msg);
                false
            }
        }
    }

    /// Disable the saved seat an app (by app id) stands for, for the Activity
    /// Monitor's kill, which works on app ids and not window ids (tsk-cednkh).
    /// Returns `false` when the disable failed (the caller must NOT kill).
    fn disable_seat_for_app(&mut self, app: u64) -> bool {
        let name = self
            .contents
            .iter()
            .find(|(_, c)| matches!(c, WinContent::App(a) if a.0 == app))
            .and_then(|(w, _)| self.app_keys.get(w).cloned());
        match name {
            Some(name) => self.disable_seat_for_name(&name),
            None => true,
        }
    }

    /// Write the watch state to the instance's socket directory (0600), so a
    /// reload keeps the count. A failed write is non-fatal. Saved only when the
    /// state changed (tsk-cednkh fix round, review 12750 MUST FIX 2): while any
    /// enabled seat runs, `step_seat_watch` ends here every tick, and writing
    /// and fsyncing unconditionally was one disk write a second for as long as
    /// the seat lived. The cache is updated only on a successful write, so a
    /// failed write retries next tick.
    ///
    /// Writes only when this core IS the watch's owner (tsk-cednkh final review
    /// item A): a test override dir, or the daemon's dir that
    /// [`load_seat_watch`](Self::load_seat_watch) recorded. An in-process core
    /// (a test, a client process) that never loaded a watch keeps its state in
    /// memory and never writes, so it can never clobber the daemon's real
    /// `seatwatch.toml` (the review: every SessionCore's `reap_dead` wrote its
    /// empty watch into the real socket dir).
    fn persist_seat_watch(&mut self) {
        if self.last_saved_watch.as_ref() == Some(&self.seat_watch) {
            return;
        }
        let dir = match self.seat_watch_dir_override.clone().or_else(|| self.daemon_seat_watch_dir.clone()) {
            Some(dir) => dir,
            None => return,
        };
        if let Err(e) = seatwatch::save(&dir, &self.seat_watch) {
            crate::dbg_log(&format!("seatwatch: could not save the watch state: {e}"));
            return;
        }
        self.last_saved_watch = Some(self.seat_watch.clone());
    }

    /// Load the seat watch from `dir` at daemon start (tsk-cednkh round-2
    /// item 2): a reload must not lose the exit counts, the give-up flag, or
    /// a pending restart. A missing or unreadable file loads empty (the same
    /// leniency as [`seatwatch::load`]). Only the daemon calls this; in-process
    /// cores stay empty and write nothing (tsk-cednkh final review item A), so
    /// tests never pick up a developer's watch file and never clobber it.
    pub fn load_seat_watch(&mut self, dir: &std::path::Path) {
        let saved = seatwatch::load(dir);
        self.seat_watch = saved.clone().of_start(crate::atstart::this_start());
        self.last_saved_watch = Some(saved);
        self.daemon_seat_watch_dir = Some(dir.to_path_buf());
        // The notice of the desktop before this one went with it.
        self.say_why_seats_are_closed(dir);
    }

    fn say_why_seats_are_closed(&mut self, dir: &std::path::Path) {
        if let Some(why) = crate::atstart::reason(dir) {
            self.tray.notify(0, why, crate::poller::local_time());
            self.changed = true;
        }
    }

    /// The focused app's content rect IFF that app currently captures the
    /// pointer (wants mouse, or alt-scroll). Used by the client to route
    /// in-app mouse events. `None` → all mouse stays on the chrome/WM path.
    pub fn app_mouse_area(&self) -> Option<crate::geometry::Rect> {
        // Any open overlay/menu (launcher, power menu, help, dir-picker, tray
        // popover, desktop menu) owns the mouse via the normal chrome path. Never
        // route clicks into the app while one is showing — otherwise clicking an
        // app in the Go launcher (drawn over a focused mouse-app) is swallowed.
        if self.launcher.is_open()
            || self.help_open
            || self.dirpicker.is_some()
            || self.power_menu.is_open()
            || self.confirm_close.is_open()
            || self.launch_warn.is_open()
            || self.tray.open().is_some()
            || self.desktop.overlay_rect().is_some()
            || self.dock_popup.is_some()
        {
            return None;
        }
        let fid = self.wm.focused()?;
        let aid = match self.contents.get(&fid)? {
            WinContent::App(aid) => *aid,
            _ => return None,
        };
        if !self.apphost.mouse_mode(aid).captures_pointer() {
            return None;
        }
        if self.simple {
            Some(self.simple_content_rect())
        } else {
            let w = self.wm.get(fid)?;
            if w.minimized { return None; }
            Some(w.content_rect())
        }
    }

    /// Forward a passthrough mouse event to the focused app's PTY.
    fn forward_mouse_to_app(&mut self, m: crate::mouse::MouseInput) {
        let Some(area) = self.app_mouse_area() else { return };
        if m.col < area.x || m.col >= area.x + area.w || m.row < area.y || m.row >= area.y + area.h {
            return;
        }
        let Some(fid) = self.wm.focused() else { return };
        let aid = match self.contents.get(&fid) { Some(WinContent::App(aid)) => *aid, _ => return };
        let mode = self.apphost.mouse_mode(aid);
        let local = crate::mouse::MouseInput { col: m.col - area.x, row: m.row - area.y, ..m };
        if let Some(bytes) = crate::mouse::encode(&local, &mode) {
            self.last_app_input.insert(aid, std::time::Instant::now());
            self.apphost.input(aid, &bytes);
        }
    }

    /// Kill all running apps and clear the session.
    ///
    /// Must be called before dropping the session to ensure no child processes
    /// are orphaned.
    pub fn shutdown(&mut self) {
        for aid in self.apphost.list() {
            self.apphost.kill(aid);
        }
        self.contents.clear();
        // Or the next desktop would open a seat that had just crashed.
        self.seat_watch.entries.iter_mut().for_each(|e| e.entry.clear_restart());
        self.persist_seat_watch();
        self.apphost.shutdown_host();
    }
}

/// A character that no shell gives a meaning inside an absolute path.
fn plain_in_shell(c: char) -> bool {
    c.is_alphanumeric() || "/._-+,@%=:~#".contains(c)
}

/// `p` for the place that scp reads on another machine. scp takes that one for
/// a pattern: `a*` would bring `abc` too. With a backslash before its special
/// characters it is that one file, over SFTP as well as in a shell there.
fn scp_literal(p: &std::path::Path) -> String {
    let mut out = String::new();
    for c in p.to_string_lossy().chars() {
        if "*?[]\\".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The arguments of the `scp` that copies `p` into the folder `cwd`. Each side
/// is a target with its port, or `None` for this machine; `None` if both are.
fn scp_args(
    source: Option<&(String, Option<u16>)>,
    dest: Option<&(String, Option<u16>)>,
    p: &std::path::Path,
    cwd: &std::path::Path,
) -> Option<Vec<String>> {
    let mut args: Vec<String> = vec!["-r".into()];
    let (from, to) = match (source, dest) {
        (Some((st, sp)), None) => {
            if let Some(port) = sp { args.extend(["-P".into(), port.to_string()]); }
            (format!("{}:{}", st, scp_literal(p)), format!("{}/", cwd.display()))
        }
        (None, Some((dt, dp))) => {
            if let Some(port) = dp { args.extend(["-P".into(), port.to_string()]); }
            (p.display().to_string(), format!("{}:{}/", dt, cwd.display()))
        }
        (Some((st, _)), Some((dt, _))) => {
            args.insert(0, "-3".into());
            (format!("{}:{}", st, scp_literal(p)), format!("{}:{}/", dt, cwd.display()))
        }
        (None, None) => return None,
    };
    // Over SFTP no shell on the remote side reads the path. scp has the option
    // since OpenSSH 8.7 and does it by itself since 9.0; an older one stops there.
    // `[` and `]` cannot start a command. Where scp reads, the backslash keeps
    // them right with an old scp too; where it writes, a shell there could take
    // the folder for a pattern and pick another one.
    let special = |p: &std::path::Path, also: &str| {
        !p.to_string_lossy().chars().all(|c| plain_in_shell(c) || also.contains(c))
    };
    if (source.is_some() && special(p, "[]")) || (dest.is_some() && special(cwd, "")) {
        args.insert(0, "-s".into());
    }
    // Neither place is an option.
    args.extend(["--".into(), from, to]);
    Some(args)
}

/// Rewrite a CLI-flagged app's command/args into the `sh -lc` wrapper: run the
/// bare binary with `--help` so its usage is visible immediately, then drop
/// into the user's shell (tool still on `$PATH`, ready to invoke properly).
/// `requires_cwd`/`cwd` are untouched by this — the shell still starts wherever
/// the caller picked.
fn cli_wrap(command: &str, args: &[String]) -> (String, Vec<String>) {
    // Quote every word so an arg with spaces/quotes (from user config) can't
    // splice into the script — same rule as every other shell command we build.
    let mut invocation = crate::systems::sh_quote(command);
    for a in args {
        invocation.push(' ');
        invocation.push_str(&crate::systems::sh_quote(a));
    }
    let script = format!("{invocation} --help; exec \"${{SHELL:-sh}}\"");
    ("sh".into(), vec!["-lc".into(), script])
}

/// Expand a leading `~` to the user's home directory.
fn expand_tilde(s: &str) -> std::path::PathBuf {
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if s == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    std::path::PathBuf::from(s)
}

/// Manhattan distance (in cells) the pointer must travel from the press point
/// before a titlebar/edge drag starts moving/resizing a window. Below this, the
/// press is treated as a plain click (so it can't untile a window, and lets
/// double-click-to-rename work without nudging the window).
const DRAG_THRESHOLD: i32 = 3;

/// True when `p` is within `threshold` cells of any edge of `work` — the band in
/// which a drag engages grid-cell snapping (interior drags stay floating).
fn near_edge(p: Point, work: Rect, threshold: i32) -> bool {
    p.x - work.x < threshold
        || work.right() - p.x < threshold
        || p.y - work.y < threshold
        || work.bottom() - p.y < threshold
}

/// Drop image placements the client can't address on a `w`×`h` screen: a rect
/// with a negative origin would emit a CUP with a 0/negative parameter, which
/// terminals reject — the image would then be placed at whatever cell the
/// cursor happens to be on (an icon painted over an arbitrary spot, typically
/// seen right after a resize). Origins past the right/bottom edge are dropped
/// too; they would be entirely invisible anyway.
fn sanitize_images(images: &mut Vec<crate::protocol::ImagePlacement>, w: i32, h: i32) {
    images.retain(|p| p.rect.x >= 0 && p.rect.y >= 0 && p.rect.x < w && p.rect.y < h);
}

/// Check the upstream repository for a newer commit than this build.
///
/// Uses `curl` against the GitHub API with a hard timeout so the call can never
/// hang the desktop. Returns a short human-readable status string.
/// One-shot UI reopen hint codes, persisted across a frontend reload.
#[allow(non_upper_case_globals)]
const Ui_SETTINGS_UPDATES: u8 = 1;

/// Path of the reopen-hint file (per-user socket dir, so it's reload-scoped).
fn reopen_hint_path() -> std::path::PathBuf {
    // A unit test must not write into the desktop of whoever runs it.
    let dir = if cfg!(test) { Config::path().unwrap().with_file_name("run") } else { crate::protocol::socket_dir() };
    dir.join("reopen-hint")
}

/// Persist a one-shot UI reopen hint for the next frontend start.
fn write_reopen_hint(code: u8) {
    let path = reopen_hint_path();
    let _ = path.parent().map(std::fs::create_dir_all);
    let _ = std::fs::write(path, [code]);
}

/// Read and consume the reopen hint (deleted after reading).
fn take_reopen_hint() -> Option<u8> {
    let p = reopen_hint_path();
    let code = std::fs::read(&p).ok().and_then(|b| b.first().copied());
    let _ = std::fs::remove_file(&p);
    code
}

/// Accept only well-formed git branch names; anything else falls back to
/// `main`. The branch comes from `config.update_branch`, which a hand-edited
/// config (or a typo) could set to junk — and it's interpolated into both a
/// shell command and a URL below, so a stray quote/space would otherwise
/// produce a broken updater run rather than a clean fallback.
fn sanitize_branch(branch: &str) -> String {
    let ok = !branch.is_empty()
        && branch.len() <= 100
        && branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | '.'))
        && !branch.starts_with('-')
        && !branch.contains("..");
    if ok { branch.to_string() } else { "main".to_string() }
}

/// The shell command that updates tuiui and reloads. On `main` it prefers the
/// prebuilt release binary (a fast download via `install.sh`, jumping straight
/// to the latest release), falling back to a source build; on any other branch
/// (the dev channel) it builds that branch from git. On success it reloads and
/// EXITS so the updater window auto-closes; a failed install or reload drops to
/// a shell.
fn update_command(branch: &str) -> String {
    let other = (!crate::protocol::is_default_instance()).then(crate::protocol::socket_dir);
    update_script(branch, other.as_deref())
}

/// The updater's shell script; `instance` is the directory to reload when it
/// is not the default one.
fn update_script(branch: &str, instance: Option<&std::path::Path>) -> String {
    let branch = sanitize_branch(branch);
    let branch = branch.as_str();
    let repo = crate::REPO_URL;
    let raw = "https://raw.githubusercontent.com/jaylfc/tuiui";
    // Keep the new binary where the running one lives (cargo bin vs ~/.local/bin).
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .map(|d| d.display().to_string())
        .unwrap_or_else(|| "$HOME/.local/bin".into());
    let root_flag = std::env::current_exe().map(|p| cargo_root_flag(&p)).unwrap_or_default();
    let dir = crate::systems::sh_quote(&exe_dir);
    // Reload via the freshly-installed binary's ABSOLUTE path, not a bare
    // `tuiui`. The updater runs in a non-interactive `sh -lc`, whose PATH may
    // not include the install dir (~/.local/bin is added by interactive zsh
    // config, not a login `sh`). If `tuiui reload` isn't found, the install
    // still succeeds but the daemon never restarts onto the new binary — so
    // the running version never changes and the update appears to "keep
    // failing". install.sh lands the binary in `exe_dir` (TUIUI_BIN_DIR), and
    // the cargo `--root` fallback targets the same dir, so `{exe_dir}/tuiui` is
    // the new binary in both paths.
    let mut reload = crate::systems::sh_quote(&format!("{exe_dir}/tuiui"));
    // Reload THIS instance: a bare `reload` would reach the default one.
    if let Some(dir) = instance {
        reload.push_str(&format!(" --instance {}", crate::systems::sh_quote(&dir.to_string_lossy())));
    }
    // Append each step to ~/tuiui-debug.log (same file as dbg_log) so a failed
    // update is visible in the log the user pastes — the install runs in a
    // window whose output is otherwise lost.
    let log = "\"$HOME/tuiui-debug.log\"";
    let private = open_log_step(log);
    // Each message is quoted whole: a path in it must never reach the shell.
    let say = |m: String| format!("echo {} >> {log}", crate::systems::sh_quote(&m));
    let installing = say(format!("update: install -> {exe_dir}"));
    let installed = say(format!("update: install.sh ok; reloading via {reload}"));
    let fell_back = say(format!("update: cargo fallback ok; reloading via {reload}"));
    let built = say(format!("update: cargo ok; reloading via {reload}"));
    // The install worked but this desktop still runs the old build: say so and
    // keep the window, so the reload's own error stays readable.
    let not_reloaded = format!(
        "{}; echo 'Installed, but the reload failed: this desktop still runs the old version.'; exec \"$SHELL\"",
        say("update: installed, but the reload FAILED".into()),
    );
    if branch == "main" {
        format!(
            "clear; echo 'Updating tuiui (latest release)…'; echo; \
{private}; {installing}; \
if TUIUI_BIN_DIR={dir} sh -c 'curl -fsSL {raw}/main/install.sh | sh'; then \
{installed}; echo; echo 'Reloading…'; {reload} reload && exit 0; {not_reloaded}; \
elif cargo install --git {repo}{root_flag} --force; then \
{fell_back}; echo; echo 'Reloading…'; {reload} reload && exit 0; {not_reloaded}; \
else echo \"update: FAILED (install.sh and cargo both failed)\" >> {log}; echo 'Update failed — tuiui not reloaded.'; exec \"$SHELL\"; fi",
        )
    } else {
        format!(
            "clear; echo 'Updating tuiui (branch {branch})…'; echo; \
{private}; echo \"update: cargo install (branch {branch})\" >> {log}; \
if cargo install --git {repo} --branch {branch}{root_flag} --force; then \
{built}; echo; echo 'Reloading…'; {reload} reload && exit 0; {not_reloaded}; \
else echo \"update: FAILED (cargo branch {branch})\" >> {log}; echo 'Update failed — tuiui not reloaded.'; exec \"$SHELL\"; fi",
        )
    }
}

/// A log that the update window creates is for its owner only and begins as
/// `dbg_log` begins it, or the reload at the end of the update empties it.
fn open_log_step(log: &str) -> String {
    format!("(umask 077; [ -s {log} ] || echo '{}' >> {log})", crate::DBG_LOG_HEADER)
}

/// The ` --root <dir>` flag that steers `cargo install` to the running
/// binary's own `bin/` dir (its parent's parent — cargo appends `/bin` to the
/// root), or an empty string when the binary isn't in a `bin/` dir (leaving
/// cargo's default `~/.cargo/bin`). Co-locating the source build with the
/// binary the user actually runs avoids landing a shadowed copy in a different
/// dir, which would make the in-app update silently appear to do nothing.
fn cargo_root_flag(exe: &std::path::Path) -> String {
    match exe
        .parent()
        .filter(|d| d.file_name() == Some(std::ffi::OsStr::new("bin")))
        .and_then(|d| d.parent())
    {
        Some(root) => format!(" --root {}", crate::systems::sh_quote(&root.display().to_string())),
        None => String::new(),
    }
}

/// Whether a too-old apphost with live apps warrants the safety dialog: an
/// incompatible protocol is only worth interrupting the user for when there
/// are actually apps that would die in a restart.
fn needs_apphost_restart(host_proto: u32, min_compat: u32, app_count: usize) -> bool {
    host_proto < min_compat && app_count > 0
}

/// Minimum spacing between desktop-folder `stat` calls in
/// [`SessionCore::poll_desktop_dir`] — cheap, but no reason to hit the
/// filesystem every tick.
const DESKTOP_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether enough time has passed since the last desktop-folder poll to do
/// another one. Pure so the throttle is testable without real sleeps.
fn desktop_poll_due(last_poll: std::time::Instant, now: std::time::Instant) -> bool {
    now.duration_since(last_poll) >= DESKTOP_POLL_INTERVAL
}

/// Whether the desktop folder's modified-time changed since the last observed
/// poll (so it should be rescanned). The very first poll (`last == None`)
/// never counts as a change — it just establishes the baseline, since the
/// desktop was already scanned at startup / by its own actions.
fn desktop_mtime_changed(last: Option<std::time::SystemTime>, current: Option<std::time::SystemTime>) -> bool {
    matches!((last, current), (Some(a), Some(b)) if a != b)
}

/// Rows of the dock right-click context menu (row 2, "Close", renders in the
/// close colour and routes through the confirm-close dialog for apps).
const DOCK_CTX_ROWS: [&str; 4] = ["Minimise", "Maximise", "Close", "Reset size"];

/// The dock context-menu box, just above the dock row, anchored to the clicked
/// pill's x (shared by render + hit-testing so they can never drift).
#[doc(hidden)]
pub fn dock_ctx_rect(anchor_x: i32, w: i32, h: i32) -> Rect {
    let box_w = 14;
    let box_h = DOCK_CTX_ROWS.len() as i32 + 2; // border rows
    let x = anchor_x.clamp(0, (w - box_w).max(0));
    // Sits just above the dock row, but never off the top: on a very short
    // terminal a negative y would push the rows off-screen (unclickable) — and
    // since render and hit-test share this fn, the clamp keeps them aligned.
    let y = (h - 1 - box_h).max(0);
    Rect::new(x, y, box_w, box_h)
}

/// Screen rect of dock context-menu row `i` (the clickable row).
#[doc(hidden)]
pub fn dock_ctx_row_rect(anchor_x: i32, w: i32, h: i32, i: usize) -> Rect {
    let d = dock_ctx_rect(anchor_x, w, h);
    Rect::new(d.x + 1, d.y + 1 + i as i32, d.w - 2, 1)
}

/// The post-update compat dialog box (shared by render + hit-testing).
fn compat_dialog_rect(w: i32, h: i32) -> Rect {
    let box_w = 58.min((w - 2).max(24));
    let box_h = 9.min((h - 1).max(7));
    Rect::new((w - box_w) / 2, ((h - box_h) / 2).max(0), box_w, box_h)
}

/// `(keep-apps, restart-app-server)` button rects of the compat dialog.
fn compat_dialog_buttons(w: i32, h: i32) -> (Rect, Rect) {
    let d = compat_dialog_rect(w, h);
    let by = d.y + d.h - 2;
    // In a dialog narrower than 46 columns they are shorter, so that a
    // click on one is never one on the other.
    let (keep_w, restart_w) = if d.w >= 46 { (16, 24) } else { (11, 9) };
    let keep = Rect::new(d.x + 2, by, keep_w, 1);
    let restart = Rect::new(d.x + d.w - 2 - restart_w, by, restart_w, 1);
    (keep, restart)
}

/// Latest release tag via the web redirect, dodging the rate-limited REST API.
/// `github.com/OWNER/REPO/releases/latest` 302s to `.../releases/tag/vX.Y.Z`;
/// we read the tag straight out of the redirect's `Location` header. install.sh
/// resolves it the same way, for the same reason: the api.github.com endpoint is
/// rate-limited to 60 req/hour/IP and its 403 was surfacing as a false
/// "Couldn't check (offline?)" (and wedging the updater's install path).
fn latest_release_tag(repo: &str) -> Option<String> {
    let url = format!("https://github.com/{repo}/releases/latest");
    let out = std::process::Command::new("curl")
        .args(["-fsSI", "--max-time", "6", &url])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let headers = String::from_utf8_lossy(&out.stdout);
    let location = headers
        .lines()
        .rfind(|l| l.to_ascii_lowercase().starts_with("location:"))
        .and_then(|l| l.split_once(':').map(|(_, v)| v.trim()))?;
    if !location.contains("/releases/tag/") {
        return None;
    }
    let tag = location.rsplit('/').next()?.trim();
    (!tag.is_empty()).then(|| tag.to_string())
}

/// Check whether a newer build is available, comparing against whatever the
/// update channel would actually install, and reporting it in that channel's
/// own terms:
/// - **main** installs the latest prebuilt *release* (via `install.sh`), so we
///   compare the installed semver against the latest release tag and report
///   versions (`v0.2.0 → v0.2.1`). Comparing against the `main` branch tip is a
///   bug: any commit landed on `main` after the last release shows a permanent
///   "update available" that re-installing the same release can never clear,
///   i.e. an update loop.
/// - **dev** builds the branch tip from source — there is no version there, so
///   we compare the installed commit against the branch tip and report short
///   commit hashes.
fn check_for_updates(branch: &str) -> String {
    let branch = sanitize_branch(branch);
    let branch = branch.as_str();
    let repo = crate::REPO_URL.trim_start_matches("https://github.com/");
    let get_json = |path: &str| -> Option<serde_json::Value> {
        let url = format!("https://api.github.com/repos/{repo}/{path}");
        std::process::Command::new("curl")
            .args(["-fsS", "--max-time", "6", "-H", "User-Agent: tuiui", &url])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
    };
    let str_field = |v: &serde_json::Value, k: &str| {
        v.get(k).and_then(|s| s.as_str()).map(str::to_string)
    };

    if branch == "main" {
        // Release channel: compare versions, show versions. Resolve the tag via
        // the web redirect first (not rate-limited), falling back to the REST API
        // only when the redirect can't be parsed.
        let tag = match latest_release_tag(repo)
            .or_else(|| get_json("releases/latest").and_then(|v| str_field(&v, "tag_name")))
        {
            Some(t) => t,
            None => return "Couldn't check (offline?)".to_string(),
        };
        let latest = tag.trim_start_matches('v');
        let cur = crate::VERSION; // CARGO_PKG_VERSION, e.g. "0.2.1"
        // Only offer the update when the release is *strictly newer*: a plain
        // string compare would prompt a downgrade when the local build is ahead
        // of the latest tag — e.g. mid-release-cut, or a dev/source build whose
        // version outruns the published release. A release tag we can't parse is
        // reported as a check failure rather than silently treated as 0.0.0.
        match semver_tuple(latest) {
            Some(l) if Some(l) > semver_tuple(cur) => {
                format!("Update available: v{cur} → v{latest}")
            }
            Some(_) => format!("Up to date (v{cur})"),
            None => format!("Couldn't check (unexpected release tag '{tag}')"),
        }
    } else {
        // Dev channel: compare commits, show short hashes.
        let short = |s: &str| s.chars().take(7).collect::<String>();
        let latest = get_json(&format!("commits/{branch}")).and_then(|v| str_field(&v, "sha"));
        match latest {
            Some(sha) => {
                let cur = crate::GIT_SHA;
                if cur == "unknown" {
                    format!("Latest is {} on {branch} — reinstall to update", short(&sha))
                } else if sha.starts_with(cur) || cur.starts_with(&short(&sha)) {
                    format!("Up to date ({}) on {branch}", short(cur))
                } else {
                    format!("Update available on {branch}: {} → {}", short(cur), short(&sha))
                }
            }
            None => "Couldn't check (offline?)".to_string(),
        }
    }
}

/// Parse a `MAJOR.MINOR.PATCH` version (a leading `v` is tolerated) into a
/// comparable tuple, or `None` if it isn't exactly that. This is a numeric
/// `major.minor.patch` comparison, *not* full semver: any `-pre`/`+build`
/// suffix is dropped before parsing (tuiui only ever ships plain release
/// versions, so pre-release precedence never comes up). Anything that isn't
/// three numeric components — too few, too many, or non-numeric — is `None`, so
/// a malformed release tag surfaces as a check failure instead of silently
/// comparing as `0.0.0`.
fn semver_tuple(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.trim().trim_start_matches('v').split(['-', '+']).next().unwrap_or("");
    let mut it = core.split('.');
    let major = it.next()?.trim().parse::<u64>().ok()?;
    let minor = it.next()?.trim().parse::<u64>().ok()?;
    let patch = it.next()?.trim().parse::<u64>().ok()?;
    if it.next().is_some() {
        return None; // a fourth component → not a MAJOR.MINOR.PATCH version
    }
    Some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In every direction `--` stands right before the two places, so that
    /// neither can be read as an option.
    #[test]
    fn scp_never_reads_a_place_as_an_option() {
        let p = std::path::Path::new("/a/f");
        let cwd = std::path::Path::new("/b");
        let evil = Some(("-oProxyCommand=x".to_string(), Some(2222)));
        let plain = Some(("pi@box".to_string(), None));
        let args = |s: &FmBackend, d: &FmBackend| scp_args(s.as_ref(), d.as_ref(), p, cwd).map(|a| a.join(" "));
        assert_eq!(args(&evil, &None).unwrap(), "-r -P 2222 -- -oProxyCommand=x:/a/f /b/");
        assert_eq!(args(&None, &evil).unwrap(), "-r -P 2222 -- /a/f -oProxyCommand=x:/b/");
        assert_eq!(args(&evil, &plain).unwrap(), "-3 -r -- -oProxyCommand=x:/a/f pi@box:/b/");
        assert_eq!(args(&plain, &None).unwrap(), "-r -- pi@box:/a/f /b/");
        assert_eq!(args(&None, &None), None);
    }

    /// A remote path that a shell could read goes over SFTP; one on this side
    /// never needs it, and plain names keep the command that every scp knows.
    #[test]
    fn scp_keeps_special_remote_names_away_from_the_shell() {
        let here: FmBackend = None;
        let box_: FmBackend = Some(("pi@box".to_string(), Some(2222)));
        let nas: FmBackend = Some(("nas".to_string(), None));
        let sftp = |s: &FmBackend, d: &FmBackend, p: &str, cwd: &str| {
            scp_args(s.as_ref(), d.as_ref(), p.as_ref(), cwd.as_ref()).unwrap().contains(&"-s".to_string())
        };
        for bad in ["/a/$(id)", "/a/`id`", "/a/x;id", "/a/x|id", "/a/x&id", "/a/a b", "/a/it's", "/a/x\nid", "/a/[1] $(id)", "/a/x>y", "/a/\\x", "/a/\"x", "/a/*", "/a/{a,b}", "/a/!x"] {
            assert!(sftp(&box_, &here, bad, "/b"), "{bad:?} read there");
            assert!(sftp(&here, &box_, "/b", bad), "{bad:?} written there");
            assert!(sftp(&nas, &box_, bad, "/b") && sftp(&nas, &box_, "/b", bad), "{bad:?} between two machines");
            assert!(!sftp(&here, &box_, bad, "/b") && !sftp(&box_, &here, "/b", bad), "{bad:?} is on this side only");
        }
        for plain in ["/home/pi/My-file_1.2+3.tar.gz", "/a/Übung/日本", "/a/f~", "/a/C#/x=1,2@3%:"] {
            assert!(!sftp(&box_, &here, plain, plain) && !sftp(&here, &box_, plain, plain), "{plain}");
        }
        assert!(!sftp(&box_, &here, "/a/x[1].png", "/b") && !sftp(&nas, &box_, "/a/x[1].png", "/b"), "read there, with a backslash");
        assert!(sftp(&here, &box_, "/b", "/a/x[1]") && sftp(&nas, &box_, "/b", "/a/x[1]"), "the folder must be that one");
        let args = scp_args(box_.as_ref(), None, "/a/a b".as_ref(), "/c".as_ref()).unwrap();
        assert_eq!(args, ["-s", "-r", "-P", "2222", "--", "pi@box:/a/a b", "/c/"]);
    }

    /// Only the place read on another machine is a pattern to scp.
    #[test]
    fn scp_brings_the_one_file_and_not_what_its_name_matches() {
        let box_: FmBackend = Some(("box".to_string(), None));
        let places = |s: &FmBackend, d: &FmBackend, p: &str, cwd: &str| {
            let args = scp_args(s.as_ref(), d.as_ref(), p.as_ref(), cwd.as_ref()).unwrap();
            args[args.len() - 2..].join(" ")
        };
        for (name, read) in [("a*", "a\\*"), ("q?", "q\\?"), ("x[1].png", "x\\[1\\].png"), ("a\\b", "a\\\\b"), ("plain", "plain")] {
            let p = format!("/a/{name}");
            assert_eq!(places(&box_, &None, &p, "/c[1]"), format!("box:/a/{read} /c[1]/"));
            assert_eq!(places(&box_, &box_, &p, "/c[1]"), format!("box:/a/{read} box:/c[1]/"));
            assert_eq!(places(&None, &box_, &p, "/c"), format!("{p} box:/c/"));
        }
    }

    #[test]
    fn compat_dialog_arms_only_for_old_hosts_with_apps() {
        // Dormant today: MIN_COMPAT is 0, nothing is older than that.
        assert!(!needs_apphost_restart(0, crate::apphost::proto::MIN_COMPAT, 5));
        // When a future release bumps MIN_COMPAT, old hosts with live apps arm
        // the dialog — but an empty apphost just restarts silently.
        assert!(needs_apphost_restart(0, 1, 3));
        assert!(!needs_apphost_restart(0, 1, 0), "no apps → nothing to protect");
        assert!(!needs_apphost_restart(1, 1, 3), "compatible host → no dialog");
        // The current binary pair is always compatible with itself (a const
        // block so a bad MIN_COMPAT bump fails the BUILD, not just this test).
        const {
            // MIN_COMPAT is 0 today, so this reads as "always true" to clippy —
            // but it's a deliberate build-time guard for future bumps.
            #[allow(clippy::absurd_extreme_comparisons)]
            {
                assert!(crate::apphost::proto::PROTO_VERSION >= crate::apphost::proto::MIN_COMPAT);
            }
        }
    }

    #[test]
    fn keep_apps_never_restarts_the_app_server_on_a_narrow_screen() {
        for w in 20..120 {
            let (keep, restart) = compat_dialog_buttons(w, 30);
            for x in keep.x..keep.x + keep.w {
                assert!(!restart.contains(Point::new(x, keep.y)), "{w} columns: {keep:?} {restart:?}");
            }
            let d = compat_dialog_rect(w, 30);
            assert!(keep.x > d.x && restart.x + restart.w < d.x + d.w, "{w} columns: {keep:?} {restart:?} in {d:?}");
        }
    }

    /// The question names the apps of the server that is gone.
    #[test]
    fn another_app_server_closes_the_restart_question() {
        let mut core = SessionCore::new(100, 30, Config::default());
        core.open_compat_dialog();
        core.set_apphost(Box::new(LocalAppHost::new()));
        assert!(!core.compat_dialog_open());
        core.shutdown();
    }

    /// Whoever runs these tests has settings and a desktop of their own.
    #[test]
    fn unit_tests_do_not_write_into_the_real_settings_or_desktop() {
        let tmp = std::env::temp_dir();
        let config = Config::path().unwrap();
        assert!(config.starts_with(&tmp), "{config:?}");
        // Made for this run, by this run: nobody else's files are in it.
        let dir = config.parent().unwrap().metadata().unwrap();
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&dir.permissions()) & 0o777, 0o700);
        assert_ne!(reopen_hint_path().parent(), Some(crate::protocol::socket_dir().as_path()));
    }

    #[test]
    fn restarting_the_app_server_from_settings_asks_first() {
        let mut core = SessionCore::new(100, 30, Config::default());
        core.apply(ClientMsg::Launch {
            name: "work".into(),
            command: "sleep".into(),
            args: vec!["300".into()],
            cwd: None,
            maximized: false,
            answers: Vec::new(),
            answer_timeout: 0,
            token: None,
        });
        assert_eq!(core.host_app_count(), 1);
        // The row in Settings, Updates: one Enter closed every app before.
        let row = |core: &mut SessionCore| {
            core.open_settings();
            let s = core.focused_settings_mut().unwrap();
            s.set_apphost_outdated(true);
            s.select_restart_row_for_test();
            core.apply(ClientMsg::SettingsToggle);
        };
        for keep in [ClientMsg::ConfirmCloseYes, ClientMsg::ConfirmCloseNo] {
            row(&mut core);
            assert!(core.compat_dialog_open() && !core.reload, "it asks");
            assert!(core.frame_flags().confirm_close_nav, "the keys go to the dialog");
            core.apply(keep);
            assert!(!core.compat_dialog_open() && !core.reload, "Enter alone and Esc keep the apps");
        }
        row(&mut core);
        core.apply(ClientMsg::Key(b"\t".to_vec()));
        core.apply(ClientMsg::ConfirmCloseYes);
        assert!(core.reload, "selected and confirmed");
        core.shutdown();
    }

    /// A fully controllable apphost for the seat-watch unit tests: the test
    /// decides when an app is alive, dies, and with what code. Exit codes
    /// survive `remove` (like the real host's bounded exit memory), and a
    /// deliberate `kill` leaves no code (like the real host).
    struct SeatTestHost {
        inner: std::sync::Arc<std::sync::Mutex<SeatTestState>>,
    }
    struct SeatTestState {
        next: u64,
        alive: HashMap<u64, bool>,
        exits: HashMap<u64, u32>,
        /// When set, `spawn` fails (tsk-cednkh round-2 item 4: a restart
        /// whose launch errors must keep a restart pending, not stick the
        /// seat with `running = true`).
        fail_spawn: bool,
        /// When set, `spawn` SUCCEEDS but the program exits fast with code 0
        /// (tsk-cednkh final review item D): the window exists, the child is
        /// already dead, and its exit code is 0. A launch that exits 0 on
        /// purpose is a successful spawn, not a failed one.
        fast_exit_zero: bool,
        /// The connection to this host has ended.
        lost: bool,
        by_service: bool,
        /// Somebody confirmed that it ends.
        confirmed: bool,
        metas: HashMap<u64, Vec<u8>>,
    }
    impl SeatTestHost {
        fn new() -> SeatTestHost {
            SeatTestHost { inner: std::sync::Arc::new(std::sync::Mutex::new(SeatTestState { next: 0, alive: HashMap::new(), exits: HashMap::new(), fail_spawn: false, fast_exit_zero: false, lost: false, by_service: false, confirmed: false, metas: HashMap::new() })) }
        }
        /// Spawn an app the test controls; returns its id (it starts alive).
        fn spawn_app(&mut self) -> AppId {
            let mut st = self.inner.lock().unwrap();
            st.next += 1;
            let id = AppId(st.next);
            st.alive.insert(id.0, true);
            id
        }
        /// A handle the test keeps to drive the app from outside the core.
        fn ctl(&self) -> std::sync::Arc<std::sync::Mutex<SeatTestState>> {
            self.inner.clone()
        }
    }
    impl AppHost for SeatTestHost {
        fn spawn(&mut self, _cmd: &str, _args: &[String], _cwd: Option<&std::path::Path>, _cols: i32, _rows: i32) -> std::io::Result<AppId> {
            let fast_exit_zero = {
                let st = self.inner.lock().unwrap();
                if st.fail_spawn {
                    return Err(std::io::Error::other("seat test: spawn disabled"));
                }
                st.fast_exit_zero
            };
            if fast_exit_zero {
                // A successful spawn whose program exits fast with code 0:
                // the id is handed out, the child is already dead, and the
                // exit code is 0 (a clean exit, never a crash).
                let mut st = self.inner.lock().unwrap();
                st.next += 1;
                let id = AppId(st.next);
                st.alive.insert(id.0, false);
                st.exits.insert(id.0, 0);
                return Ok(id);
            }
            Ok(self.spawn_app())
        }
        fn input(&mut self, _id: AppId, _bytes: &[u8]) {}
        fn resize(&mut self, _id: AppId, _cols: i32, _rows: i32) {}
        fn kill(&mut self, id: AppId) {
            self.inner.lock().unwrap().alive.insert(id.0, false);
        }
        fn is_alive(&mut self, id: AppId) -> bool {
            *self.inner.lock().unwrap().alive.get(&id.0).unwrap_or(&false)
        }
        fn take_exit_code(&mut self, id: AppId) -> Option<u32> {
            self.inner.lock().unwrap().exits.remove(&id.0)
        }
        fn snapshot(&self, _id: AppId) -> Option<crate::buffer::CellBuffer> {
            Some(crate::buffer::CellBuffer::new(4, 2))
        }
        fn placements(&self, _id: AppId) -> Vec<crate::kittygfx::Placement> { Vec::new() }
        fn image_png(&self, _id: AppId, _image_id: u32) -> Option<Vec<u8>> { None }
        fn list(&self) -> Vec<AppId> {
            self.inner.lock().unwrap().alive.iter().filter(|(_, a)| **a).map(|(k, _)| AppId(*k)).collect()
        }
        fn set_meta(&mut self, id: AppId, meta: Vec<u8>) {
            self.inner.lock().unwrap().metas.insert(id.0, meta);
        }
        fn meta(&self, id: AppId) -> Option<Vec<u8>> {
            self.inner.lock().unwrap().metas.get(&id.0).cloned()
        }
        fn connection_lost(&self) -> bool { self.inner.lock().unwrap().lost }
        fn kept_by_service(&self) -> Option<u32> { self.inner.lock().unwrap().by_service.then_some(7) }
        fn stop_confirmed(&self) -> bool { self.inner.lock().unwrap().confirmed }
        fn remove(&mut self, id: AppId) {
            // Like the real host: the exit code survives the removal (bounded
            // memory), a deliberate kill left none.
            self.inner.lock().unwrap().alive.remove(&id.0);
        }
    }

    /// One enabled seat of this instance.
    fn one_seat(name: &str) -> crate::seats::Seats {
        let args: Vec<String> = [name, "--cwd", "/", "--", "sleep", "300"].map(String::from).to_vec();
        let seat = crate::seats::parse_add(&args, std::path::Path::new("/"), &crate::seats::Scope::current()).unwrap();
        crate::seats::Seats { seats: vec![seat] }
    }

    fn core_with_seat(host: &SeatTestHost) -> SessionCore {
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(SeatTestHost { inner: host.ctl() }));
        core.seat_source_override = Some(one_seat("s"));
        core.launch("s".into(), "sleep".into(), vec!["300".into()]);
        core.launch("plain".into(), "sleep".into(), vec!["300".into()]);
        core.sync_app_meta();
        core
    }

    /// Only the connection ended and the app server still runs: no app may be
    /// killed, neither through the old connection nor through the new one, where
    /// the same ids stand for the same apps. No seat is opened a second time.
    #[test]
    fn a_lost_connection_alone_ends_no_app() {
        let host = SeatTestHost::new();
        let mut core = core_with_seat(&host);
        host.ctl().lock().unwrap().lost = true;
        core.notice_lost_app_server();
        assert!(core.contents.is_empty(), "windows of an app server out of reach are gone");
        host.ctl().lock().unwrap().lost = false;
        core.finish_replacement(Replaced::Up(Box::new(SeatTestHost { inner: host.ctl() })));
        assert_eq!(host.ctl().lock().unwrap().alive.values().filter(|a| **a).count(), 2, "both apps still run");
        assert_eq!(core.contents.len(), 2, "both windows are back");
        core.step_seat_watch();
        assert_eq!(core.seat_watch_for_test("s"), Some((None, 0)), "nothing is restarted");
        assert_eq!(core.tray.notif_count(), 0);
    }

    /// An app server of the installed service that was stopped on purpose stays
    /// stopped, until an app is opened. Any other is started after the pause.
    #[test]
    fn the_next_app_server_is_left_to_the_service_that_ran_the_last_one() {
        let long_ago = std::time::Instant::now().checked_sub(REPLACE_BACKOFF);
        for (by_service, confirmed) in [(true, false), (true, true), (false, false)] {
            let host = SeatTestHost::new();
            let mut core = core_with_seat(&host);
            host.ctl().lock().unwrap().confirmed = confirmed;
            host.ctl().lock().unwrap().by_service = by_service;
            host.ctl().lock().unwrap().lost = true;
            core.notice_lost_app_server();
            assert!(core.apphost_replace_pending(), "the daemon keeps looking with nobody attached");
            assert_eq!(core.next_server_due(|| false), NextServer::Wait, "whoever ended it may still be at it");
            core.lost.as_mut().unwrap().looked = None;
            assert_eq!(core.next_server_due(|| true), NextServer::Connect, "one that listens is used at once, but none is started");
            core.replace_state = long_ago;
            core.lost.as_mut().unwrap().looked = None;
            let due = core.next_server_due(|| false);
            if by_service && !confirmed {
                assert_eq!(due, NextServer::StartIfStopped(7), "the service runs, but nobody confirmed a stop");
                core.start_replacement(|| Replaced::Off(Some("stays off")));
                let off = core.wait_for_replacement(std::time::Duration::from_secs(5)).unwrap();
                core.finish_replacement(off);
                assert_eq!(core.tray.notif_count(), 1, "the person is told");
                core.replace_state = long_ago;
                for _ in 0..2 {
                    core.lost.as_mut().unwrap().looked = None;
                    assert_eq!(core.next_server_due(|| false), NextServer::Wait, "asked once");
                }
                core.lost.as_mut().unwrap().looked = None;
                assert_eq!(core.next_server_due(|| true), NextServer::Connect, "`tuiui start` started one");
            } else {
                assert_eq!(due, if by_service { NextServer::Wait } else { NextServer::Start });
            }
            core.launch("asked".into(), "sleep".into(), vec!["300".into()]);
            assert_eq!(core.next_server_due(|| false), NextServer::Start, "somebody opens an app");
            core.start_replacement(|| Replaced::Failed(std::io::Error::other("test")));
            let failed = core.wait_for_replacement(std::time::Duration::from_secs(5)).unwrap();
            core.finish_replacement(failed);
            assert_eq!(core.next_server_due(|| true), NextServer::Wait, "a failed try is not repeated at once");
        }
    }

    /// It was stopped by nobody's wish, but the next one did not start at once.
    #[test]
    fn a_comeback_that_failed_is_tried_again() {
        let long_ago = std::time::Instant::now().checked_sub(REPLACE_BACKOFF);
        let host = SeatTestHost::new();
        let mut core = core_with_seat(&host);
        host.ctl().lock().unwrap().by_service = true;
        host.ctl().lock().unwrap().lost = true;
        core.notice_lost_app_server();
        core.replace_state = long_ago;
        assert_eq!(core.next_server_due(|| false), NextServer::StartIfStopped(7));
        core.start_replacement(|| Replaced::Failed(std::io::Error::other("test")));
        let failed = core.wait_for_replacement(std::time::Duration::from_secs(5)).unwrap();
        core.finish_replacement(failed);
        assert_eq!(core.next_server_due(|| false), NextServer::Wait);
        core.replace_state = long_ago;
        assert_eq!(core.next_server_due(|| false), NextServer::Start);
    }

    /// The seat comes back with the next app server, the plain app does not, and
    /// a seat that takes the app server down each time is given up in the end.
    #[test]
    fn a_seat_that_takes_the_app_server_down_is_given_up() {
        let mut host = SeatTestHost::new();
        let mut core = core_with_seat(&host);
        for round in 1..=crate::seatwatch::GIVE_UP_COUNT {
            host.ctl().lock().unwrap().lost = true;
            core.notice_lost_app_server();
            host = SeatTestHost::new();
            core.finish_replacement(Replaced::Up(Box::new(SeatTestHost { inner: host.ctl() })));
            let (restart, exits) = core.seat_watch_for_test("s").unwrap();
            assert_eq!(exits, round);
            assert_eq!(restart.is_some(), round < crate::seatwatch::GIVE_UP_COUNT);
            core.step_seat_watch_at(restart.unwrap_or(u64::MAX));
            let open: Vec<&str> = core.app_keys.values().map(String::as_str).collect();
            assert_eq!(open, if restart.is_some() { vec!["s"] } else { vec![] }, "round {round}");
        }
        assert!(!core.replace_attempted, "an old build is still replaced once it is idle");
    }

    /// A seat that ran healthily for over ten minutes and then crashes is
    /// fresh: the give-up count starts over (tsk-cednkh fix round). The seat
    /// carries four prior exits inside the window, so the crash is the fifth:
    /// at f0b8bea the alive branch notes the start on EVERY tick, `last_start`
    /// ends up one second old, the ten-minute reset never fires, and this
    /// crash gives up (count 5) instead of restarting after 5 s (count 1).
    #[test]
    fn a_ten_minute_healthy_run_resets_the_give_up_count() {
        let dir = std::env::temp_dir().join(format!("seatwatch-reset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut host = SeatTestHost::new();
        let aid = host.spawn_app();
        let ctl = host.ctl();
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        // Hermetic: the watch persists into the private dir, the seats come
        // from the override, never from the real config or socket dirs.
        core.seat_watch_dir_override = Some(dir.clone());
        let mut seats = crate::seats::Seats::default();
        seats.seats.push(crate::seats::Seat {
            name: "sleeper".into(),
            cwd: dir.to_string_lossy().into_owned(),
            max: false,
            command: "sleep".into(),
            args: vec![],
            answers: vec![],
            answer_timeout: None,
            enabled: true,
            instance: None,
        });
        core.seat_source_override = Some(seats);
        // The seat's app window, as a launch would have registered it.
        let win = WindowId(1);
        core.contents.insert(win, WinContent::App(aid));
        core.app_keys.insert(win, "sleeper".into());
        // Four prior crashes inside the give-up window (relative to t=701:
        // 701-100=601 s, well inside the 30 min).
        core.seed_seat_watch_exits_for_test("sleeper", &[100, 200, 300, 400]);
        // The app runs: step the watch every second for a full ten minutes.
        for t in 0..=700u64 {
            core.step_seat_watch_at(t);
        }
        // The app dies with code 3 after the healthy run.
        {
            let mut st = ctl.lock().unwrap();
            st.alive.insert(aid.0, false);
            st.exits.insert(aid.0, 3);
        }
        core.step_seat_watch_at(701);
        // The healthy run reset the count: this is the FIRST exit again, so
        // the restart comes after the first delay (5 s) and the count is 1.
        assert_eq!(
            core.seat_watch_for_test("sleeper"),
            Some((Some(706), 1)),
            "a seat that ran 700 s must be fresh: the crash restarts after 5 s with count 1"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_poll_is_throttled() {
        let t0 = std::time::Instant::now();
        assert!(!desktop_poll_due(t0, t0), "no time has passed yet");
        assert!(!desktop_poll_due(t0, t0 + std::time::Duration::from_secs(1)), "under the interval");
        assert!(desktop_poll_due(t0, t0 + DESKTOP_POLL_INTERVAL), "interval elapsed");
        assert!(desktop_poll_due(t0, t0 + std::time::Duration::from_secs(60)), "well past the interval");
    }

    #[test]
    fn desktop_mtime_change_detection() {
        let a = std::time::SystemTime::UNIX_EPOCH;
        let b = a + std::time::Duration::from_secs(1);
        assert!(!desktop_mtime_changed(None, None), "nothing observed yet");
        assert!(!desktop_mtime_changed(None, Some(a)), "first poll only sets the baseline");
        assert!(!desktop_mtime_changed(Some(a), Some(a)), "unchanged mtime");
        assert!(desktop_mtime_changed(Some(a), Some(b)), "mtime moved forward");
        assert!(!desktop_mtime_changed(Some(a), None), "folder vanished: no reload, just note it");
    }

    #[test]
    fn main_update_prefers_prebuilt_release() {
        let cmd = update_command("main");
        assert!(cmd.contains("install.sh"), "fast path is the prebuilt release: {cmd}");
        assert!(cmd.contains("cargo install --git"), "with a source fallback");
        assert!(cmd.contains("/tuiui' reload"), "reloads via the installed binary's absolute path: {cmd}");
        assert!(!cmd.contains("; tuiui reload"), "must not rely on PATH-resolving a bare `tuiui`: {cmd}");
        assert!(cmd.contains("tuiui-debug.log"), "logs each step to the debug log");
        assert!(cmd.contains("exit 0"), "exits so the updater window auto-closes");
        assert!(!cmd.contains("--branch"), "main needs no branch flag");
    }

    #[test]
    fn update_script_survives_any_instance_path() {
        let dir = std::path::Path::new("/tmp/a\"b $(boom) 'c");
        for branch in ["main", "dev"] {
            let script = update_script(branch, Some(dir));
            let quoted = crate::systems::sh_quote(&dir.to_string_lossy());
            assert!(script.contains(&format!("/tuiui' --instance {quoted} reload")), "{script}");
            // Inside double quotes the shell would run the $(...).
            assert!(script.contains(&format!("{}; ", open_log_step("\"$HOME/tuiui-debug.log\""))), "{script}");
            assert!(!script.contains("echo \"update: install.sh ok") && !script.contains("echo \"update: cargo ok"), "{script}");
            // Parse only (-n): nothing in the script runs.
            let o = std::process::Command::new("sh").args(["-n", "-c", &script]).output().unwrap();
            assert!(o.status.success(), "{branch}: {o:?}\n{script}");
        }
    }

    #[test]
    fn the_update_window_begins_a_new_log_with_the_header_and_leaves_another_alone() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("tuiui-uplog-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let step = || {
            let o = std::process::Command::new("sh").args(["-c", &open_log_step("\"$L\"")]).env("L", &path).output().unwrap();
            assert!(o.status.success(), "{o:?}");
            std::fs::read_to_string(&path).unwrap()
        };
        let header = format!("{}\n", crate::DBG_LOG_HEADER);
        assert_eq!(step(), header);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(step(), header, "once");
        let _ = std::fs::remove_file(&path);
    }

    /// A reload that fails (say the installed build is too old to know
    /// `--instance`) must not look like a finished update.
    #[test]
    fn update_script_reports_a_failed_reload() {
        for branch in ["main", "dev"] {
            let script = update_script(branch, None);
            assert!(!script.contains("reload; exit 0"), "{script}");
            assert_eq!(script.matches("reload && exit 0; ").count(), if branch == "main" { 2 } else { 1 }, "{script}");
            assert!(script.contains("update: installed, but the reload FAILED"), "{script}");
        }
    }

    #[test]
    fn cargo_root_targets_the_running_bin_dir() {
        use std::path::Path;
        // A binary in a `bin/` dir → cargo is steered to the parent (it appends
        // `/bin`), so the source build lands next to the running binary.
        assert_eq!(cargo_root_flag(Path::new("/home/jay/.local/bin/tuiui")), " --root '/home/jay/.local'");
        assert_eq!(cargo_root_flag(Path::new("/home/jay/.cargo/bin/tuiui")), " --root '/home/jay/.cargo'");
        // Not in a `bin/` dir → no `--root` (leave cargo's default).
        assert_eq!(cargo_root_flag(Path::new("/opt/tuiui/tuiui")), "");
        assert_eq!(cargo_root_flag(Path::new("tuiui")), "");
    }

    #[test]
    fn dev_channel_builds_from_branch() {
        let cmd = update_command("dev");
        assert!(cmd.contains("cargo install --git"), "dev builds from source");
        assert!(cmd.contains("--branch dev"), "on the dev branch: {cmd}");
        assert!(!cmd.contains("install.sh"), "no prebuilt release off main");
    }

    #[test]
    fn junk_branch_falls_back_to_main() {
        // A hand-edited / typo'd config branch must never leak shell syntax or a
        // broken ref into the updater command or the check URL.
        for junk in ["x; rm -rf ~", "a b", "evil'", "--force", "..", ""] {
            assert_eq!(sanitize_branch(junk), "main", "rejected: {junk:?}");
            let cmd = update_command(junk);
            assert!(cmd.contains("install.sh"), "junk → the safe main path: {cmd}");
            assert!(!cmd.contains("rm -rf"), "no injected payload survives: {cmd}");
        }
        // Legitimate branch names are preserved.
        for ok in ["dev", "main", "feature/x", "release-1.2", "v0.2.0"] {
            assert_eq!(sanitize_branch(ok), ok);
        }
    }

    #[test]
    fn semver_tuple_orders_versions_and_never_downgrades() {
        // Newer release than installed → an update is offered.
        assert!(semver_tuple("0.2.2") > semver_tuple("0.2.1"));
        assert!(semver_tuple("0.3.0") > semver_tuple("0.2.9"));
        assert!(semver_tuple("1.0.0") > semver_tuple("0.9.9"));
        // Installed >= latest release → no downgrade prompt.
        assert!(semver_tuple("0.2.0") <= semver_tuple("0.2.1"), "local ahead of release");
        assert!(semver_tuple("0.2.1") <= semver_tuple("0.2.1"), "equal = up to date");
        // Leading v and (ignored) pre-release/build suffixes parse to the core.
        assert_eq!(semver_tuple("v0.2.1"), Some((0, 2, 1)));
        assert_eq!(semver_tuple("0.2.1-rc1"), Some((0, 2, 1)));
        // Anything that isn't exactly MAJOR.MINOR.PATCH is None (→ "couldn't
        // check"), not a silent 0.0.0 / truncation.
        assert_eq!(semver_tuple("0.2"), None, "too few components");
        assert_eq!(semver_tuple("0.2.1.4"), None, "too many components");
        assert_eq!(semver_tuple("not-a-version"), None);
        assert_eq!(semver_tuple(""), None);
        assert_eq!(semver_tuple("v"), None);
    }

    fn placement(x: i32, y: i32) -> crate::protocol::ImagePlacement {
        crate::protocol::ImagePlacement {
            id: 1,
            rect: Rect::new(x, y, 4, 3),
            cols: 4,
            rows: 3,
            visible: true,
        }
    }

    #[test]
    fn sanitize_drops_unaddressable_and_offscreen_placements() {
        let mut images = vec![
            placement(0, 0),     // kept: top-left corner
            placement(-2, 5),    // dropped: negative x (CUP param would be ≤ 0)
            placement(5, -1),    // dropped: negative y
            placement(100, 5),   // dropped: origin past the right edge
            placement(5, 30),    // dropped: origin past the bottom edge
            placement(99, 29),   // kept: last addressable cell
        ];
        sanitize_images(&mut images, 100, 30);
        let origins: Vec<(i32, i32)> = images.iter().map(|p| (p.rect.x, p.rect.y)).collect();
        assert_eq!(origins, vec![(0, 0), (99, 29)]);
    }

    /// (e) A window bound to a respawned app survives `reap_dead`; a window
    /// bound to a genuinely dead app does not (negative control, so the test
    /// would notice if `reap_dead` stopped working at all).
    #[test]
    fn respawned_app_window_survives_reap_dead() {
        let mut core = SessionCore::new(80, 24, Config::load());
        let sh = |script: &str| -> Vec<String> { vec!["-c".into(), script.into()] };
        let live = core.apphost.spawn("sh", &sh("sleep 30"), None, 80, 24).unwrap();
        let dead = core.apphost.spawn("sh", &sh("exit 0"), None, 80, 24).unwrap();
        let (live_win, dead_win) = (WindowId(1), WindowId(2));
        core.contents.insert(live_win, WinContent::App(live));
        core.contents.insert(dead_win, WinContent::App(dead));
        let old_pid = core.apphost.pid(live).unwrap();
        let new_pid = core.apphost.respawn(live, None, Some(&sh("sleep 31")), None).unwrap().unwrap();
        assert_ne!(old_pid, new_pid);
        // Wait for the dead app to actually be dead.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while core.apphost.is_alive(dead) {
            assert!(std::time::Instant::now() < deadline, "exit 0 never exited");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        core.reap_dead();
        assert!(core.contents.contains_key(&live_win), "respawned app's window must survive reap_dead");
        assert!(!core.contents.contains_key(&dead_win), "a dead app's window must be reaped");
        core.apphost.kill(live);
    }

    /// (tsk-cednkh round-2 item 1, the sw4 flake) An app that dies BETWEEN the
    /// seat watch's `is_alive` check and `reap_dead`'s must still get its
    /// restart scheduled. The daemon steps the watch and then reaps in the same
    /// tick; before the fix `reap_dead` closed the window without the watch
    /// ever draining the exit, so no restart was scheduled and the seat was
    /// lost for the rest of the session.
    #[test]
    fn seat_exit_between_watch_and_reap_still_restarts() {
        let dir = std::env::temp_dir().join(format!("seatwatch-reaprace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut host = SeatTestHost::new();
        let aid = host.spawn_app();
        let ctl = host.ctl();
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        // Hermetic: the watch persists into the private dir, the seats come
        // from the override, never from the real config or socket dirs.
        core.seat_watch_dir_override = Some(dir.clone());
        let mut seats = crate::seats::Seats::default();
        seats.seats.push(crate::seats::Seat {
            name: "sleeper".into(),
            cwd: dir.to_string_lossy().into_owned(),
            max: false,
            command: "sleep".into(),
            args: vec![],
            answers: vec![],
            answer_timeout: None,
            enabled: true,
            instance: None,
        });
        core.seat_source_override = Some(seats);
        // The seat's app window, as a launch would have registered it.
        let win = WindowId(1);
        core.contents.insert(win, WinContent::App(aid));
        core.app_keys.insert(win, "sleeper".into());
        // The app is ALIVE when the watch steps: the watch notes the start and
        // schedules no restart.
        core.step_seat_watch_at(1000);
        assert_eq!(
            core.seat_watch_for_test("sleeper"),
            Some((None, 0)),
            "a live app must schedule no restart"
        );
        // The app dies AFTER the watch stepped but BEFORE reap_dead checks.
        {
            let mut st = ctl.lock().unwrap();
            st.alive.insert(aid.0, false);
            st.exits.insert(aid.0, 3);
        }
        // reap_dead runs. It must handle the exit (schedule the restart) BEFORE
        // it closes the window, or the seat is lost.
        core.reap_dead();
        let (restart_at, exits) = core
            .seat_watch_for_test("sleeper")
            .expect("the seat must have a watch entry");
        assert!(
            restart_at.is_some(),
            "an exit between the watch and the reap must still schedule a restart"
        );
        assert_eq!(exits, 1, "the exit is counted exactly once");
        assert!(
            !core.contents.contains_key(&win),
            "reap_dead must still close the dead window"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (tsk-cednkh final review item A; 13092 test-hygiene fix) An in-process
    /// core (a test, a client process, never the daemon) must NEVER write the
    /// watch file into the real socket dir: only the daemon owns `seatwatch.toml`
    /// there, and a stray write would clobber the daemon's exit counts and
    /// pending restart. A core that never had `load_seat_watch` called stays
    /// write-silent even when a seat dies.
    ///
    /// 13092: this test used to run against the REAL `socket_dir()` and
    /// `remove_file` the live `seatwatch.toml` at start AND cleanup, so a local
    /// `cargo test` would wipe a running daemon's restart state. It now points
    /// the "dir a non-daemon core would write into" at a temp dir, plants a file
    /// there to prove the old code wiped it, asserts the real socket dir is
    /// untouched, and never deletes a live path.
    #[test]
    fn an_in_process_core_never_writes_the_watch_file() {
        // The real socket dir must stay untouched by this test (13092): record
        // whether a live watch file is present so we can assert it survived.
        let real_dir = crate::protocol::socket_dir();
        let real_state = real_dir.join("seatwatch.toml");
        let real_existed = real_state.exists();

        // A TEMP dir standing in for "the dir a non-daemon core would write
        // into". Plant a file: the pre-fix test logic (`remove_file` on the
        // target) would delete it, proving the old code wiped live state.
        let dir = std::env::temp_dir().join(format!("seatwatch-inprocess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("seatwatch.toml");
        std::fs::write(&state, b"# planted by the test\n").unwrap();
        // The pre-fix test would `remove_file` this. Assert it is NOT deleted
        // merely by an in-process core running (the core must not write here).
        assert!(state.exists(), "the planted file must exist before the core runs");

        let mut seats = crate::seats::Seats::default();
        seats.seats.push(crate::seats::Seat {
            name: "sleeper".into(),
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            max: false,
            command: "sleep".into(),
            args: vec![],
            answers: vec![],
            answer_timeout: None,
            enabled: true,
            instance: None,
        });
        let mut host = SeatTestHost::new();
        let aid = host.spawn_app();
        let ctl = host.ctl();
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        // NO load_seat_watch call: this core is in-process (like a test).
        core.seat_source_override = Some(seats);
        let win = WindowId(1);
        core.contents.insert(win, WinContent::App(aid));
        core.app_keys.insert(win, "sleeper".into());
        core.step_seat_watch_at(1000);
        // The app dies with a crash code: the watch schedules a restart, and
        // `step_seat_watch_at` ends with persist_seat_watch, which is the
        // write this test forbids for a non-daemon core.
        {
            let mut st = ctl.lock().unwrap();
            st.alive.insert(aid.0, false);
            st.exits.insert(aid.0, 3);
        }
        core.step_seat_watch_at(1001);
        assert!(
            core.seat_watch_for_test("sleeper").map(|e| e.0).unwrap().is_some(),
            "the crash must still schedule a restart in memory"
        );
        // The in-process core must not have written into the temp dir either:
        // the planted file is still there (unchanged), and the real socket dir
        // is untouched (13092).
        assert!(
            state.exists(),
            "an in-process core must not write into the watch dir: {} must survive",
            state.display()
        );
        assert_eq!(
            real_state.exists(),
            real_existed,
            "this test must not create or delete the real {} (13092)",
            real_state.display()
        );

        // Negative control: a core WITH the daemon's dir still writes it, so
        // the test above would notice if persistence stopped working entirely.
        let dir2 = std::env::temp_dir().join(format!("seatwatch-daemon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir2);
        std::fs::create_dir_all(&dir2).unwrap();
        let mut host2 = SeatTestHost::new();
        let aid2 = host2.spawn_app();
        let mut core2 = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host2));
        core2.seat_watch_dir_override = Some(dir2.clone());
        let mut seats2 = crate::seats::Seats::default();
        seats2.seats.push(crate::seats::Seat {
            name: "sleeper".into(),
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            max: false,
            command: "sleep".into(),
            args: vec![],
            answers: vec![],
            answer_timeout: None,
            enabled: true,
            instance: None,
        });
        core2.seat_source_override = Some(seats2);
        let win2 = WindowId(1);
        core2.contents.insert(win2, WinContent::App(aid2));
        core2.app_keys.insert(win2, "sleeper".into());
        core2.step_seat_watch_at(2000);
        assert!(
            dir2.join("seatwatch.toml").exists(),
            "a core with the daemon's dir must still persist the watch"
        );
        let _ = std::fs::remove_dir_all(&dir2);
        // Cleanup touches ONLY the temp dir this test created (13092): never
        // the real socket dir.
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (tsk-cednkh final review item E) A deliberate kill must fail closed like
    /// `tuiui kill-app` when the seats file cannot be READ: the seat may still
    /// be an enabled seat whose restart the daemon owes, and "could not check"
    /// is not "not a seat". Pre-fix, `disable_seat_for_name` read the file
    /// through `load_seats`, which swallows a read error into an empty list, so
    /// an unreadable seats.toml looked like "no such seat" and the kill went
    /// through (returning true), leaving the seat enabled and restartable.
    /// A MISSING file stays fine (no seats, nothing to disable, kill allowed).
    #[test]
    fn a_disable_fails_closed_when_the_seats_file_cannot_be_read() {
        let dir = std::env::temp_dir().join(format!("seatwatch-disableread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seats_file = dir.join("seats.toml");
        std::fs::write(&seats_file, "[[seat]]\nname = \"sleeper\"\ncwd = \"/tmp\"\ncommand = \"sleep\"\n").unwrap();
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(SeatTestHost::new()));
        core.seats_file_override = Some(seats_file.clone());
        // Unreadable file: not a missing file, a file that cannot be read.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&seats_file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let refused = core.disable_seat_for_name("sleeper");
        std::fs::set_permissions(&seats_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            !refused,
            "a seats file that cannot be read must fail closed: the kill is refused, \
             like tuiui kill-app (the seat may still be enabled and restartable)"
        );
        // A missing file is NOT an error: no seats, nothing to disable, the
        // kill is allowed (the daemon cannot restart what was never saved).
        let _ = std::fs::remove_file(&seats_file);
        assert!(
            core.disable_seat_for_name("sleeper"),
            "a missing seats file holds no seats, so the kill is allowed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (tsk-cednkh round-2 item 2) A daemon reload must not lose the seat
    /// watch: the exit counts, the give-up flag, and any pending restart.
    /// State one core saved is loaded by a new core, and the pending
    /// restart fires. In-process cores that never call `load_seat_watch`
    /// stay empty.
    #[test]
    fn reload_keeps_the_seat_watch_state_and_fires_a_pending_restart() {
        let dir = std::env::temp_dir().join(format!("seatwatch-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut seats = crate::seats::Seats::default();
        seats.seats.push(crate::seats::Seat {
            name: "sleeper".into(),
            cwd: dir.to_string_lossy().into_owned(),
            max: false,
            command: "sleep".into(),
            args: vec![],
            answers: vec![],
            answer_timeout: None,
            enabled: true,
            instance: None,
        });
        // The old daemon: a crash at t=100 schedules a restart at t=105.
        {
            let mut host = SeatTestHost::new();
            let aid = host.spawn_app();
            let ctl = host.ctl();
            let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
            core.seat_watch_dir_override = Some(dir.clone());
            core.seat_source_override = Some(seats.clone());
            let win = WindowId(1);
            core.contents.insert(win, WinContent::App(aid));
            core.app_keys.insert(win, "sleeper".into());
            core.step_seat_watch_at(95);
            {
                let mut st = ctl.lock().unwrap();
                st.alive.insert(aid.0, false);
                st.exits.insert(aid.0, 3);
            }
            core.step_seat_watch_at(100);
            // The step persisted the state (restart at 105, one exit).
        }
        // The new daemon core loads the saved state from the socket dir...
        let host = SeatTestHost::new();
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        core.seat_watch_dir_override = Some(dir.clone());
        core.load_seat_watch(&dir);
        assert_eq!(
            core.seat_watch_for_test("sleeper"),
            Some((Some(105), 1)),
            "the reload must keep the pending restart and the exit count"
        );
        // ...and the pending restart fires when its time comes.
        core.seat_source_override = Some(seats);
        core.step_seat_watch_at(106);
        let (restart_at, exits) = core
            .seat_watch_for_test("sleeper")
            .expect("the seat keeps its watch entry");
        assert!(restart_at.is_none(), "the pending restart fired");
        assert_eq!(exits, 1, "firing a restart does not count another exit");
        assert!(
            core.contents.values().any(|c| matches!(c, WinContent::App(_))),
            "the relaunch opened a window for the seat"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A seat that had crashed and waits for its restart is not opened by the
    /// desktop after `tuiui kill`, nor by one after a start of the machine.
    #[test]
    fn a_pending_restart_ends_with_the_desktop_and_with_the_machine() {
        let dir = std::env::temp_dir().join(format!("seatwatch-ends-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let desktop = || {
            let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(SeatTestHost::new()));
            core.load_seat_watch(&dir);
            core
        };
        let crashed = |start: Option<String>| {
            let mut state = SeatWatchState { start, ..Default::default() };
            let entry = state.entry_mut("s");
            entry.watch.note_exit(100);
            entry.restart_at = Some(105);
            seatwatch::save(&dir, &state).unwrap();
        };
        let pending = |core: &SessionCore| core.seat_watch_for_test("s").and_then(|(at, _)| at);

        crashed(crate::atstart::this_start());
        let mut core = desktop();
        assert_eq!(pending(&core), Some(105), "a reload keeps it");
        core.shutdown();
        let core = desktop();
        assert_eq!(core.seat_watch_for_test("s"), Some((None, 1)), "the count stays, the restart does not");

        crashed(None);
        assert_eq!(pending(&desktop()), Some(105), "of an older tuiui");
        crashed(Some("another:1".into()));
        assert_eq!(pending(&desktop()), None, "the machine has started again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (tsk-cednkh round-2 item 3) A manual `seat start` during a restart
    /// backoff must cancel the pending restart, or the deadline fires and
    /// launches a SECOND instance.
    #[test]
    fn a_manual_start_during_backoff_cancels_the_pending_restart() {
        let dir = std::env::temp_dir().join(format!("seatwatch-manual-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut seats = crate::seats::Seats::default();
        seats.seats.push(crate::seats::Seat {
            name: "sleeper".into(),
            cwd: dir.to_string_lossy().into_owned(),
            max: false,
            command: "sleep".into(),
            args: vec![],
            answers: vec![],
            answer_timeout: None,
            enabled: true,
            instance: None,
        });
        let mut host = SeatTestHost::new();
        let aid1 = host.spawn_app();
        let aid2 = host.spawn_app(); // the manual start's app
        let ctl = host.ctl();
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        core.seat_watch_dir_override = Some(dir.clone());
        core.seat_source_override = Some(seats);
        // The seat's first window crashes and schedules a restart at t=105.
        let win1 = WindowId(1);
        core.contents.insert(win1, WinContent::App(aid1));
        core.app_keys.insert(win1, "sleeper".into());
        core.step_seat_watch_at(95);
        {
            let mut st = ctl.lock().unwrap();
            st.alive.insert(aid1.0, false);
            st.exits.insert(aid1.0, 3);
        }
        core.step_seat_watch_at(100);
        assert_eq!(
            core.seat_watch_for_test("sleeper").map(|e| e.0),
            Some(Some(105)),
            "the crash scheduled a restart at t=105"
        );
        // The user runs `seat start` during the backoff: a NEW live window.
        let win2 = WindowId(2);
        core.contents.insert(win2, WinContent::App(aid2));
        core.app_keys.insert(win2, "sleeper".into());
        // Step before the deadline: the new run cancels the pending restart.
        core.step_seat_watch_at(102);
        assert!(
            core.seat_watch_for_test("sleeper").map(|e| e.0).unwrap().is_none(),
            "a manual start during the backoff cancels the pending restart"
        );
        // Step past the deadline: no second instance is launched.
        core.step_seat_watch_at(106);
        assert_eq!(
            ctl.lock().unwrap().next,
            2,
            "the manual start must not be followed by a second instance"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (tsk-cednkh round-2 item 4) A restart whose launch FAILS must not stick
    /// the seat with `running = true` (the watch would never retry and never
    /// restart it). The restart stays pending on the backoff instead.
    #[test]
    fn a_failed_relaunch_keeps_a_restart_pending_not_running_true() {
        let dir = std::env::temp_dir().join(format!("seatwatch-failspawn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut seats = crate::seats::Seats::default();
        seats.seats.push(crate::seats::Seat {
            name: "sleeper".into(),
            cwd: dir.to_string_lossy().into_owned(),
            max: false,
            command: "sleep".into(),
            args: vec![],
            answers: vec![],
            answer_timeout: None,
            enabled: true,
            instance: None,
        });
        let mut host = SeatTestHost::new();
        let aid = host.spawn_app();
        let ctl = host.ctl();
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        core.seat_watch_dir_override = Some(dir.clone());
        core.seat_source_override = Some(seats);
        let win = WindowId(1);
        core.contents.insert(win, WinContent::App(aid));
        core.app_keys.insert(win, "sleeper".into());
        core.step_seat_watch_at(95);
        // The app crashes: a restart is scheduled for t=100.
        {
            let mut st = ctl.lock().unwrap();
            st.alive.insert(aid.0, false);
            st.exits.insert(aid.0, 3);
        }
        core.step_seat_watch_at(96);
        assert_eq!(
            core.seat_watch_for_test("sleeper").map(|e| e.0),
            Some(Some(101)),
            "the crash scheduled a restart"
        );
        // The launch will fail from here on. The flag lives in the shared
        // state, so set it through the handle (the host was moved into the core).
        ctl.lock().unwrap().fail_spawn = true;
        // The deadline fires: the relaunch fails, so the seat must NOT be
        // recorded as running, and a restart must stay pending.
        core.step_seat_watch_at(102);
        assert!(
            !core.seat_watch_running_for_test("sleeper"),
            "a failed relaunch must not stick the seat with running = true"
        );
        assert!(
            core.seat_watch_for_test("sleeper").map(|e| e.0).unwrap().is_some(),
            "a failed relaunch keeps a restart pending on the backoff"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (tsk-cednkh final review item D) A seat whose program exits fast with
    /// code 0 must not relaunch in a loop. Pre-fix the relaunch success was
    /// checked by `is_alive`: a child that exits fast with 0 is already dead
    /// when the check runs, so the spawn (which SUCCEEDED, the window exists)
    /// read as a failed launch, a restart stayed pending on the 5 s backoff,
    /// and every backoff relaunched it again, forever. The spawn succeeded:
    /// the check is that the seat's window exists after the apply, not that
    /// the child is still alive. The dead window's clean exit is then drained
    /// by the watch (code 0 = deliberate, never restarted).
    #[test]
    fn a_seat_whose_relaunch_exits_zero_is_not_relaunched_in_a_loop() {
        let dir = std::env::temp_dir().join(format!("seatwatch-fastexit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut seats = crate::seats::Seats::default();
        seats.seats.push(crate::seats::Seat {
            name: "sleeper".into(),
            cwd: dir.to_string_lossy().into_owned(),
            max: false,
            command: "sleep".into(),
            args: vec![],
            answers: vec![],
            answer_timeout: None,
            enabled: true,
            instance: None,
        });
        let mut host = SeatTestHost::new();
        let aid = host.spawn_app();
        let ctl = host.ctl();
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        core.seat_watch_dir_override = Some(dir.clone());
        core.seat_source_override = Some(seats);
        let win = WindowId(1);
        core.contents.insert(win, WinContent::App(aid));
        core.app_keys.insert(win, "sleeper".into());
        core.step_seat_watch_at(95);
        // The app crashes: a restart is scheduled for t=100.
        {
            let mut st = ctl.lock().unwrap();
            st.alive.insert(aid.0, false);
            st.exits.insert(aid.0, 3);
        }
        core.step_seat_watch_at(96);
        assert_eq!(
            core.seat_watch_for_test("sleeper").map(|e| e.0),
            Some(Some(101)),
            "the crash scheduled a restart"
        );
        // The relaunch now spawns a program that exits fast with code 0: the
        // spawn SUCCEEDS (a window exists) but the child is already dead.
        ctl.lock().unwrap().fast_exit_zero = true;
        core.step_seat_watch_at(102);
        assert!(
            core.seat_watch_for_test("sleeper").map(|e| e.0).unwrap().is_none(),
            "a spawn that exits 0 fast SUCCEEDED (the window exists): no restart \
             may stay pending, or the seat relaunches in a loop"
        );
        // The watch must drain the fast exit next tick: code 0 is a clean
        // exit, so no restart is scheduled and no second relaunch happens.
        core.step_seat_watch_at(103);
        assert!(
            core.seat_watch_for_test("sleeper").map(|e| e.0).unwrap().is_none(),
            "the clean exit must not schedule a restart"
        );
        assert_eq!(
            ctl.lock().unwrap().next,
            2,
            "the seat must be spawned exactly twice (the first run and one \
             relaunch), never in a loop"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (tsk-cednkh round-2 item 6) The seats cache is keyed on the file's stat
    /// (mtime, length, inode), not the wall clock, so a change within the same
    /// second is picked up on the next tick. The old one-second time cache
    /// served a stale list for up to a second after a `seat add`/`remove`.
    #[test]
    fn seats_file_cache_re_reads_on_stat_change() {
        let dir = std::env::temp_dir().join(format!("seatwatch-filecache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seats_file = dir.join("seats.toml");
        std::fs::write(&seats_file, "[[seat]]\nname = \"alpha\"\ncwd = \"/tmp\"\ncommand = \"sleep\"\n").unwrap();

        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(SeatTestHost::new()));
        core.seats_file_override = Some(seats_file.clone());

        // First read populates the cache.
        assert_eq!(core.seats_for_watch().seats.len(), 1);
        // Unchanged file: still cached (one entry, no re-read needed to answer).
        assert_eq!(core.seats_for_watch().seats.len(), 1);

        // A same-second change (a different length) must be picked up.
        std::fs::write(&seats_file, "[[seat]]\nname = \"alpha\"\ncwd = \"/tmp\"\ncommand = \"sleep\"\n\n[[seat]]\nname = \"beta\"\ncwd = \"/tmp\"\ncommand = \"sleep\"\n").unwrap();
        assert_eq!(
            core.seats_for_watch().seats.len(),
            2,
            "a change within the same second must be picked up, not served stale"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (tsk-cednkh final review item C) A seats read that FAILS must not be
    /// cached as an empty list. Pre-fix, `seats_for_watch` cached whatever
    /// `load_seats` returned, and `load_seats` swallowed a read or parse error
    /// into an empty list, so one transient failure (a file being replaced, a
    /// momentary EACCES) froze the watch on "no seats" until the file's stat
    /// changed again: an enabled seat would look disabled and never restart.
    /// The watch must tell "no file" (empty, cacheable) from "could not read"
    /// (an error, NOT cached, retried next tick).
    #[test]
    fn a_failed_seats_read_is_not_cached_as_empty() {
        let dir = std::env::temp_dir().join(format!("seatwatch-readfail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seats_file = dir.join("seats.toml");
        let good = "[[seat]]\nname = \"alpha\"\ncwd = \"/tmp\"\ncommand = \"sleep\"\n";
        std::fs::write(&seats_file, good).unwrap();
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(SeatTestHost::new()));
        core.seats_file_override = Some(seats_file.clone());
        // A healthy read populates the cache with the one seat.
        assert_eq!(core.seats_for_watch().seats.len(), 1);
        // A read that fails (a corrupt file) answers empty for THIS tick ...
        std::fs::write(&seats_file, "not toml at all {{{").unwrap();
        assert!(core.seats_for_watch().seats.is_empty());
        // ... but it must NOT replace the cache with an empty list. Pre-fix,
        // `seats_for_watch` cached whatever `load_seats` returned, and
        // `load_seats` swallowed the parse error into an empty list, so the
        // watch froze on "no seats" for as long as the file kept that stat.
        {
            let cache = core.seats_cache.borrow();
            if let Some((_, cached)) = cache.as_ref() {
                assert!(
                    !cached.seats.is_empty(),
                    "a failed read must not cache an empty seat list"
                );
            }
        }
        // The file is repaired; the watch must see the seat again.
        std::fs::write(&seats_file, good).unwrap();
        assert_eq!(
            core.seats_for_watch().seats.len(),
            1,
            "a failed read must not be cached: the repaired file must be seen again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (tsk-cednkh final review item B) When the fresh seats read at fire time
    /// FAILS, the pending restart and the dead window must be KEPT: pre-fix
    /// `fire_due_restarts` closed the dead window and cleared `restart_at`
    /// BEFORE the fresh read, so a failed read (the seat gone from an empty
    /// result) lost the restart forever and the seat never came back. On a
    /// read error the restart stays pending and the next tick retries.
    #[test]
    fn a_failed_fresh_read_keeps_the_pending_restart() {
        let dir = std::env::temp_dir().join(format!("seatwatch-readkeep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seats_file = dir.join("seats.toml");
        // The fresh read will fail: the path is a directory, so reading it
        // errors ("is a directory") whatever the uid.
        std::fs::create_dir(&seats_file).unwrap();
        let mut host = SeatTestHost::new();
        let aid = host.spawn_app();
        let ctl = host.ctl();
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        core.seats_file_override = Some(seats_file.clone());
        let win = WindowId(1);
        core.contents.insert(win, WinContent::App(aid));
        core.app_keys.insert(win, "sleeper".into());
        {
            let mut st = ctl.lock().unwrap();
            st.alive.insert(aid.0, false);
            st.exits.insert(aid.0, 3);
        }
        // A restart due at t=100, and the seat it belongs to.
        core.seat_watch.entry_mut("sleeper").restart_at = Some(100);
        let seat = crate::seats::Seat {
            name: "sleeper".into(),
            cwd: dir.to_string_lossy().into_owned(),
            max: false,
            command: "sleep".into(),
            args: vec![],
            answers: vec![],
            answer_timeout: None,
            enabled: true,
            instance: None,
        };
        core.fire_due_restarts(std::slice::from_ref(&seat), 100);
        assert_eq!(
            core.seat_watch_for_test("sleeper").unwrap().0,
            Some(100),
            "a failed fresh read must keep the pending restart"
        );
        assert!(
            core.contents.contains_key(&win),
            "a failed fresh read must keep the dead window"
        );
        // The file is repaired: the next fire relaunches the seat.
        std::fs::remove_dir(&seats_file).unwrap();
        std::fs::write(
            &seats_file,
            "[[seat]]\nname = \"sleeper\"\ncwd = \"/tmp\"\ncommand = \"sleep\"\n",
        )
        .unwrap();
        core.fire_due_restarts(&[seat], 101);
        assert!(
            core.seat_watch_for_test("sleeper").unwrap().0.is_none(),
            "the repaired read fires the kept restart"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (tsk-cednkh round-2 item 6) A missing seats file caches as `None` (no
    /// stat) and is re-read the moment the file appears; a file that reappears
    /// with a DIFFERENT inode (a rename-over, which `Store::save` does) is also
    /// picked up.
    #[test]
    fn seats_file_cache_handles_missing_then_present_file() {
        let dir = std::env::temp_dir().join(format!("seatwatch-filemissing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seats_file = dir.join("seats.toml");

        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(SeatTestHost::new()));
        core.seats_file_override = Some(seats_file.clone());

        // Missing file: no seats, cached as None.
        assert!(core.seats_for_watch().seats.is_empty());
        // The file appears: the next read must see it.
        std::fs::write(&seats_file, "[[seat]]\nname = \"alpha\"\ncwd = \"/tmp\"\ncommand = \"sleep\"\n").unwrap();
        assert_eq!(
            core.seats_for_watch().seats.len(),
            1,
            "a file that appears after a cached miss must be read"
        );
        // A rename-over (new inode) with the same content length must also be
        // picked up, because the cache keys on the inode, not just mtime/len.
        let other = dir.join("seats-rename.toml");
        std::fs::write(&other, "[[seat]]\nname = \"beta\"\ncwd = \"/tmp\"\ncommand = \"sleep\"\n\n[[seat]]\nname = \"gamma\"\ncwd = \"/tmp\"\ncommand = \"sleep\"\n").unwrap();
        std::fs::rename(&other, &seats_file).unwrap();
        assert_eq!(
            core.seats_for_watch().seats.len(),
            2,
            "a rename-over changes the inode and must be re-read"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- tsk-4v3kbc: --answer safety (items 1, 2, 6) ----
    //
    // A controllable fake apphost: the tests set the screen text and the scroll
    // offset directly (through an Arc-shared state, since the core boxes the
    // host), so the two-reads window, the person-takeover rule and the reload
    // restore are exercised deterministically, without a PTY.

    /// State the test controls directly, shared with the boxed fake host.
    #[derive(Default)]
    struct FakeState {
        /// The screen each app shows.
        screens: HashMap<AppId, crate::buffer::CellBuffer>,
        /// Lines the view is scrolled back into history per app (0 = live).
        scroll: HashMap<AppId, u32>,
        /// Bytes sent to each app (the keys a fired rule would type).
        sent: HashMap<AppId, Vec<u8>>,
        /// Whether each app's child was replaced in place since the last drain
        /// (tsk-cwqmjh review 13185: the answer pump must see this AFTER the
        /// snapshot, so a respawn racing the pump cannot fire a stale rule).
        respawned: HashMap<AppId, bool>,
    }

    /// A fake `AppHost` whose screen and scroll offset the test controls.
    struct FakeAppHost {
        apps: Vec<AppId>,
        meta: HashMap<AppId, Vec<u8>>,
        state: std::sync::Arc<std::sync::Mutex<FakeState>>,
        next: u64,
    }

    impl FakeAppHost {
        fn new() -> (std::sync::Arc<std::sync::Mutex<FakeState>>, FakeAppHost) {
            let state = std::sync::Arc::new(std::sync::Mutex::new(FakeState::default()));
            (
                std::sync::Arc::clone(&state),
                FakeAppHost { apps: Vec::new(), meta: HashMap::new(), state, next: 1 },
            )
        }
        fn add(&mut self) -> AppId {
            let id = AppId(self.next);
            self.next += 1;
            self.apps.push(id);
            id
        }
    }

    impl AppHost for FakeAppHost {
        fn spawn(&mut self, _cmd: &str, _args: &[String], _cwd: Option<&std::path::Path>, _cols: i32, _rows: i32) -> std::io::Result<AppId> {
            Ok(self.add())
        }
        fn input(&mut self, id: AppId, bytes: &[u8]) {
            self.state.lock().unwrap().sent.entry(id).or_default().extend_from_slice(bytes);
        }
        fn resize(&mut self, _id: AppId, _cols: i32, _rows: i32) {}
        fn kill(&mut self, _id: AppId) {}
        fn is_alive(&mut self, _id: AppId) -> bool { true }
        fn snapshot(&self, id: AppId) -> Option<crate::buffer::CellBuffer> { self.state.lock().unwrap().screens.get(&id).cloned() }
        fn placements(&self, _id: AppId) -> Vec<crate::kittygfx::Placement> { Vec::new() }
        fn image_png(&self, _id: AppId, _image_id: u32) -> Option<Vec<u8>> { None }
        fn list(&self) -> Vec<AppId> { self.apps.clone() }
        fn set_meta(&mut self, id: AppId, meta: Vec<u8>) { self.meta.insert(id, meta); }
        fn meta(&self, id: AppId) -> Option<Vec<u8>> { self.meta.get(&id).cloned() }
        fn remove(&mut self, id: AppId) { self.apps.retain(|a| *a != id); }
        fn scroll_offset(&self, id: AppId) -> u32 { *self.state.lock().unwrap().scroll.get(&id).unwrap_or(&0) }
        fn respawn(&mut self, id: AppId, _cmd: Option<&str>, _args: Option<&[String]>, _cwd: Option<&std::path::Path>) -> std::io::Result<Option<u32>> {
            // Same AppId, new child: remember the swap so the answer pump can
            // see it (tsk-cwqmjh review 13185).
            self.state.lock().unwrap().respawned.insert(id, true);
            Ok(Some(4242))
        }
        fn take_respawned(&mut self, id: AppId) -> bool {
            let mut st = self.state.lock().unwrap();
            let was = st.respawned.get(&id).copied().unwrap_or(false);
            st.respawned.insert(id, false);
            was
        }
    }

    /// A 3-row screen whose last row is `text` (the prompt line).
    fn fake_screen(state: &std::sync::Arc<std::sync::Mutex<FakeState>>, id: AppId, text: &str) {
        let mut buf = crate::buffer::CellBuffer::new(40, 3);
        buf.write_str(0, 2, text, crate::cell::Rgba::rgb(200, 200, 200), crate::cell::Rgba::rgb(0, 0, 0));
        state.lock().unwrap().screens.insert(id, buf);
    }

    /// Item 1: a prompt that sits in the SCROLLBACK (the view scrolled back)
    /// must not be answered. While the app's scroll offset is not 0 the daemon
    /// does not match, and the two-reads window resets, so scrolling back onto
    /// an old prompt and scrolling forward again starts the window over.
    #[test]
    fn a_scrolled_back_prompt_is_not_answered() {
        let (state, mut fake) = FakeAppHost::new();
        let id = fake.add();
        fake_screen(&state, id, "Proceed? Yes");
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(fake));
        let win = core.wm.add_window("probe".into(), Rect::new(2, 2, 42, 10));
        core.contents.insert(win, WinContent::App(id));
        core.auto_answers.insert(
            win,
            vec![crate::autoanswer::AnswerRule::new(
                crate::autoanswer::AnswerSpec { text: "Yes".into(), keys: b"\r".to_vec() },
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            )],
        );

        // Scrolled back into history: the prompt is visible in the snapshot, but
        // the daemon must NOT match it. Step well past two MIN_STABLE reads.
        state.lock().unwrap().scroll.insert(id, 5);
        for _ in 0..4 {
            core.pump_auto_answers();
            std::thread::sleep(crate::autoanswer::MIN_STABLE);
        }
        assert!(core.auto_answers_for_test(win) > 0, "a scrolled-back prompt must not end the rule");
        assert!(state.lock().unwrap().sent.is_empty(), "the keys must not be typed while the view is scrolled back");

        // Back to the live view: the two-reads window starts over, and only
        // after two stable reads does it fire.
        state.lock().unwrap().scroll.insert(id, 0);
        core.pump_auto_answers();
        assert!(state.lock().unwrap().sent.is_empty(), "one read alone must not fire");
        std::thread::sleep(crate::autoanswer::MIN_STABLE);
        core.pump_auto_answers();
        assert!(!state.lock().unwrap().sent.is_empty(), "after scrolling back to live, two stable reads must fire");
    }

    /// tsk-cwqmjh review 13185 must-fix 2 (RED): the restart race. The remote
    /// reader can apply `Respawned` AND the new run's first `Frame` between
    /// `pump_respawns()` and `pump_auto_answers()`, so the answer pump reads the
    /// NEW run's screen while the OLD rule is still armed. If the new run shows
    /// the same prompt (seen >= MIN_STABLE earlier), the old rule fires into the
    /// new program. Fix: inside `pump_auto_answers`, per app, take the snapshot
    /// FIRST and THEN check `take_respawned`; on true, end that window's rules
    /// (as `pump_respawns` does) and send nothing. On 3411e67 the rule fires.
    #[test]
    fn a_respawn_racing_the_answer_pump_ends_the_rule_and_sends_nothing() {
        let (state, mut fake) = FakeAppHost::new();
        let id = fake.add();
        fake_screen(&state, id, "Proceed? Yes");
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(fake));
        let win = WindowId(1);
        core.contents.insert(win, WinContent::App(id));
        core.auto_answers.insert(
            win,
            vec![crate::autoanswer::AnswerRule::new(
                crate::autoanswer::AnswerSpec { text: "Yes".into(), keys: b"\r".to_vec() },
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            )],
        );

        // t0: the rule sees the prompt for the first time (seen = now).
        core.pump_auto_answers();
        assert!(state.lock().unwrap().sent.is_empty(), "one read alone must not fire");
        std::thread::sleep(crate::autoanswer::MIN_STABLE);

        // Between pumps the app respawns AND the new run shows the SAME prompt.
        // The reader applied Respawned before this Frame, so the flag is set and
        // the snapshot is the new run's screen.
        assert!(core.apphost.respawn(id, None, None, None).is_ok());
        fake_screen(&state, id, "Proceed? Yes");

        // One pump step: snapshot first, then take_respawned. The old rule must
        // end (listed unmatched) and NOTHING may be sent into the new run.
        core.pump_auto_answers();
        assert_eq!(core.auto_answers_for_test(win), 0, "the respawn must end the window's pending rule");
        assert_eq!(core.auto_unmatched_for_test(win), &["Yes".to_string()], "the ended rule is listed as unmatched");
        assert!(state.lock().unwrap().sent.is_empty(), "a respawned run must not receive the old run's answer");
    }

    /// Item 2: a CLICK on an app's content area is the person taking over, so
    /// its pending rules end (listed in `answers_unmatched`) exactly like
    /// typing does.
    #[test]
    fn a_content_click_ends_the_rule_like_typing() {
        let (state, mut fake) = FakeAppHost::new();
        let id = fake.add();
        fake_screen(&state, id, "Proceed? Yes");
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(fake));
        // A window at (2,2) size 42x10: titlebar row y=2, content starts y=3.
        let win = core.wm.add_window("probe".into(), Rect::new(2, 2, 42, 10));
        core.contents.insert(win, WinContent::App(id));
        core.auto_answers.insert(
            win,
            vec![crate::autoanswer::AnswerRule::new(
                crate::autoanswer::AnswerSpec { text: "Yes".into(), keys: b"\r".to_vec() },
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            )],
        );

        // Click in the CONTENT area (below the titlebar): the person takes over.
        let content = core.wm.get(win).unwrap().content_rect();
        core.apply(ClientMsg::MouseDown(Point::new(content.x + 5, content.y + 2)));
        core.pump_auto_answers();
        assert_eq!(core.auto_answers_for_test(win), 0, "a content click must end the pending rule");
        assert_eq!(core.auto_unmatched_for_test(win), &["Yes".to_string()], "the ended rule is listed as unmatched");
        assert!(state.lock().unwrap().sent.is_empty(), "the keys must not be typed after a takeover");
    }

    /// A titlebar click (the move-drag row) is NOT a takeover: the rule stays.
    #[test]
    fn a_titlebar_click_does_not_end_the_rule() {
        let (state, mut fake) = FakeAppHost::new();
        let id = fake.add();
        fake_screen(&state, id, "Proceed? Yes");
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(fake));
        let win = core.wm.add_window("probe".into(), Rect::new(2, 2, 42, 10));
        core.contents.insert(win, WinContent::App(id));
        core.auto_answers.insert(
            win,
            vec![crate::autoanswer::AnswerRule::new(
                crate::autoanswer::AnswerSpec { text: "Yes".into(), keys: b"\r".to_vec() },
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            )],
        );
        // Click the titlebar row (y == rect.y): begins a move, not a takeover.
        core.apply(ClientMsg::MouseDown(Point::new(10, 2)));
        core.pump_auto_answers();
        assert!(core.auto_answers_for_test(win) > 0, "a titlebar click must not end the rule");
    }

    /// Auto-tile on, two windows `a` and `b`; also their tiles. `b` has the focus.
    fn two_tiled_windows() -> (SessionCore, Rect, Rect) {
        let (_state, fake) = FakeAppHost::new();
        let cfg = Config { auto_tile: true, desktop_enabled: false, ..Config::default() };
        let mut core = SessionCore::with_apphost(80, 24, cfg, Box::new(fake));
        for name in ["a", "b"] {
            let launch = format!(r#"{{"Launch":{{"name":"{name}","command":"true","args":[]}}}}"#);
            core.apply(serde_json::from_str(&launch).unwrap());
        }
        assert_eq!(core.window_count(), 2);
        let a = focus_nth(&mut core, 0, "a");
        let b = focus_nth(&mut core, 1, "b");
        assert_ne!(a, b);
        (core, a, b)
    }

    /// Click dock entry `i`, which must be `label`, and return its window's rect.
    fn focus_nth(core: &mut SessionCore, i: usize, label: &str) -> Rect {
        let (_, r) = core.dock_regions()[i];
        core.apply(ClientMsg::MouseDown(Point::new(r.x + r.w / 2, r.y)));
        assert_eq!(core.focused_label_for_test(), label);
        core.focused_window_rect_for_test().unwrap()
    }

    /// Drag the first by its titlebar onto the top edge of the second one's
    /// tile: they exchange tiles, and both stay visible.
    #[test]
    fn drag_titlebar_onto_other_cell_swaps_them() {
        let (mut core, a, b) = two_tiled_windows();
        // Clear of the control buttons, and within the snap threshold.
        core.apply(ClientMsg::MouseDown(Point::new(a.x + 2, a.y)));
        core.apply(ClientMsg::MouseDrag(Point::new(b.x + 2, b.y)));
        core.apply(ClientMsg::MouseUp(Point::new(b.x + 2, b.y)));
        assert_eq!(focus_nth(&mut core, 0, "a"), b);
        assert_eq!(focus_nth(&mut core, 1, "b"), a);
    }

    /// The dragged window was maximized: the other one gets the tile it had
    /// before that, not the whole screen.
    #[test]
    fn a_maximized_window_swaps_with_the_tile_it_had() {
        let (mut core, a, b) = two_tiled_windows();
        focus_nth(&mut core, 0, "a");
        core.apply(ClientMsg::MaximizeFocused);
        let full = core.focused_window_rect_for_test().unwrap();
        assert_ne!(full, a);
        core.apply(ClientMsg::MouseDown(Point::new(full.x + 2, full.y)));
        core.apply(ClientMsg::MouseDrag(Point::new(b.x + 2, b.y)));
        core.apply(ClientMsg::MouseUp(Point::new(b.x + 2, b.y)));
        assert_eq!(focus_nth(&mut core, 0, "a"), b);
        assert_eq!(focus_nth(&mut core, 1, "b"), a);
    }

    /// The screen changes size during a drag: every window has a new tile, so
    /// the drop does nothing and no window ends outside the screen.
    #[test]
    fn a_resize_during_a_drag_ends_it() {
        let (mut core, a, b) = two_tiled_windows();
        core.apply(ClientMsg::MouseDown(Point::new(a.x + 2, a.y)));
        core.apply(ClientMsg::MouseDrag(Point::new(b.x + 2, b.y)));
        core.apply(ClientMsg::Resize { w: 50, h: 16 });
        let new_a = focus_nth(&mut core, 0, "a");
        let new_b = focus_nth(&mut core, 1, "b");
        assert_ne!(new_a, new_b);
        core.apply(ClientMsg::MouseUp(Point::new(new_a.x + 2, new_a.y)));
        assert_eq!(focus_nth(&mut core, 0, "a"), new_a);
        assert_eq!(focus_nth(&mut core, 1, "b"), new_b);
        for r in [new_a, new_b] {
            assert!(r.x >= 0 && r.x + r.w <= 50 && r.y + r.h <= 16, "{r:?} is outside the screen");
        }
    }

    /// A fake app host whose respawn the test drives, like the real apphost: the
    /// child is swapped under the SAME `AppId`, and the host remembers that the
    /// app respawned (the daemon drains it via `take_respawned`, tsk-cwqmjh).
    struct RespawnTestHost {
        state: std::sync::Arc<std::sync::Mutex<RespawnTestState>>,
        next: u64,
    }
    #[derive(Default)]
    struct RespawnTestState {
        alive: HashMap<u64, bool>,
        respawned: HashMap<u64, bool>,
    }
    impl RespawnTestHost {
        fn spawn_app(&mut self) -> AppId {
            let id = AppId(self.next);
            self.next += 1;
            self.state.lock().unwrap().alive.insert(id.0, true);
            id
        }
        /// The handle the test keeps to drive the app from outside the core.
        fn ctl(&self) -> std::sync::Arc<std::sync::Mutex<RespawnTestState>> {
            std::sync::Arc::clone(&self.state)
        }
    }
    impl AppHost for RespawnTestHost {
        fn spawn(&mut self, _cmd: &str, _args: &[String], _cwd: Option<&std::path::Path>, _cols: i32, _rows: i32) -> std::io::Result<AppId> {
            Ok(self.spawn_app())
        }
        fn respawn(&mut self, id: AppId, _cmd: Option<&str>, _args: Option<&[String]>, _cwd: Option<&std::path::Path>) -> std::io::Result<Option<u32>> {
            // Same AppId, new child: remember the swap so the daemon can drain it.
            self.state.lock().unwrap().respawned.insert(id.0, true);
            Ok(Some(4242))
        }
        fn take_respawned(&mut self, id: AppId) -> bool {
            let mut st = self.state.lock().unwrap();
            let was = st.respawned.get(&id.0).copied().unwrap_or(false);
            st.respawned.insert(id.0, false);
            was
        }
        fn input(&mut self, _id: AppId, _bytes: &[u8]) {}
        fn resize(&mut self, _id: AppId, _cols: i32, _rows: i32) {}
        fn kill(&mut self, id: AppId) {
            self.state.lock().unwrap().alive.insert(id.0, false);
        }
        fn is_alive(&mut self, id: AppId) -> bool {
            *self.state.lock().unwrap().alive.get(&id.0).unwrap_or(&false)
        }
        fn snapshot(&self, _id: AppId) -> Option<crate::buffer::CellBuffer> {
            Some(crate::buffer::CellBuffer::new(4, 2))
        }
        fn placements(&self, _id: AppId) -> Vec<crate::kittygfx::Placement> {
            Vec::new()
        }
        fn image_png(&self, _id: AppId, _image_id: u32) -> Option<Vec<u8>> {
            None
        }
        fn list(&self) -> Vec<AppId> {
            self.state.lock().unwrap().alive.iter().filter(|(_, a)| **a).map(|(k, _)| AppId(*k)).collect()
        }
        fn set_meta(&mut self, _id: AppId, _meta: Vec<u8>) {}
        fn meta(&self, _id: AppId) -> Option<Vec<u8>> {
            None
        }
        fn remove(&mut self, id: AppId) {
            self.state.lock().unwrap().alive.remove(&id.0);
        }
    }

    /// tsk-cwqmjh item 1 (daemon side, RED): when the app the window stands for
    /// respawns, the daemon ends that window's pending `--answer` rules into
    /// `answers_unmatched` (they belong to the run that is gone) and notes a new
    /// start in the seat watch, so a stale answer cannot fire into the new run.
    /// On the old head the rules stay pending (the daemon never sees the swap).
    #[test]
    fn a_respawn_ends_the_pending_rules_and_notes_a_seat_start() {
        let mut host = RespawnTestHost { state: std::sync::Arc::new(std::sync::Mutex::new(RespawnTestState::default())), next: 1 };
        let id = host.spawn_app();
        let ctl = host.ctl();
        let dir = std::env::temp_dir().join(format!("cwqmjh-respawn-{}-{}", std::process::id(), id.0));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        core.seat_watch_dir_override = Some(dir.clone());
        let mut seats = crate::seats::Seats::default();
        seats.seats.push(crate::seats::Seat {
            name: "bot".into(),
            cwd: dir.to_string_lossy().into_owned(),
            max: false,
            command: "sleep".into(),
            args: vec![],
            answers: vec![],
            answer_timeout: None,
            enabled: true,
            instance: None,
        });
        core.seat_source_override = Some(seats);
        let win = WindowId(1);
        core.contents.insert(win, WinContent::App(id));
        core.app_keys.insert(win, "bot".into());
        core.auto_answers.insert(
            win,
            vec![crate::autoanswer::AnswerRule::new(
                crate::autoanswer::AnswerSpec { text: "Yes".into(), keys: b"\r".to_vec() },
                std::time::Instant::now() + std::time::Duration::from_secs(60),
            )],
        );

        // The apphost swaps the child under the same AppId.
        assert!(core.apphost.respawn(id, None, None, None).is_ok(), "the fake host must accept the respawn");
        assert!(ctl.lock().unwrap().respawned[&id.0]);

        // The daemon pumps the swap. On the old head this does nothing: the rule
        // stays pending (the assertion below fails). With the fix the rule ends
        // into answers_unmatched and the seat watch notes a new start.
        core.pump_respawns();
        assert_eq!(core.auto_answers_for_test(win), 0, "a respawn must end the window's pending answer rules");
        assert_eq!(core.auto_unmatched_for_test(win), &["Yes".to_string()], "the ended rule is listed as unmatched");
        assert!(
            core.seat_watch_running_for_test("bot"),
            "a respawn notes a new start in the seat watch (the 4596 item)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Item 6: after a reload, `restore_windows_from_host` restores each app's
    /// `answers_unmatched` list, so the next `sync_app_meta` does not write an
    /// empty one (the list `tuiui ps --json` reports).
    #[test]
    fn restore_survives_a_reload_of_answers_unmatched() {
        let (_state, mut fake) = FakeAppHost::new();
        let id = fake.add();
        // Simulate the pre-reload state: the app has meta with an unmatched list.
        let meta = super::WinMeta {
            rect: Rect::new(2, 2, 42, 10),
            title: "probe".into(),
            z: 1,
            minimized: false,
            app_key: "probe".into(),
            user_renamed: false,
            maximized: false,
            answers_unmatched: vec!["Proceed? Yes".into()],
            token: None,
        };
        fake.meta.insert(id, serde_json::to_vec(&meta).unwrap());

        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(fake));
        let restored = core.restore_windows_from_host();
        assert_eq!(restored, 1, "the app must be restored after a reload");
        // The restored window must carry the unmatched list, and syncing meta
        // must write it back (not an empty list).
        let win = core
            .contents
            .keys()
            .copied()
            .find(|k| matches!(core.contents.get(k), Some(WinContent::App(a)) if *a == id))
            .expect("the restored window");
        assert_eq!(core.auto_unmatched_for_test(win), &["Proceed? Yes".to_string()], "answers_unmatched must survive the reload");
        core.sync_app_meta();
        let bytes = core.apphost.meta(id).unwrap();
        let back: super::WinMeta = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back.answers_unmatched, vec!["Proceed? Yes".to_string()], "sync_app_meta must not wipe the list");
    }

    // ---- tsk-b7wpsh review 13307: set_apphost swap + apphost_outdated ----

    /// A controllable remote-ish apphost for the swap tests: the test sets the
    /// build it reports and the proto it declares, so `check_apphost_compat` and
    /// the daemon's replace gate can be driven without a real socket.
    struct ReplaceTestHost {
        inner: std::sync::Arc<std::sync::Mutex<ReplaceTestState>>,
    }
    struct ReplaceTestState {
        next: u64,
        alive: HashMap<u64, bool>,
        /// The build this host reports (None = an app server too old to say).
        build: Option<String>,
        /// The wire protocol this host declares.
        proto: u32,
    }
    impl ReplaceTestHost {
        fn new(build: Option<String>, proto: u32) -> ReplaceTestHost {
            ReplaceTestHost {
                inner: std::sync::Arc::new(std::sync::Mutex::new(ReplaceTestState {
                    next: 0,
                    alive: HashMap::new(),
                    build,
                    proto,
                })),
            }
        }
        fn spawn_app(&mut self) -> AppId {
            let mut st = self.inner.lock().unwrap();
            st.next += 1;
            let id = AppId(st.next);
            st.alive.insert(id.0, true);
            id
        }
    }
    impl AppHost for ReplaceTestHost {
        fn spawn(&mut self, _cmd: &str, _args: &[String], _cwd: Option<&std::path::Path>, _cols: i32, _rows: i32) -> std::io::Result<AppId> {
            Ok(self.spawn_app())
        }
        fn input(&mut self, _id: AppId, _bytes: &[u8]) {}
        fn resize(&mut self, _id: AppId, _cols: i32, _rows: i32) {}
        fn kill(&mut self, id: AppId) {
            self.inner.lock().unwrap().alive.insert(id.0, false);
        }
        fn is_alive(&mut self, id: AppId) -> bool {
            *self.inner.lock().unwrap().alive.get(&id.0).unwrap_or(&false)
        }
        fn snapshot(&self, _id: AppId) -> Option<crate::buffer::CellBuffer> {
            Some(crate::buffer::CellBuffer::new(4, 2))
        }
        fn placements(&self, _id: AppId) -> Vec<crate::kittygfx::Placement> { Vec::new() }
        fn image_png(&self, _id: AppId, _image_id: u32) -> Option<Vec<u8>> { None }
        fn list(&self) -> Vec<AppId> {
            self.inner.lock().unwrap().alive.iter().filter(|(_, a)| **a).map(|(k, _)| AppId(*k)).collect()
        }
        fn set_meta(&mut self, _id: AppId, _meta: Vec<u8>) {}
        fn meta(&self, _id: AppId) -> Option<Vec<u8>> { None }
        fn remove(&mut self, id: AppId) {
            self.inner.lock().unwrap().alive.remove(&id.0);
        }
        fn proto_version(&self) -> u32 {
            self.inner.lock().unwrap().proto
        }
        fn build_version(&self) -> Option<String> {
            self.inner.lock().unwrap().build.clone()
        }
        fn wake_on_change(&mut self, wakers: &crate::apphost::wake::Wakers) {
            wakers.wake_all();
        }
    }

    /// tsk-b7wpsh review item 1 (RED on 8f22ffc): swapping the app server must
    /// drop ONLY the app windows, never the built-in panels. The old
    /// `set_apphost` cleared `contents`/`titles` wholesale, so a Settings window
    /// stayed in the WM with no content and rendered as an empty buffer.
    #[test]
    fn set_apphost_keeps_builtin_windows_and_drops_only_app_windows() {
        let host = ReplaceTestHost::new(Some("0.0.0-old".to_string()), 11);
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        // Settings open (and focused: add_window focuses the new window).
        core.apply(ClientMsg::OpenSettings);
        assert!(core.focused_is_settings(), "precondition: Settings is open and focused");
        // One app window on top of it.
        core.apply(ClientMsg::Launch {
            name: "app".into(),
            command: "sh".into(),
            args: vec!["-c".into(), "sleep 60".into()],
            cwd: None,
            maximized: false,
            answers: vec![],
            answer_timeout: 0,
            token: None,
        });
        assert_eq!(core.window_count(), 2, "precondition: Settings + one app window");

        // Swap to a fresh (current-build) app server.
        core.set_apphost(Box::new(ReplaceTestHost::new(Some(crate::VERSION.to_string()), 11)));

        // The app window is gone; Settings survived, still focused.
        assert!(core.focused_is_settings(), "Settings must survive an apphost swap and stay focused");
        assert_eq!(core.window_count(), 1, "only the app window is dropped by the swap");
    }

    /// A Settings window that is open across the swap must follow the flag.
    /// Its "Restart app server (closes apps)" row stayed after the idle server
    /// was replaced, and using it closed the apps opened since.
    #[test]
    fn an_open_settings_panel_follows_the_outdated_flag() {
        let shows = |core: &SessionCore| {
            let id = core.settings_win.expect("Settings is open");
            match core.contents.get(&id) {
                Some(WinContent::Settings(p)) => p.apphost_outdated(),
                _ => panic!("no Settings panel"),
            }
        };
        let host = ReplaceTestHost::new(Some("0.0.0-old".to_string()), 11);
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        core.apply(ClientMsg::OpenSettings);
        core.check_apphost_compat();
        assert!(shows(&core), "an open panel must gain the row");
        core.set_apphost(Box::new(ReplaceTestHost::new(Some(crate::VERSION.to_string()), 11)));
        core.check_apphost_compat();
        assert!(!shows(&core), "the row must go once the current build is up");
    }

    /// tsk-b7wpsh review item 4 (RED on 8f22ffc): a remote app server that
    /// declares protocol < 11 (a 0.3.0 server: it reports no build) must still
    /// raise the Settings "older version" row. The old `check_apphost_compat`
    /// only looked at `Some(build)`, so a build-None server showed nothing.
    #[test]
    fn a_remote_server_below_replace_proto_shows_the_outdated_row() {
        // A 0.3.0-era server: proto 10, no build field.
        let host = ReplaceTestHost::new(None, 10);
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        core.check_apphost_compat();
        assert!(
            core.apphost_outdated_for_test(),
            "a remote app server that declares proto < 11 must show the older-version row"
        );
    }

    /// tsk-b7wpsh review item 4 guard: the in-process host reports the CURRENT
    /// proto and no build, so it must NOT be flagged outdated.
    #[test]
    fn the_in_process_host_is_never_outdated() {
        let host = ReplaceTestHost::new(None, crate::apphost::proto::PROTO_VERSION);
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        core.check_apphost_compat();
        assert!(!core.apphost_outdated_for_test(), "the current-proto host is not outdated");
    }

    /// tsk-b7wpsh review 13436 item B (RED on 4ef748d): when the server that
    /// comes up after a replacement STILL reports another build (the service
    /// runs a different binary), the daemon must NOT ask again for the life of
    /// this daemon. The loop is driven by `apphost_replace_pending()`: on
    /// 4ef748d a replaced-to server that reports another build keeps the pending
    /// predicate true (the `Some(b) => b != VERSION` arm), so the 1 s tick keeps
    /// waking and `step_replacement` re-asks about every backoff window. The
    /// fix marks "a replacement already happened" and gates the build-check on
    /// it, so the predicate goes false after the first replacement.
    #[test]
    fn a_replacement_that_still_reports_another_build_stops_the_replace_loop() {
        // Start on an idle old-build server (proto 11).
        let host = ReplaceTestHost::new(Some("0.0.0-old".to_string()), 11);
        let mut core = SessionCore::with_apphost(80, 24, Config::default(), Box::new(host));
        assert!(core.apphost_replace_pending(), "precondition: an idle old-build server is pending");

        // The daemon asks it to exit and brings up a replacement. Model the
        // swap the pump performs (note_replace_request + set_apphost +
        // clear_replace_state), but the replacement STILL reports another build
        // (the service started a different binary). `set_apphost` is the swap
        // that follows a replacement, so it records that a replacement happened.
        core.note_replace_request();
        core.set_apphost(Box::new(ReplaceTestHost::new(Some("0.0.0-other".to_string()), 11)));
        core.clear_replace_state();

        // The loop's gate must now be false: no more asks, no 1 s tick. On
        // 4ef748d the build-check arm keeps this true, so the pump re-asks.
        assert!(
            !core.apphost_replace_pending(),
            "a replacement that still reports another build must stop the replace loop; \
             apphost_replace_pending() must be false so the pump does not ask again"
        );
    }

    fn launch_msg(name: &str, command: &str) -> ClientMsg {
        ClientMsg::Launch {
            name: name.into(),
            command: command.into(),
            args: vec!["-c".into(), "sleep 60".into()],
            cwd: None,
            maximized: false,
            answers: vec![],
            answer_timeout: 0,
            token: None,
        }
    }

    fn on_screen(core: &SessionCore, text: &str) -> bool {
        core.build_frame().layers.iter().any(|l| {
            (0..l.buf.height()).any(|y| {
                (0..l.buf.width()).filter_map(|x| l.buf.get(x, y)).map(|c| c.ch).collect::<String>().contains(text)
            })
        })
    }

    /// A session whose app server is being replaced; the replacement ends with
    /// what the test sends.
    fn core_in_a_swap() -> (SessionCore, std::sync::mpsc::Sender<Replaced>) {
        let old = ReplaceTestHost::new(Some("0.0.0-old".to_string()), 11);
        let mut core = SessionCore::with_apphost(100, 30, Config::default(), Box::new(old));
        let tx = swap(&mut core);
        (core, tx)
    }

    fn swap(core: &mut SessionCore) -> std::sync::mpsc::Sender<Replaced> {
        let (tx, rx) = std::sync::mpsc::channel();
        core.start_replacement(move || rx.recv().expect("the test ends the swap"));
        tx
    }

    fn end_swap(core: &mut SessionCore, tx: std::sync::mpsc::Sender<Replaced>, done: Replaced) {
        tx.send(done).unwrap_or_else(|_| panic!("the worker is gone"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while core.replacement_running() {
            assert!(std::time::Instant::now() < deadline, "the swap never ended");
            core.poll_replacement();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// The desktop loop sleeps meanwhile: the finished job wakes it, and the
    /// next app server is told whom to wake.
    #[test]
    fn a_finished_replacement_wakes_the_desktop_and_so_does_the_next_app_server() {
        let mut core = SessionCore::with_apphost(100, 30, Config::default(), Box::new(ReplaceTestHost::new(None, 11)));
        let wakers = crate::apphost::wake::Wakers::default();
        let waiter = wakers.register();
        core.wake_on_change(wakers);
        let tx = swap(&mut core);
        waiter.clear();
        tx.send(new_server()).unwrap_or_else(|_| panic!("the worker is gone"));
        waiter.wait_until(std::time::Instant::now() + std::time::Duration::from_secs(10));
        assert!(waiter.is_set(), "the finished job");
        waiter.clear();
        core.poll_replacement();
        assert!(!core.replacement_running(), "woken before the result was there");
        assert!(waiter.is_set(), "the next app server was not told whom to wake");
    }

    fn new_server() -> Replaced {
        Replaced::Up(Box::new(ReplaceTestHost::new(Some(crate::VERSION.to_string()), 11)))
    }

    #[test]
    fn a_launch_during_a_swap_does_not_hold_up_the_desktop() {
        let (mut core, _tx) = core_in_a_swap();
        let asked = std::time::Instant::now();
        core.apply(launch_msg("btop", "sh"));
        assert!(asked.elapsed() < std::time::Duration::from_secs(2), "the launch waited {:?}", asked.elapsed());
    }

    #[test]
    fn a_launch_during_a_swap_is_shown_and_opens_in_the_new_server() {
        let (mut core, tx) = core_in_a_swap();
        core.apply(ClientMsg::OpenSettings);
        core.apply(launch_msg("btop", "sh"));
        assert!(on_screen(&core, "Starting btop"), "the desktop must say that the app is starting");
        assert!(core.focused_is_settings(), "the focus stays until the window is there");
        end_swap(&mut core, tx, new_server());
        assert_eq!(core.window_count(), 2, "Settings and the app");
        assert!(!core.focused_is_settings(), "the new window has the focus");
        assert!(!on_screen(&core, "Starting btop"), "the line goes once the app is open");
    }

    #[test]
    fn launches_wait_through_a_failed_bring_up() {
        let (mut core, tx) = core_in_a_swap();
        end_swap(&mut core, tx, Replaced::Failed(std::io::Error::other("no server")));
        for name in ["one", "two", "three"] {
            core.apply(launch_msg(name, "sh"));
        }
        assert!(on_screen(&core, "Starting one"), "the desktop must say that the apps are starting");
        let tx = swap(&mut core);
        end_swap(&mut core, tx, new_server());
        let titles: Vec<&str> = core.titles.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(titles, ["one", "two", "three"]);
    }

    #[test]
    fn an_app_that_cannot_start_is_named_on_the_screen() {
        let mut core = SessionCore::new(100, 30, Config::default());
        core.apply(launch_msg("nosuch", "/nonexistent/nosuch"));
        assert_eq!(core.window_count(), 0);
        assert!(on_screen(&core, "Could not start nosuch"), "a failed launch must not be silent");
    }

    /// Twice on the button while there is no app server is still one assistant.
    #[test]
    fn the_assistant_waits_for_the_new_server_too() {
        let (mut core, tx) = core_in_a_swap();
        for _ in 0..2 {
            core.start_assistant("sh".into(), vec![], std::env::temp_dir());
        }
        assert!(on_screen(&core, "Starting Assistant"));
        assert_eq!(core.window_count(), 0);
        end_swap(&mut core, tx, new_server());
        assert_eq!(core.window_count(), 1);
        assert!(core.assistant_window().is_some_and(|id| core.wm.focused() == Some(id)));
    }

    /// When the old server is kept after all, it takes the launch.
    #[test]
    fn a_launch_opens_in_the_old_server_when_that_is_kept() {
        let (mut core, tx) = core_in_a_swap();
        core.apply(launch_msg("btop", "sh"));
        end_swap(&mut core, tx, Replaced::Kept);
        assert_eq!(core.window_count(), 1);
    }
}
