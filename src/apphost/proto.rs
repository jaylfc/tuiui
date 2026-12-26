//! Wire protocol between the frontend (`RemoteAppHost`) and the apphost server.
//! Newline-delimited JSON, mirroring `crate::protocol`. Image bytes ride as
//! base64 strings; grids ride as serialized `CellBuffer`s.

use crate::buffer::CellBuffer;
use crate::kittygfx::Placement;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Write};

/// frontend → apphost.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum HostReq {
    Spawn { req_id: u64, cmd: String, args: Vec<String>, cwd: Option<String>, cols: i32, rows: i32, #[serde(default)] env: Vec<(String, String)>, #[serde(default)] tmux: Option<String> },
    /// Write `bytes` to the app. With a `req_id` (v12+, 0 = none) the apphost
    /// answers with `HostEvt::InputDone`; an older one ignores the field.
    Input {
        app: u64,
        bytes: Vec<u8>,
        #[serde(default)]
        req_id: u64,
    },
    Resize { app: u64, cols: i32, rows: i32 },
    /// Scroll the app's scrollback view by `lines` (+ = back into history).
    Scroll { app: u64, lines: i32 },
    SetMeta { app: u64, meta: Vec<u8> },
    Kill { app: u64 },
    /// Ask the apphost to enumerate its hosted apps. The apphost replies with
    /// `HostEvt::AppList`. Used by `tuiui ps` / `tuiui kill-app`.
    ListApps,
    /// Stop the apphost process entirely (full shutdown / `tuiui kill`).
    Shutdown,
    /// (v3+) Restrict this connection's `Frame` stream to `apps` (empty = no
    /// frames at all) and mark it a *viewer*: it no longer counts toward bell
    /// / clipboard forwarding. Sent by `tuiui view` (one app) and `tuiui ps`
    /// (none). A pre-v3 apphost can't parse the variant; `recv` skips the line
    /// and the connection just keeps getting every frame, which the CLI
    /// tolerates.
    Watch { apps: Vec<u64> },
    /// (v13+) From now on send this connection's pictures as `Frame.rows`, and
    /// the next one of each app in `again` in full, because one before it was
    /// lost. The first request makes the next picture of every app a full one.
    /// Check the roster for [`PICTURES_PROTO`] before.
    Pictures {
        #[serde(default)]
        again: Vec<u64>,
    },
    /// (v4+) Read `count` lines of the app's text starting at line `from`,
    /// numbered from the oldest retained scrollback line (0) through the end
    /// of the screen. The apphost replies with `HostEvt::Text` on this
    /// connection only. `count` is capped server-side at
    /// [`MAX_READ_LINES`]. A pre-v4 apphost skips this unknown variant (`recv`
    /// skips unparseable lines), so callers MUST check the roster `proto >= 4`
    /// before sending it or they will wait forever.
    ReadText { req_id: u64, app: u64, from: u32, count: u32 },
    /// (v14+) Read `count` lines of the app's text starting at line `from`,
    /// `count` lines, returning runs of identical cell attributes and
    /// wrapping info. The apphost replies with `HostEvt::Cells`.
    ReadCells { req_id: u64, app: u64, from: u32, count: u32 },
    /// (v7+) Replace the program running inside `app`'s PTY without changing
    /// its `AppId`, so the daemon window, its position, label and dock entry
    /// all survive. `None` for `cmd`/`args`/`cwd` reuses the app's previous
    /// launch value. The apphost spawns the new child first and only swaps it
    /// in once that succeeds; on failure the old child is untouched and
    /// `HostEvt::SpawnFailed` comes back instead. Replies go only to the
    /// requesting connection. A pre-v7 apphost skips the unparseable line and
    /// never answers, so callers MUST check the roster `proto >= 7` first.
    Respawn {
        req_id: u64,
        app: u64,
        #[serde(default)]
        cmd: Option<String>,
        #[serde(default)]
        args: Option<Vec<String>>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
        #[serde(default)]
        tmux: Option<String>,
    },
    /// (v11+) Ask the app server to exit, but ONLY if it owns no running app.
    /// The app server decides in one atomic step under its host lock, so an app
    /// launched at that exact moment is never closed. Replies with
    /// `HostEvt::ReplaceResult` on the requesting connection. A pre-v11 app
    /// server skips the unparseable line and never answers, so callers MUST
    /// check the roster `proto >= 11` first (and wait on the reply with a
    /// timeout regardless). Used by the daemon to replace an idle app server
    /// that runs another build after an update (tsk-b7wpsh).
    ReplaceIfIdle { req_id: u64 },
}

/// Most lines one `ReadText` reply carries; larger `count`s are clamped.
pub const MAX_READ_LINES: u32 = 5000;

/// A PNG the app transmitted, base64-encoded, sent once per (frontend, app, id).
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ImgBlob {
    pub image_id: u32,
    pub png_b64: String,
}

