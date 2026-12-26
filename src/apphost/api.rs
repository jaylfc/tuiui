//! The `AppHost` trait — the stable seam between the frontend (`SessionCore`)
//! and whatever owns the running apps. `LocalAppHost` implements it in-process;
//! Phase 2b adds a `RemoteAppHost` that implements the identical API over a
//! socket. Every method returns owned/copyable data (no lock guards) so it can
//! cross a process boundary unchanged.

use super::AppId;
use crate::buffer::CellBuffer;
use crate::kittygfx::Placement;
use std::path::Path;

pub trait AppHost: Send {
    /// Spawn a child in a PTY and return its handle. Propagates spawn failure.
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        &mut self,
        cmd: &str,
        args: &[String],
        cwd: Option<&Path>,
        cols: i32,
        rows: i32,
        env: Option<Vec<(String, String)>>,
        tmux: Option<String>,
    ) -> std::io::Result<AppId>;

    /// Replace the app's child process in place, keeping the same `AppId` so
    /// the daemon's window, label and dock entry survive. `None` reuses the
    /// previous launch value. Spawns the new child first; only if that
    /// succeeds is the old one killed and the new PTY swapped in. Returns the
    /// new child's pid. Unknown app or failed spawn: `Err`, old child
    /// untouched. Default: unsupported.
    fn respawn(
        &mut self,
        _id: AppId,
        _cmd: Option<&str>,
        _args: Option<&[String]>,
        _cwd: Option<&Path>,
        _env: Option<Vec<(String, String)>>,
        _tmux: Option<String>,
    ) -> std::io::Result<Option<u32>> {
        Err(std::io::Error::other("respawn not supported by this host"))
    }

    /// Forward bytes to the app's PTY (no-op if unknown).
    fn input(&mut self, id: AppId, bytes: &[u8]);

    /// Resize the app's PTY/terminal (no-op if unknown).
    fn resize(&mut self, id: AppId, cols: i32, rows: i32);

    /// Scroll the app's scrollback view by `lines` (+ = back into history).
    /// Default no-op for hosts/fakes without scrollback.
    fn scroll(&mut self, id: AppId, lines: i32) { let _ = (id, lines); }

    /// Plain text of lines `from..from+count` (0 = oldest scrollback line,
    /// through the end of the screen) plus the total line count. `None` for
    /// an unknown app or a host without text access (the default).
    fn read_text(&self, id: AppId, from: u32, count: u32) -> Option<(Vec<String>, u32)> {
        let _ = (id, from, count);
        None
    }

    /// Cell rows with runs of identical attributes and wrapping info, reply to
    /// `HostReq::ReadCells`. `None` for an unknown app or a host without text
    /// access (the default).
    fn read_cells(&self, id: AppId, from: u32, count: u32) -> Option<(Vec<crate::apphost::proto::CellRow>, u32, u32)> {
        let _ = (id, from, count);
        None
    }

    /// The wire-protocol version of the host actually serving the apps.
    /// In-process hosts (and fakes) are always current; `RemoteAppHost`
    /// reports what the running apphost declared (0 = predates the field).
    fn proto_version(&self) -> u32 { crate::apphost::proto::PROTO_VERSION }

    /// The build version the host reports (tsk-b7wpsh). In-process hosts (and
    /// fakes) are always this binary's build, so they return `None` (nothing to
    /// compare); `RemoteAppHost` reports what the running app server declared
    /// on its roster (`None` = an app server too old to say). The daemon
    /// compares it against [`crate::VERSION`] to decide whether to replace an
    /// idle app server of another build, and Settings shows the older version
    /// when a busy one cannot be replaced yet.
    fn build_version(&self) -> Option<String> { None }

    /// The connection to the app server has ended. Its apps are gone with it, or
    /// at least out of reach: nothing this host answers is news any more.
    fn connection_lost(&self) -> bool { false }

    /// The process of this app server if systemd runs it. It brings a crashed one
    /// back by itself; one that stays away was stopped.
    fn kept_by_service(&self) -> Option<u32> { None }

    /// Somebody confirmed that this app server ends ([`crate::stopnote`]).
    fn stop_confirmed(&self) -> bool { false }

    /// Ask the app server to exit IF it owns no running app (tsk-b7wpsh). The
    /// decision is made inside the app server in one atomic step under its host
    /// lock, so an app launched at that exact moment is never closed. Does not
    /// wait: the answer arrives on the returned channel, `true` when the app
    /// server is exiting and `false` when it is busy and stays up. The channel
    /// closes without an answer when our connection to the server has ended.
    /// The default is `None`: in-process hosts and test fakes own no separate
    /// app server to replace.
    fn ask_replace_if_idle(&mut self) -> Option<std::sync::mpsc::Receiver<bool>> { None }

    /// Terminate the child (no-op if unknown).
    fn kill(&mut self, id: AppId);

    /// Whether the child is still running. Unknown ids report `false`.
    fn is_alive(&mut self, id: AppId) -> bool;

    /// The exit code of an app that exited by itself, once. `Some(code)` for a
    /// child that exited on its own (a signal death reads as non-zero), `None`
    /// while the app runs, for a deliberate stop ([`kill`](Self::kill)), for an
    /// app the host cannot read a code for, or a second call for the same app
    /// (the code is drained). The daemon's seat watcher restarts a seat only on
    /// `Some(non-zero)`; `None` is never a crash to restart.
    fn take_exit_code(&mut self, _id: AppId) -> Option<u32> { None }

    /// Current terminal grid for the app, or `None` if unknown.
    fn snapshot(&self, id: AppId) -> Option<CellBuffer>;

    /// Image placements the app currently declares (cell coords on its grid).
    fn placements(&self, id: AppId) -> Vec<Placement>;

    /// PNG bytes for one of the app's transmitted images, if present.
    fn image_png(&self, id: AppId, image_id: u32) -> Option<Vec<u8>>;

    /// All currently-hosted app handles (order unspecified).
    fn list(&self) -> Vec<AppId>;

    /// Store opaque frontend metadata (window geometry/title/z) for restore.
    fn set_meta(&mut self, id: AppId, meta: Vec<u8>);

    /// The last metadata stored for the app, if any (owned copy).
    fn meta(&self, id: AppId) -> Option<Vec<u8>>;

    /// Drop the host's tracking of the app (does not kill).
    fn remove(&mut self, id: AppId);

    /// Bell rings since the last call (drained; default none for test fakes).
    fn take_bells(&mut self, _id: AppId) -> u32 { 0 }

    /// The app's latest OSC-52 clipboard store, if any (drained; default none).
    fn take_clipboard(&mut self, _id: AppId) -> Option<String> { None }

    /// The latest input the app did not get (`Full` or `EnterHeld`) since the
    /// last call (drained; default none).
    fn take_input_refused(&mut self, _id: AppId) -> Option<crate::apphost::proto::InputOutcome> { None }

    /// Whether the app's child was replaced in place (`respawn`) since the last
    /// call (drained; default false). The daemon reads this to end the window's
    /// pending `--answer` rules and note a new seat start when the app it stands
    /// for restarts under the SAME `AppId` (tsk-cwqmjh item 1): the old rules
    /// belong to the run that is gone, so they must not fire into the new one.
    /// A `respawn` keeps the `AppId`, so the seat watch's new-app-id branch
    /// never fires; this is how the daemon learns the run changed.
    fn take_respawned(&mut self, _id: AppId) -> bool { false }

    /// The child process's OS pid, if known. Default returns `None` (the remote
    /// host doesn't surface this to its in-process callers).
    fn pid(&self, _id: AppId) -> Option<u32> { None }

    /// The wall-clock instant the app was spawned, if known. Default returns
    /// `None` (the remote host doesn't surface this to its in-process callers).
    fn spawn_time(&self, _id: AppId) -> Option<std::time::Instant> { None }

    /// The original `cmd` + `args` used to launch the app, if the host tracks
    /// them. Default returns `None`. `LocalAppHost` returns them for apps it
    /// spawned; `RemoteAppHost` returns them for apps this frontend spawned
    /// (but `None` for apps it learned about via the on-connect Roster).
    fn launch_cmd(&self, _id: AppId) -> Option<(String, Vec<String>)> { None }

    /// The app's own OSC 0/2 window title, if it set one (default none).
    fn title(&self, id: AppId) -> Option<String> { let _ = id; None }

    /// The app's visible text cursor `(col, row)`, if any (default none).
    fn cursor(&self, id: AppId) -> Option<(u16, u16)> { let _ = id; None }

    /// The app's current terminal mouse mode (default = no mouse).
    fn mouse_mode(&self, id: AppId) -> crate::mouse::AppMouse { let _ = id; crate::mouse::AppMouse::default() }

    /// The app enabled bracketed paste (DECSET 2004). Default false, so
    /// hosts/fakes without the mode get plain text.
    fn bracketed_paste(&self, id: AppId) -> bool { let _ = id; false }

    /// Lines the app's view is scrolled back into history (0 = live, the
    /// default for hosts/fakes without scrollback).
    fn scroll_offset(&self, id: AppId) -> u32 { let _ = id; 0 }

    /// A number that rises whenever anything this host reports may have changed
    /// (a new screen, title, bell, exit). `None`: the host does not count, so
    /// the caller must assume a change every time it looks.
    fn change_count(&self) -> Option<u64> { None }

    /// Ask for a full picture of each app of which one was lost. Default no-op.
    fn ask_for_lost_pictures(&mut self) {}

    /// Wake these threads after every change that `change_count` counts, and
    /// when the connection is lost. Default no-op: a host that does not count.
    fn wake_on_change(&mut self, wakers: &crate::apphost::wake::Wakers) { let _ = wakers; }

    /// Stop the underlying app host process, if any (default no-op for the
    /// in-process host). The frontend calls this on full shutdown.
    fn shutdown_host(&mut self) {}

    /// Test hook: inject a placement + image into the app's graphics state.
    /// Default no-op; `LocalAppHost` overrides it. Used only by integration tests.
    #[doc(hidden)]
    fn inject_test_image(&self, _id: AppId, _png: &[u8]) {}
}