/// The apphost wire-protocol version this binary speaks. Bump on ANY change
/// to `HostReq`/`HostEvt`.
///
/// v2 — added an optional `pid` field to `HostEvt::Spawned` so the daemon
/// (via `RemoteAppHost`) can populate the activity monitor's `pid` column.
/// `#[serde(default)]` keeps it backward-compatible: a v1 apphost omits the
/// field and the v2 frontend fills `None`; a v1 frontend ignores the unknown
/// field on a v2 wire payload (serde default is permissive). Do NOT bump
/// `MIN_COMPAT`.
///
/// v3 — the apphost serves several frontends at once (daemon + `tuiui view`
/// / `tuiui ps`), adds `HostReq::Watch`, and new `#[serde(default)]` fields:
/// `Frame.title` / `Frame.cursor`, `RosterEntry.pid`, `AppListEntry.meta` /
/// `AppListEntry.title`. All additive — a v2 peer on either side degrades to
/// v2 behaviour, so `MIN_COMPAT` stays put.
///
/// v4: adds `HostReq::ReadText` / `HostEvt::Text`: read an app's scrollback
/// as plain text over the socket. Purely additive, `MIN_COMPAT` stays put. A
/// pre-v4 apphost skips the unknown request variant (`recv` skips
/// unparseable lines) and never answers, so callers must check the roster
/// `proto >= 4` before sending `ReadText` or they will wait forever.
///
/// v5: list entries carry the app's spawn cwd (`AppListEntry.cwd`); additive,
/// MIN_COMPAT unchanged.
///
/// v6: `HostEvt::Frame.bracketed_paste` carries the app's DECSET 2004 state so
/// the daemon only forwards paste markers to apps that asked for them; additive,
/// MIN_COMPAT unchanged (an old apphost reads as false, so markers get stripped).
///
/// v7: adds `HostReq::Respawn` / `HostEvt::Respawned` (`tuiui restart`): swap
/// an app's child process in place under the same `AppId`. Purely additive,
/// MIN_COMPAT unchanged: the daemon never sends `Respawn`, and an older
/// apphost skips the unparseable request line.
///
/// v8: `HostEvt::Frame.scroll_offset` carries how many lines the app's view is
/// scrolled back into history (0 = live), so the daemon's keyboard scrollback
/// decides from the apphost's real, clamped offset instead of an estimate.
/// Additive, MIN_COMPAT unchanged (an old apphost reads as 0: live).
///
/// v9: `HostEvt::Gone` carries `exit: Option<u32>`, the child's exit code when
/// the apphost knows it (`Some(code)` for a child that exited by itself; a
/// signal death reads as non-zero). `None` for an app the app server was told
/// to kill, an app that exited before the code could be read, or an apphost
/// older than v9 (it omits the field). Purely additive, MIN_COMPAT unchanged:
/// an old frontend ignores the unknown field and an old apphost omits it.
///
/// v10 (tsk-cwqmjh, the answer-v10 release): (1) a successful `Respawn` is
/// broadcast as `HostEvt::Respawned { req_id: 0, .. }` to EVERY connection
/// BEFORE the new run's first frame, so a frontend that did not ask for the
/// respawn still learns the app's run changed (and can end its pending
/// `--answer` rules); `req_id: 0` marks an unsolicited broadcast (a request's
/// `req_id` is never 0). (2) `CellBuffer` carries a `#[serde(default)]`
/// `spacers` list marking the wide-char spacer columns (the second column of
/// a wide char), so a reader can skip them instead of reading them as spaces.
/// Both additive, MIN_COMPAT unchanged: an old frontend ignores the broadcast
/// (it completes no request whose `req_id` is 0) and reads no spacers, and an
/// old apphost omits the field.
///
/// v11 (tsk-b7wpsh, the idle-app-server stopgap): (1) `HostEvt::Roster` gains
/// `#[serde(default)] build: Option<String>`, the app server's build version, so
/// a frontend can tell an app server of another build (an absent field = an older
/// app server that cannot say). (2) `HostReq::ReplaceIfIdle { req_id }` asks the
/// app server to exit, but ONLY if it owns no running app, decided inside the app
/// server in one atomic step under its host lock so an app launched at that moment
/// is never closed; the reply is `HostEvt::ReplaceResult { req_id, replaced,
/// reason }`. An app server older than v11 skips the unknown request line and
/// never answers, so a frontend MUST check the roster `proto >= 11` before sending
/// it or it will wait forever (it waits on the reply channel with a timeout, so
/// even a mistaken send only stalls that one request). Both purely additive,
/// MIN_COMPAT unchanged: an old apphost omits `build` (reads as `None`) and
/// ignores `ReplaceIfIdle`; an old frontend ignores `build` and `ReplaceResult`.
///
/// v12 (tsk-2dobhp): `HostReq::Input` carries an optional `req_id`, answered
/// with `HostEvt::InputDone`, so a sender learns that its own input was not
/// delivered. Without one only a loss is reported. Additive, MIN_COMPAT
/// unchanged: an older apphost ignores the field and never answers, so a
/// frontend checks the roster `proto >= 12` before it waits for the answer.
///
/// v13: `HostReq::Pictures` asks for pictures as `Frame.rows`, only the changed
/// rows. Additive, MIN_COMPAT unchanged: without the request `Frame.grid` is as
/// before, and an older apphost never sends rows.
///
/// v14: adds `HostReq::Spawn` with `env` and `tmux`, `HostReq::ReadCells`,
/// `AppListEntry::viewers`, and `TMUX_PROTO`. Every new field is `#[serde(default)]`.
/// A pre-v14 apphost ignores the new `Spawn` fields and an old frontend skips
/// the new `ReadCells` variant.
pub const PROTO_VERSION: u32 = 14;

/// The first protocol version that understands `HostReq::Spawn` with `env` and `tmux`,
/// `HostReq::ReadCells`, and `AppListEntry::viewers`.
pub const TMUX_PROTO: u32 = 14;

// Compile-time invariant: the tmux proto must not exceed the current proto.
const _: () = assert!(
    TMUX_PROTO <= PROTO_VERSION,
    "the tmux protocol floor must not exceed the current proto"
);

/// The first protocol version that understands `HostReq::Pictures`.
pub const PICTURES_PROTO: u32 = 13;

/// The first protocol version that answers `HostReq::Input`.
pub const INPUT_REPLY_PROTO: u32 = 12;

/// The protocol version the idle-replace request (`ReplaceIfIdle`, tsk-b7wpsh)
/// was introduced in. A FIXED floor, deliberately NOT `PROTO_VERSION`: the
/// daemon must only ask servers that can answer this request, and asking a
/// server that declares a HIGHER proto is harmless but asking one that declares
/// a lower proto stalls it. Gating on `PROTO_VERSION` instead would move the
/// floor on every future bump (at 12, every v11 server would read as "too old"
/// and never be replaced). Pin the floor to the version that added the request.
pub const REPLACE_IF_IDLE_PROTO: u32 = 11;

// Compile-time invariant (tsk-b7wpsh review 13307 item 2): the replace floor
// must not exceed the current proto, or no server could ever reach it and the
// idle replace would never fire. A const assert so a future bump that moves
// PROTO_VERSION below the floor fails the build, not a test.
const _: () = assert!(
    REPLACE_IF_IDLE_PROTO <= PROTO_VERSION,
    "the replace floor must not exceed the current proto"
);

/// The OLDEST apphost protocol this frontend can safely talk to. Apphosts
/// predating the `proto` roster field report 0. Bump this to `PROTO_VERSION`
/// ONLY when a change genuinely breaks older apphosts — doing so arms the
/// post-update safety dialog ("restart the app server, closes your apps"),
/// giving users a chance to save work instead of silent breakage.
pub const MIN_COMPAT: u32 = 0;

/// One app's metadata in the on-connect roster.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RosterEntry {
    pub app: u64,
    pub meta: Vec<u8>,
    /// The app's OS pid (v3+), so a restored window keeps its activity-monitor
    /// pid and the Claude title sync can find the session.
    #[serde(default)]
    pub pid: Option<u32>,
}

/// One row in `HostEvt::AppList` — a snapshot of a hosted app's state. Used by
/// `tuiui ps`. `age_secs` is seconds since the app was spawned (so the client
/// doesn't need a synchronized clock with the apphost).
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct AppListEntry {
    pub app: u64,
    pub cmd: String,
    pub args: Vec<String>,
    pub pid: Option<u32>,
    pub cols: i32,
    pub rows: i32,
    pub age_secs: u64,
    pub alive: bool,
    /// The frontend's opaque window metadata (v3+; empty = no desktop window
    /// stored one). `tuiui ps --json` decodes it via
    /// [`crate::session::decode_window_meta`] for the dock group / label.
    #[serde(default)]
    pub meta: Vec<u8>,
    /// The app's own OSC 0/2 title (v3+).
    #[serde(default)]
    pub title: Option<String>,
    /// The working directory the app was spawned in (v5+; `None` = unknown /
    /// old apphost).
    #[serde(default)]
    pub cwd: Option<String>,
    /// The number of connections watching exactly this app (v14+). The desktop,
    /// which watches all, does not count.
    #[serde(default)]
    pub viewers: u32,
}

/// A cell colour as the app set it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub enum CellColor {
    #[default]
    Default,
    Indexed(u8),
    Rgb { r: u8, g: u8, b: u8 },
}

/// The second column of a wide character is left out.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CellRun {
    /// The text content of this run.
    pub text: String,
    /// The foreground colour as set by the app.
    pub fg: CellColor,
    /// The background colour as set by the app.
    pub bg: CellColor,
    /// The cell attributes (bold, dim, italic, underline, blink, reverse, hidden, strike).
    pub attrs: crate::cell::CellAttrs,
    /// Whether this run continues into the next line (i.e., not wrapped at the end of the screen).
    #[serde(default)]
    pub wrapped: bool,
}

/// A row of cells from the app's screen, as returned by `HostEvt::Cells`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CellRow {
    /// The text of this line.
    pub text: String,
    /// Runs of identical cell attributes.
    pub runs: Vec<CellRun>,
    /// Whether this line is wrapped and continues in the next request.
    #[serde(default)]
    pub wrapped: bool,
}

/// What became of one `HostReq::Input`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputOutcome {
    /// Waiting for the app, or already read by it.
    Queued,
    /// Dropped whole: the app is not reading and its queue is full.
    Full,
    /// An Enter held back once, because text this connection sent before it was
    /// dropped: it would have submitted whatever was there already.
    EnterHeld,
    /// No such app, or it has exited.
    Gone,
}

/// apphost → frontend.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum HostEvt {
    /// The app's current grid + placements, plus any not-yet-sent image blobs.
    Frame {
        app: u64,
        grid: CellBuffer,
        placements: Vec<Placement>,
        images: Vec<ImgBlob>,
        alive: bool,
        mouse: crate::mouse::AppMouse,
        /// Bell rings since the previous frame (default 0 across version skew).
        #[serde(default)]
        bells: u32,
        /// The app's latest OSC-52 clipboard store, forwarded to the host.
        #[serde(default)]
        clip: Option<String>,
        /// The app's OSC 0/2 window title (v3+; `None` = unset / old apphost).
        #[serde(default)]
        title: Option<String>,
        /// The emulator cursor `(col, row)` when visible (v3+).
        #[serde(default)]
        cursor: Option<(u16, u16)>,
        /// The app enabled bracketed paste, DECSET 2004 (v6+).
        #[serde(default)]
        bracketed_paste: bool,
        /// Lines the view is scrolled back into history, 0 = live (v8+).
        #[serde(default)]
        scroll_offset: u32,
        /// The picture for a connection that asked with `HostReq::Pictures`
        /// (v13+). `grid` is then empty.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rows: Option<crate::apphost::rows::Rows>,
    },
    /// The app's child exited. `exit` (v9+) carries the child's exit code when
    /// the apphost knows it: `Some(code)` for a child that exited by itself
    /// (a signal death reads as non-zero), `None` for an app the app server was
    /// told to kill, an app that exited before the code could be read, or an
    /// apphost older than v9. Additive: an old apphost omits the field and a
    /// new one reads it as `None`.
    Gone {
        app: u64,
        #[serde(default)]
        exit: Option<u32>,
    },
    /// Sent right after a frontend connects so it can rebuild its window list.
    Roster {
        apps: Vec<RosterEntry>,
        /// The apphost's [`PROTO_VERSION`] (0 = an apphost too old to say).
        #[serde(default)]
        proto: u32,
        /// The app server's build version (v11+), so a frontend can tell it is
        /// talking to an app server of another build after an update. `None`
        /// = an app server too old to say (treated as another build). Additive:
        /// an old apphost omits the field, an old frontend ignores it.
        #[serde(default)]
        build: Option<String>,
    },
    SpawnFailed { req_id: u64, error: String },
    /// Reply to `HostReq::Spawn`. The apphost now also reports the child's
    /// OS pid (v2+; v1 apphosts omit the field, the frontend fills `None`).
    /// The daemon's activity monitor uses this to fill the panel's `pid`
    /// column in normal daemon mode.
    Spawned {
        req_id: u64,
        app: u64,
        #[serde(default)]
        pid: Option<u32>,
    },
    /// (v7+) Reply to `HostReq::Respawn`: the child was swapped in place under
    /// the same `AppId`; `pid` is the new child's pid. Sent only to the
    /// requesting connection (failure is `SpawnFailed`).
    Respawned {
        req_id: u64,
        app: u64,
        #[serde(default)]
        pid: Option<u32>,
    },
    /// Reply to `HostReq::ListApps`.
    AppList { apps: Vec<AppListEntry> },
    /// (v11+) Reply to `HostReq::ReplaceIfIdle`, sent on the requesting
    /// connection only. `replaced` is true when the app server exited because
    /// it owned no running app; false when it still owns one (it stays up,
    /// `reason` says why). Additive: an old frontend ignores the variant.
    ReplaceResult {
        req_id: u64,
        replaced: bool,
        #[serde(default)]
        reason: Option<String>,
    },
    /// (v4+) Reply to `HostReq::ReadText`: plain text lines (trailing spaces
    /// trimmed) starting at the requested `from`, and `total` = every line
    /// available (scrollback + screen). An out-of-range `from` gives empty
    /// `lines` with the real `total`; an unknown app gives empty / 0.
    Text { req_id: u64, app: u64, lines: Vec<String>, total: u32 },
    /// (v14+) Reply to `HostReq::ReadCells`: cell rows with runs of identical
    /// attributes and wrapping info. Colours as the app set them (one of 16,
    /// one of 256, RGB, or default), not as a theme shows them. The second
    /// column of a wide character is left out.
    Cells { req_id: u64, app: u64, total: u32, screen_top: u32, rows: Vec<CellRow> },
    /// (v12+) What became of a `HostReq::Input`, to its sender only: always for
    /// one with a `req_id`, and for one without (`req_id` 0 here) only when the
    /// app did not get it (`Full`, `EnterHeld`).
    InputDone { req_id: u64, app: u64, outcome: InputOutcome },
}

/// Write a newline-JSON message. Returns `Err` if the peer is gone.
pub fn send<T: Serialize, W: Write>(w: &mut W, msg: &T) -> std::io::Result<()> {
    let mut buf = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    buf.push(b'\n');
    w.write_all(&buf)
}

/// Read one newline-JSON message into `T` (a frontend reading apphost events,
/// capped at `MAX_EVENT_LINE`). `Ok(None)` on EOF.
///
/// A single unparseable (or blank) line is logged and SKIPPED rather than
/// returned as an error: the reader loops break on `Err`, so without this a
/// lone corrupted/truncated frame would tear down the whole apphost connection
/// — dropping the frame stream for every window at once. Genuine IO errors
/// from the socket still propagate (via `?`), so a dead peer breaks the loop
/// instead of busy-spinning.
pub fn recv<T: for<'de> Deserialize<'de>, R: BufRead>(r: &mut R) -> std::io::Result<Option<T>> {
    recv_capped(r, crate::protocol::MAX_EVENT_LINE)
}

/// [`recv`] with an explicit per-line cap. The apphost server reads untrusted
/// requests with `MAX_HOST_LINE`; frontends read our own events via [`recv`].
pub fn recv_capped<T: for<'de> Deserialize<'de>, R: BufRead>(r: &mut R, max: usize) -> std::io::Result<Option<T>> {
    let mut line = Vec::new();
    loop {
        line.clear();
        match crate::protocol::read_line_capped(r, &mut line, max) {
            Ok(0) => return Ok(None), // EOF
            Ok(_) => {}
            Err(e) => {
                if e.kind() == std::io::ErrorKind::InvalidData {
                    crate::dbg_log(&format!(
                        "proto: apphost peer sent a line over the {} byte limit; closing that connection",
                        max
                    ));
                }
                return Err(e);
            }
        }
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue; // tolerate blank/keepalive lines
        }
        match serde_json::from_slice(trimmed) {
            Ok(msg) => return Ok(Some(msg)),
            // Not `{e}`: it can quote the line.
            Err(e) => crate::dbg_log(&format!("proto: skipping unparseable line ({:?} at column {})", e.classify(), e.column())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recv_skips_a_bad_line_and_keeps_the_stream_alive() {
        // A corrupted/blank line between two valid frames must NOT end the
        // stream (which would drop every window's frames at once).
        let stream = b"not json at all\n\n{\"Gone\":{\"app\":7}}\n";
        let mut r = std::io::BufReader::new(&stream[..]);
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Gone { app, .. } => assert_eq!(app, 7, "recovered the next valid frame"),
            other => panic!("expected Gone after skipping junk, got {other:?}"),
        }
        // Then clean EOF.
        assert!(recv::<HostEvt, _>(&mut r).unwrap().is_none());
    }

    #[test]
    fn roster_proto_round_trips_and_legacy_defaults_to_zero() {
        let evt = HostEvt::Roster { apps: vec![], proto: PROTO_VERSION, build: Some(crate::VERSION.to_string()) };
        let mut buf: Vec<u8> = Vec::new();
        send(&mut buf, &evt).unwrap();
        let mut r = std::io::BufReader::new(&buf[..]);
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Roster { proto, .. } => assert_eq!(proto, PROTO_VERSION),
            _ => panic!("wrong variant"),
        }
        // A roster from an apphost that predates the field parses with proto 0.
        let legacy = br#"{"Roster":{"apps":[]}}
"#;
        let mut r = std::io::BufReader::new(&legacy[..]);
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Roster { proto, .. } => assert_eq!(proto, 0),
            _ => panic!("wrong variant"),
        }
    }
    #[test]
    fn spawned_with_pid_round_trips_and_legacy_omits_pid() {
        // Modern v2 wire: Spawned carries the child pid.
        let evt = HostEvt::Spawned { req_id: 42, app: 7, pid: Some(12345) };
        let mut buf: Vec<u8> = Vec::new();
        send(&mut buf, &evt).unwrap();
        let mut r = std::io::BufReader::new(&buf[..]);
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Spawned { req_id, app, pid } => {
                assert_eq!(req_id, 42);
                assert_eq!(app, 7);
                assert_eq!(pid, Some(12345));
            }
            _ => panic!("wrong variant"),
        }
        // A v1 apphost that predates the pid field still parses fine on a
        // v2 frontend (#[serde(default)] on `pid`).
        let legacy = br#"{"Spawned":{"req_id":1,"app":2}}
"#;
        let mut r = std::io::BufReader::new(&legacy[..]);
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Spawned { req_id, app, pid } => {
                assert_eq!(req_id, 1);
                assert_eq!(app, 2);
                assert_eq!(pid, None);
            }
            _ => panic!("wrong variant"),
        }
    }
    use crate::cell::Cell;

    #[test]
    fn req_round_trips() {
        let msgs = vec![
            HostReq::Spawn { req_id: 7, cmd: "sh".into(), args: vec!["-c".into()], cwd: None, cols: 80, rows: 24, env: vec![], tmux: None },
            HostReq::Input { app: 3, bytes: vec![1, 2, 3], req_id: 0 },
            HostReq::Resize { app: 3, cols: 100, rows: 40 },
            HostReq::SetMeta { app: 3, meta: vec![9, 9] },
            HostReq::Kill { app: 3 },
            HostReq::ListApps,
            HostReq::Shutdown,
            HostReq::Watch { apps: vec![4, 5] },
            HostReq::Watch { apps: vec![] },
            HostReq::ReadText { req_id: 5, app: 3, from: 10, count: 50 },
            HostReq::Respawn { req_id: 9, app: 3, cmd: Some("sh".into()), args: Some(vec!["-c".into()]), cwd: Some("/tmp".into()), env: vec![], tmux: None },
        ];
        for m in msgs {
            let mut buf: Vec<u8> = Vec::new();
            send(&mut buf, &m).unwrap();
            let mut r = std::io::BufReader::new(&buf[..]);
            let back: HostReq = recv(&mut r).unwrap().unwrap();
            assert_eq!(format!("{m:?}"), format!("{back:?}"));
        }
    }

    #[test]
    fn text_evt_round_trips() {
        let m = HostEvt::Text { req_id: 5, app: 3, lines: vec!["a".into(), String::new(), "c d".into()], total: 203 };
        let mut buf: Vec<u8> = Vec::new();
        send(&mut buf, &m).unwrap();
        let mut r = std::io::BufReader::new(&buf[..]);
        let back: HostEvt = recv(&mut r).unwrap().unwrap();
        assert_eq!(format!("{m:?}"), format!("{back:?}"));
    }

    #[test]
    fn respawn_defaults_missing_fields_and_respawned_round_trips() {
        // An old Respawn without cmd/args/cwd must parse with all None.
        let legacy = b"{\"Respawn\":{\"req_id\":1,\"app\":2}}\n";
        let mut r = std::io::BufReader::new(&legacy[..]);
        match recv::<HostReq, _>(&mut r).unwrap().unwrap() {
            HostReq::Respawn { req_id, app, cmd, args, cwd, env, tmux } => {
                assert_eq!((req_id, app), (1, 2));
                assert_eq!((cmd, args, cwd, env, tmux), (None, None, None, vec![], None));
            }
            other => panic!("expected Respawn, got {other:?}"),
        }
        // A full Respawned round-trips; one without pid defaults to None.
        let evt = HostEvt::Respawned { req_id: 9, app: 3, pid: Some(777) };
        let mut buf: Vec<u8> = Vec::new();
        send(&mut buf, &evt).unwrap();
        let mut r = std::io::BufReader::new(&buf[..]);
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Respawned { req_id, app, pid } => assert_eq!((req_id, app, pid), (9, 3, Some(777))),
            other => panic!("wrong variant {other:?}"),
        }
        let legacy = b"{\"Respawned\":{\"req_id\":1,\"app\":2}}\n";
        let mut r = std::io::BufReader::new(&legacy[..]);
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Respawned { pid, .. } => assert_eq!(pid, None),
            other => panic!("wrong variant {other:?}"),
        }
    }

    /// tsk-cwqmjh item 3: this release adds the Respawned broadcast (item 1) and the
    /// per-row wide-char spacer columns (item 2); both are additive on protocol v10.
    /// MIN_COMPAT stays 0 (nothing is old enough to break), so only the version moves.
    #[test]
    fn proto_version_is_pinned_with_compat_unchanged() {
        assert_eq!(PROTO_VERSION, 14, "a protocol change must bump this on purpose");
        assert_eq!(MIN_COMPAT, 0, "nothing is old enough to force an apphost restart");
    }

    /// tsk-b7wpsh review 13307 item 2: the daemon's idle-replace gate must use a
    /// FIXED floor (`REPLACE_IF_IDLE_PROTO`, the version that introduced
    /// `ReplaceIfIdle`), never `PROTO_VERSION`. Gating on `PROTO_VERSION` would
    /// move the floor on every future bump: at v12, every current v11 server
    /// would read as "too old" and never be replaced. This pins the floor to the
    /// version that added the request, independently of `PROTO_VERSION`.
    #[test]
    fn replace_if_idle_floor_is_fixed_independent_of_proto_version() {
        assert_eq!(
            REPLACE_IF_IDLE_PROTO, 11,
            "the idle-replace floor is the version that introduced ReplaceIfIdle"
        );
        // The floor must NOT track PROTO_VERSION: if it ever did, a future bump
        // would silently skip replacing every server on the previous proto. The
        // two are equal today only because v11 added both the request and this
        // release. The "floor <= proto" invariant is a compile-time const assert
        // next to the const definition (a runtime assert on two consts would
        // trip clippy::assertions_on_constants).
    }

    #[test]
    fn a_frame_with_no_wide_chars_serializes_without_a_spacers_key() {
        // tsk-cwqmjh review 13185 must-fix 1: the spacer marks must be sparse and
        // omitted when empty. A dense Vec<bool> of w*h serialized ~6 bytes per
        // cell on EVERY frame of EVERY app ("false,"), e.g. +70 KB for a 200x60
        // screen, even with no wide char on screen. RED on 3411e67: the key is
        // present with 12000 "false" entries.
        let grid = crate::buffer::CellBuffer::new(200, 60);
        let mut buf: Vec<u8> = Vec::new();
        send(&mut buf, &HostEvt::Frame {
            app: 1, grid, placements: vec![], images: vec![], alive: true,
            mouse: Default::default(), bells: 0, clip: None, title: None,
            cursor: None, bracketed_paste: false, scroll_offset: 0,
            rows: None,
        }).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(!s.contains("spacers"), "a frame with no wide chars must not carry a spacers key");
    }

    #[test]
    fn spacer_marks_round_trip_and_an_old_server_buffer_still_equals() {
        // Sparse marks survive the wire; a buffer deserialized from an old app
        // server (no key) equals a freshly built one (PartialEq must not care).
        let mut grid = crate::buffer::CellBuffer::new(8, 2);
        grid.mark_spacer(1, 0);
        grid.mark_spacer(3, 1);
        let mut buf: Vec<u8> = Vec::new();
        send(&mut buf, &grid).unwrap();
        let back: crate::buffer::CellBuffer = serde_json::from_slice(&buf).unwrap();
        assert_eq!(back, grid, "marks must round-trip");
        assert!(back.is_spacer(1, 0));
        assert!(back.is_spacer(3, 1));
        assert!(!back.is_spacer(0, 0));
        assert!(!back.is_spacer(2, 0));
        // An old app server omits the key entirely: serialize a fresh buffer
        // (empty marks are skipped), strip the key back out defensively, and
        // deserialize. It must equal the fresh buffer (PartialEq must not care).
        let fresh = crate::buffer::CellBuffer::new(8, 2);
        let mut legacy_buf: Vec<u8> = Vec::new();
        send(&mut legacy_buf, &fresh).unwrap();
        assert!(!String::from_utf8_lossy(&legacy_buf).contains("spacers"));
        let mut v: serde_json::Value = serde_json::from_slice(&legacy_buf).unwrap();
        v.as_object_mut().unwrap().remove("spacers");
        let old: crate::buffer::CellBuffer = serde_json::from_value(v).unwrap();
        assert_eq!(old, fresh, "a buffer with no spacers must equal an old-server deserialize");
    }

    #[test]
    fn frame_round_trips_with_grid() {
        let mut grid = CellBuffer::new(4, 2);
        grid.set(1, 0, Cell { ch: 'X', ..Default::default() });
        let evt = HostEvt::Frame {
            app: 5,
            grid: grid.clone(),
            placements: vec![Placement { image_id: 1, col: 0, row: 0, cols: 2, rows: 1 }],
            images: vec![ImgBlob { image_id: 1, png_b64: "QUJD".into() }],
            alive: true,
            mouse: Default::default(),
            bells: 2,
            clip: Some("copied".into()),
            title: Some("✳ my session".into()),
            cursor: Some((3, 1)),
            bracketed_paste: true,
            scroll_offset: 0,
            rows: None,
        };
        let mut buf: Vec<u8> = Vec::new();
        send(&mut buf, &evt).unwrap();
        let mut r = std::io::BufReader::new(&buf[..]);
        let back: HostEvt = recv(&mut r).unwrap().unwrap();
        match back {
            HostEvt::Frame { app, grid: g, placements, images, alive, mouse, bells, clip, title, cursor, bracketed_paste, .. } => {
                assert!(bracketed_paste);
                assert_eq!(title.as_deref(), Some("✳ my session"));
                assert_eq!(cursor, Some((3, 1)));
                assert_eq!(app, 5);
                assert_eq!(g, grid);
                assert_eq!(placements.len(), 1);
                assert_eq!(images[0].png_b64, "QUJD");
                assert!(alive);
                assert_eq!(mouse, Default::default());
                assert_eq!(bells, 2);
                assert_eq!(clip.as_deref(), Some("copied"));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn v2_frame_without_title_or_cursor_still_parses() {
        // A v2 apphost's Frame has neither field; a v3 frontend must default them.
        let mut buf: Vec<u8> = Vec::new();
        let grid = CellBuffer::new(1, 1);
        send(&mut buf, &HostEvt::Frame {
            app: 1, grid, placements: vec![], images: vec![], alive: true,
            mouse: Default::default(), bells: 0, clip: None, title: None, cursor: None, bracketed_paste: false, scroll_offset: 0,
            rows: None,
        }).unwrap();
        let mut v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        let f = v.get_mut("Frame").unwrap().as_object_mut().unwrap();
        f.remove("title");
        f.remove("cursor");
        let line = format!("{}\n", serde_json::to_string(&v).unwrap());
        let mut r = std::io::BufReader::new(line.as_bytes());
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Frame { title, cursor, .. } => {
                assert!(title.is_none());
                assert!(cursor.is_none());
            }
            other => panic!("wrong variant {other:?}"),
        }
    }

    #[test]
    fn roster_pid_and_app_list_meta_default_for_v2_peers() {
        let legacy = br#"{"Roster":{"apps":[{"app":3,"meta":[1]}],"proto":2}}
{"AppList":{"apps":[{"app":3,"cmd":"sh","args":[],"pid":9,"cols":80,"rows":24,"age_secs":5,"alive":true}]}}
"#;
        let mut r = std::io::BufReader::new(&legacy[..]);
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Roster { apps, .. } => assert_eq!(apps[0].pid, None),
            other => panic!("wrong variant {other:?}"),
        }
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::AppList { apps } => {
                assert!(apps[0].meta.is_empty());
                assert!(apps[0].title.is_none());
            }
            other => panic!("wrong variant {other:?}"),
        }
    }
    /// A legitimate frame carrying a large image (about 20 MiB of base64) is
    /// over the apphost REQUEST cap but must be accepted by the frontend-side
    /// event reader; the server-side request reader still rejects it.
    #[test]
    fn large_event_frame_is_accepted_by_the_event_reader() {
        let evt = HostEvt::Frame {
            app: 1,
            grid: CellBuffer::new(2, 1),
            placements: vec![],
            images: vec![ImgBlob { image_id: 1, png_b64: "A".repeat(20 << 20) }],
            alive: true,
            mouse: Default::default(),
            bells: 0,
            clip: None,
            title: None,
            cursor: None,
            bracketed_paste: false,
            scroll_offset: 0,
            rows: None,
        };
        let mut buf: Vec<u8> = Vec::new();
        send(&mut buf, &evt).unwrap();
        assert!(buf.len() > crate::protocol::MAX_HOST_LINE);
        let mut r = std::io::BufReader::new(&buf[..]);
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Frame { images, .. } => assert_eq!(images[0].png_b64.len(), 20 << 20),
            other => panic!("wrong variant {other:?}"),
        }
        let mut r = std::io::BufReader::new(&buf[..]);
        let err = recv_capped::<HostEvt, _>(&mut r, crate::protocol::MAX_HOST_LINE).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }


    #[test]
    fn old_frame_without_bracketed_paste_parses_as_false() {
        let mut buf: Vec<u8> = Vec::new();
        send(&mut buf, &HostEvt::Frame {
            app: 1, grid: CellBuffer::new(1, 1), placements: vec![], images: vec![], alive: true,
            mouse: Default::default(), bells: 0, clip: None, title: None, cursor: None,
            bracketed_paste: true,
            scroll_offset: 0,
            rows: None,
        }).unwrap();
        let mut v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        v.get_mut("Frame").unwrap().as_object_mut().unwrap().remove("bracketed_paste");
        let line = format!("{}\n", v);
        let mut r = std::io::BufReader::new(line.as_bytes());
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Frame { bracketed_paste, .. } => assert!(!bracketed_paste),
            _ => panic!("wrong variant"),
        }
    }

    // A pre-v8 apphost sends no scroll_offset: the frame still parses and
    // reads as live (0), so keyboard scrollback leaves Home/End to the app.
    #[test]
    fn old_frame_without_scroll_offset_parses_as_live() {
        let mut buf: Vec<u8> = Vec::new();
        send(&mut buf, &HostEvt::Frame {
            app: 1, grid: CellBuffer::new(1, 1), placements: vec![], images: vec![], alive: true,
            mouse: Default::default(), bells: 0, clip: None, title: None, cursor: None,
            bracketed_paste: false,
            scroll_offset: 12,
            rows: None,
        }).unwrap();
        let mut v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(v["Frame"]["scroll_offset"], 12);
        v.get_mut("Frame").unwrap().as_object_mut().unwrap().remove("scroll_offset");
        let line = format!("{}\n", v);
        let mut r = std::io::BufReader::new(line.as_bytes());
        match recv::<HostEvt, _>(&mut r).unwrap().unwrap() {
            HostEvt::Frame { scroll_offset, .. } => assert_eq!(scroll_offset, 0),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn v13_spawn_without_env_or_tmux_parses_with_defaults() {
        let legacy = br#"{"Spawn":{"req_id":1,"cmd":"sh","args":["-c","echo hi"],"cwd":null,"cols":80,"rows":24}}
"#;
        let mut r = std::io::BufReader::new(&legacy[..]);
        match recv::<HostReq, _>(&mut r).unwrap().unwrap() {
            HostReq::Spawn { req_id, cmd, args, cwd, cols, rows, env, tmux } => {
                assert_eq!(req_id, 1);
                assert_eq!(cmd, "sh");
                assert_eq!(args, vec!["-c", "echo hi"]);
                assert_eq!(cwd, None);
                assert_eq!(cols, 80);
                assert_eq!(rows, 24);
                assert_eq!(env, Vec::<(String, String)>::new());
                assert_eq!(tmux, None);
            }
            other => panic!("expected Spawn, got {other:?}"),
        }
    }

    #[test]
    fn old_reader_skips_new_spawn_fields_and_applist_viewers() {
        let mut buf: Vec<u8> = Vec::new();
        send(&mut buf, &HostReq::Spawn {
            req_id: 7, cmd: "sh".into(), args: vec!["-c".into()], cwd: None, cols: 80, rows: 24,
            env: vec![("K".into(), "V".into())], tmux: Some("/tmp/tmux.sock".into()),
        }).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        let spawn = &v["Spawn"];
        assert_eq!(spawn["env"][0][0], "K");
        assert_eq!(spawn["tmux"], "/tmp/tmux.sock");
        #[derive(Deserialize)]
        struct OldSpawn { req_id: u64, cmd: String, cols: i32, rows: i32 }
        let old: OldSpawn = serde_json::from_value(spawn.clone()).unwrap();
        assert_eq!(old.req_id, 7);
        assert_eq!(old.cmd, "sh");
        assert_eq!(old.cols, 80);
        assert_eq!(old.rows, 24);

        let entry = AppListEntry {
            app: 1, cmd: "sh".into(), args: vec![], pid: None, cols: 80, rows: 24,
            age_secs: 0, alive: true, meta: vec![], title: None, cwd: None, viewers: 2,
        };
        let mut buf2: Vec<u8> = Vec::new();
        send(&mut buf2, &HostEvt::AppList { apps: vec![entry] }).unwrap();
        let v2: serde_json::Value = serde_json::from_slice(&buf2).unwrap();
        assert_eq!(v2["AppList"]["apps"][0]["viewers"], 2);
        #[derive(Deserialize)]
        struct OldEntry { app: u64, cmd: String }
        let old_e: OldEntry = serde_json::from_value(v2["AppList"]["apps"][0].clone()).unwrap();
        assert_eq!(old_e.app, 1);
        assert_eq!(old_e.cmd, "sh");
    }
}
