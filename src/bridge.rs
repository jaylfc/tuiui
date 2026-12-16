//! `tuiui bridge` — stdio transport for the taOS gateway.
//!
//! Two modes:
//! - `tuiui bridge --app <app> [--read-only]` speaks the apphost wire protocol
//!   (`HostReq` in, `HostEvt` out) scoped to one granted app through a pure
//!   filter, with drop-to-latest frames so a slow stdout never stalls the app
//!   or other watchers.
//! - `tuiui bridge --desktop` speaks the daemon client protocol
//!   (`ClientMsg` in, `FrameMsg` out) and takes over the desktop (the 12-06
//!   hand-off), starting the stack if missing.
//!
//! In both modes stdout carries only protocol bytes; every diagnostic goes to
//! stderr; stdin EOF detaches without stopping the daemon or apphost; each
//! input line is capped at the existing [`MAX_HOST_LINE`] /
//! [`MAX_CLIENT_LINE`] limits.

use crate::apphost::proto::{self, HostEvt, HostReq};
use crate::protocol::{apphost_socket_path, socket_path, MAX_CLIENT_LINE, MAX_EVENT_LINE, MAX_HOST_LINE, read_line_capped};
use crate::pslist::app_names;
use crate::session::ClientMsg;
use crate::target::resolve_app;
use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Parsed `tuiui bridge` arguments.
enum Mode {
    /// Apphost protocol, scoped to one app.
    App { app: u64, read_only: bool },
    /// Daemon client protocol, takes over the desktop.
    Desktop,
}

/// `tuiui bridge --app <app> [--read-only] | --desktop`.
pub fn run(args: &[String]) -> io::Result<()> {
    let mut app: Option<String> = None;
    let mut read_only = false;
    let mut desktop = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--desktop" => desktop = true,
            "--app" => {
                i += 1;
                app = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| io::Error::other("tuiui bridge: --app wants an app id or name"))?,
                );
            }
            "--read-only" => read_only = true,
            f => {
                eprintln!(
                    "tuiui bridge: unknown argument '{f}'\n\
                     usage: tuiui bridge --app <app> [--read-only] | tuiui bridge --desktop"
                );
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let mode = if desktop {
        if app.is_some() {
            eprintln!("tuiui bridge: --desktop does not take --app");
            std::process::exit(2);
        }
        Mode::Desktop
    } else {
        let target = app.ok_or_else(|| {
            io::Error::other("tuiui bridge: --app <app> is required (or use --desktop)")
        })?;
        let app = resolve_app_target(&target)?;
        Mode::App { app, read_only }
    };
    match mode {
        Mode::App { app, read_only } => run_app(app, read_only),
        Mode::Desktop => run_desktop(),
    }
}

/// Resolve a `--app` target: a bare number is an app id, otherwise resolve by
/// name against the apphost roster (mirroring `tuiui view`).
fn resolve_app_target(target: &str) -> io::Result<u64> {
    if let Ok(id) = target.parse::<u64>() {
        return Ok(id);
    }
    let path = apphost_socket_path();
    let stream = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(_) => return Err(io::Error::other("no apphost running (start it with `tuiui`)")),
    };
    let mut writer = stream.try_clone()?;
    let mut r = std::io::BufReader::new(stream);
    let first = match proto::recv::<HostEvt, _>(&mut r) {
        Ok(Some(evt)) => evt,
        Ok(None) => return Err(io::Error::other("apphost closed before its roster")),
        Err(e) => return Err(e),
    };
    match first {
        HostEvt::Roster { .. } => {}
        _ => return Err(io::Error::other("apphost did not send a roster first")),
    }
    proto::send(&mut writer, &HostReq::ListApps).map_err(|e| io::Error::other(e.to_string()))?;
    let mut apphost_error: Option<String> = None;
    for _ in 0..64 {
        match proto::recv::<HostEvt, _>(&mut r) {
            Ok(Some(HostEvt::AppList { apps })) => {
                return resolve_app(target, &app_names(&apps)).map_err(|e| {
                    io::Error::other(format!("tuiui bridge: {e}"))
                });
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(e) => {
                apphost_error = Some(e.to_string());
                break;
            }
        }
    }
    if let Some(e) = apphost_error {
        return Err(io::Error::other(format!(
            "tuiui bridge: apphost error while resolving {target}: {e}"
        )));
    }
    Err(io::Error::other(format!("no app named {target} (see `tuiui ps`)")))
}

/// Filter one apphost request (`HostReq`) for the single granted app.
///
/// `Watch` is always rewritten to just the granted app. `ReadText` for the
/// granted app passes in both modes; `Input` and `Resize` pass only in
/// interactive mode. Requests for any other app, and `Spawn`/`Kill`/
/// `Respawn`/`SetMeta`/`Shutdown`, are always dropped. `None` means drop the
/// line; unparseable lines are dropped by the caller before this runs.
pub fn filter_host_req(req: HostReq, app: u64, read_only: bool) -> Option<HostReq> {
    match req {
        HostReq::Watch { .. } => Some(HostReq::Watch { apps: vec![app] }),
        HostReq::ReadText { app: a, .. } if a == app => Some(req),
        HostReq::Input { app: a, .. } if a == app && !read_only => Some(req),
        HostReq::Resize { app: a, .. } if a == app && !read_only => Some(req),
        _ => None,
    }
}

/// Scope one apphost event (`HostEvt`) to the granted app: events about other
/// apps never reach stdout. `AppList` and `Roster` are filtered to the
/// granted app's row(s); `proto` is preserved.
pub fn filter_host_evt(evt: HostEvt, app: u64) -> Option<HostEvt> {
    match evt {
        HostEvt::Frame { app: a, .. } if a == app => Some(evt),
        HostEvt::Gone { app: a } if a == app => Some(evt),
        HostEvt::Spawned { app: a, .. } if a == app => Some(evt),
        HostEvt::Respawned { app: a, .. } if a == app => Some(evt),
        HostEvt::Text { app: a, .. } if a == app => Some(evt),
        HostEvt::AppList { mut apps } => {
            apps.retain(|entry| entry.app == app);
            Some(HostEvt::AppList { apps })
        }
        HostEvt::Roster { mut apps, proto } => {
            apps.retain(|entry| entry.app == app);
            Some(HostEvt::Roster { apps, proto })
        }
        _ => None,
    }
}

/// One app's outgoing events: the newest pending `Frame` replaces older ones
/// (drop-to-latest, so a slow stdout never back-pressures the apphost), while
/// every other event (`Gone`, replies) is kept in arrival order and never
/// dropped or reordered against its peers.
#[derive(Default)]
struct AppQueue {
    frame: Option<HostEvt>,
    other: VecDeque<HostEvt>,
}

impl AppQueue {
    /// Push an event already scoped to this app. A `Frame` replaces any older
    /// pending frame; anything else is appended.
    fn push(&mut self, evt: HostEvt) {
        if matches!(evt, HostEvt::Frame { .. }) {
            self.frame = Some(evt);
        } else {
            self.other.push_back(evt);
        }
    }

    /// Take everything pending: the latest frame first (if any), then the
    /// other events in order. Empty after this.
    fn drain(&mut self) -> Vec<HostEvt> {
        let mut out = Vec::new();
        if let Some(f) = self.frame.take() {
            out.push(f);
        }
        out.extend(self.other.drain(..));
        out
    }

    fn is_empty(&self) -> bool {
        self.frame.is_none() && self.other.is_empty()
    }
}

/// Per-app drop-to-latest queues. Only the granted app's events are pushed,
/// but the structure mirrors one queue per app so a slow stdout can never let
/// an older frame overtake a newer one, and `Gone`/replies queue in order.
#[derive(Default)]
struct AppQueues {
    queues: HashMap<u64, AppQueue>,
}

impl AppQueues {
    fn push(&mut self, app: u64, evt: HostEvt) {
        self.queues.entry(app).or_default().push(evt);
    }

    /// Drain every app's queue: each app contributes its latest frame first,
    /// then its other events in order. Apps are drained in id order for
    /// deterministic output.
    fn drain_all(&mut self) -> Vec<HostEvt> {
        let mut apps: Vec<u64> = self.queues.keys().copied().collect();
        apps.sort_unstable();
        let mut out = Vec::new();
        for app in apps {
            let q = self.queues.get_mut(&app).expect("app just inserted");
            out.extend(q.drain());
            if q.is_empty() {
                self.queues.remove(&app);
            }
        }
        out
    }
}

/// Write one protocol line to `out`, tolerating a closed pipe (carrier gone).
/// Returns `Ok(false)` when the pipe closed, meaning the writer should stop.
fn write_proto_line(out: &mut dyn Write, bytes: &[u8]) -> io::Result<bool> {
    match out.write_all(bytes) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e),
    }
}

/// `tuiui bridge --app <app> [--read-only]`: stream the granted app's apphost
/// events to stdout, and forward filtered stdin requests to the apphost.
fn run_app(app: u64, read_only: bool) -> io::Result<()> {
    let path = apphost_socket_path();
    let stream = match UnixStream::connect(&path) {
        Ok(s) => s,
        Err(_) => {
            eprintln!("tuiui bridge: no apphost running (start it with `tuiui`)");
            std::process::exit(1);
        }
    };
    let mut writer = stream.try_clone()?;
    let mut r = std::io::BufReader::new(stream);

    // The apphost announces the roster on every connection. Scope it to the
    // granted app and emit it first, so the client learns the app + proto.
    let first = match proto::recv::<HostEvt, _>(&mut r) {
        Ok(Some(evt)) => evt,
        Ok(None) => {
            eprintln!("tuiui bridge: apphost closed before its roster");
            std::process::exit(1);
        }
        Err(e) => return Err(e),
    };
    if let Some(scoped) = filter_host_evt(first, app) {
        let mut buf = serde_json::to_vec(&scoped).map_err(io::Error::other)?;
        buf.push(b'\n');
        let _ = write_proto_line(&mut std::io::stdout().lock(), &buf);
        let _ = std::io::stdout().lock().flush();
    }

    // Subscribe to the granted app's frames only.
    proto::send(&mut writer, &HostReq::Watch { apps: vec![app] }).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("tuiui bridge: could not subscribe to app {app}: {e}"),
        )
    })?;

    let queue: Arc<Mutex<AppQueues>> = Arc::new(Mutex::new(AppQueues::default()));
    let (tx, rx) = mpsc::channel::<()>();

    // Reader thread: apphost events -> scoped into the drop-to-latest queue.
    let qr = queue.clone();
    let txr = tx.clone();
    let reader = thread::spawn(move || {
        let mut r = r;
        while let Ok(Some(evt)) = proto::recv::<HostEvt, _>(&mut r) {
            if let Some(scoped) = filter_host_evt(evt, app) {
                qr.lock().unwrap().push(app, scoped);
                let _ = txr.send(());
            }
        }
        drop(txr);
    });

    // Writer thread: drop-to-latest queue -> stdout (protocol bytes only).
    let qw = queue.clone();
    let writer_thread = thread::spawn(move || -> io::Result<()> {
        let out = std::io::stdout();
        let mut out = std::io::BufWriter::new(out.lock());
        for () in rx {
            let batch = qw.lock().unwrap().drain_all();
            if batch.is_empty() {
                continue;
            }
            let mut alive = true;
            for evt in &batch {
                let mut buf = serde_json::to_vec(evt).map_err(io::Error::other)?;
                buf.push(b'\n');
                match write_proto_line(&mut out, &buf) {
                    Ok(true) => {}
                    Ok(false) => { alive = false; break; } // closed pipe
                    Err(e) => return Err(e),
                }
            }
            let _ = out.flush();
            if !alive {
                break;
            }
        }
        // Sender gone: drain any leftovers and exit.
        let batch = qw.lock().unwrap().drain_all();
        if !batch.is_empty() {
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            for evt in &batch {
                let mut buf = serde_json::to_vec(evt).map_err(io::Error::other)?;
                buf.push(b'\n');
                let _ = write_proto_line(&mut out, &buf);
            }
            let _ = out.flush();
        }
        Ok(())
    });

    // Stdin thread: stdin requests -> filtered -> apphost. EOF detaches.
    let stdin_thread = thread::spawn(move || {
        let mut stdin = std::io::BufReader::new(std::io::stdin());
        let mut line = Vec::new();
        loop {
            line.clear();
            match read_line_capped(&mut stdin, &mut line, MAX_HOST_LINE) {
                Ok(0) => break, // stdin EOF: detach
                Ok(_) => {
                    let trimmed = line.trim_ascii();
                    if trimmed.is_empty() {
                        continue;
                    }
                    // Unparseable lines are dropped.
                    if let Some(filtered) = serde_json::from_slice::<HostReq>(trimmed)
                        .ok()
                        .and_then(|req| filter_host_req(req, app, read_only))
                    {
                        let _ = proto::send(&mut writer, &filtered);
                    }
                }
                Err(_) => break,
            }
        }
        // Detach: close our write side so the reader sees EOF and the bridge
        // shuts down. The apphost and the app keep running.
        let _ = writer.shutdown(Shutdown::Write);
    });

    // Drop the original sender so the writer's rx ends once the reader drops
    // its clone (txr) on apphost EOF. Without this the writer blocks forever
    // on `for () in rx` and `writer_thread.join()` never returns after stdin EOF.
    drop(tx);
    let _ = stdin_thread.join();
    let _ = reader.join();
    let _ = writer_thread.join();
    Ok(())
}

/// `tuiui bridge --desktop`: pipe the daemon client protocol to the main
/// daemon socket, taking over the desktop. Starts the stack if missing.
fn run_desktop() -> io::Result<()> {
    if crate::daemonctl::attach_status().is_none() {
        crate::daemonctl::spawn_daemon()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if UnixStream::connect(socket_path()).is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                eprintln!("tuiui bridge --desktop: daemon did not become ready");
                std::process::exit(1);
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    // Take over the desktop from any attached client (the 12-06 hand-off;
    // this is the purpose of `bridge --desktop`, so no flag is needed).
    if crate::daemonctl::attach_status() == Some(true) {
        let _ = crate::daemonctl::send_control(&ClientMsg::DetachClient);
        for _ in 0..100 {
            if crate::daemonctl::attach_status() != Some(true) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    let stream = UnixStream::connect(socket_path()).map_err(|e| {
        io::Error::new(e.kind(), format!("tuiui bridge: could not attach to the daemon: {e}"))
    })?;
    let mut writer = stream.try_clone()?;
    let r = std::io::BufReader::new(stream);

    // Reader thread: daemon frames -> stdout (protocol bytes only).
    let reader = thread::spawn(move || {
        let mut r = r;
        let mut line = Vec::new();
        loop {
            line.clear();
            match read_line_capped(&mut r, &mut line, MAX_EVENT_LINE) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim_ascii();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let mut out = std::io::stdout().lock();
                    let ok = match out.write_all(trimmed) {
                        Ok(()) => match out.write_all(b"\n") {
                            Ok(()) => true,
                            Err(e) => e.kind() == ErrorKind::BrokenPipe,
                        },
                        Err(e) => e.kind() == ErrorKind::BrokenPipe,
                    };
                    let _ = out.flush();
                    if !ok {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Stdin thread: stdin ClientMsg -> daemon. EOF detaches.
    let stdin_thread = thread::spawn(move || {
        let mut stdin = std::io::BufReader::new(std::io::stdin());
        let mut line = Vec::new();
        loop {
            line.clear();
            match read_line_capped(&mut stdin, &mut line, MAX_CLIENT_LINE) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim_ascii();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(msg) = serde_json::from_slice::<ClientMsg>(trimmed) {
                        let _ = proto::send(&mut writer, &msg);
                    }
                }
                Err(_) => break,
            }
        }
        let _ = writer.shutdown(Shutdown::Write);
    });

    let _ = reader.join();
    let _ = stdin_thread.join();
    Ok(())
}

// `serde_json::from_slice` is used inline above; this helper does not exist,
// kept for clarity only. (The deserialize call is inline.)

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apphost::proto::HostEvt;

    fn evt_frame(app: u64, ch: char) -> HostEvt {
        let mut grid = crate::buffer::CellBuffer::new(2, 1);
        grid.set(0, 0, crate::cell::Cell { ch, ..Default::default() });
        HostEvt::Frame {
            app,
            grid,
            placements: vec![],
            images: vec![],
            alive: true,
            mouse: Default::default(),
            bells: 0,
            clip: None,
            title: None,
            cursor: None,
            bracketed_paste: false,
        }
    }

    fn evt_gone(app: u64) -> HostEvt {
        HostEvt::Gone { app }
    }

    // ── filter_host_req ───────────────────────────────────────────────

    #[test]
    fn filter_rewrites_watch_to_granted_app() {
        let req = HostReq::Watch { apps: vec![1, 2, 3] };
        assert_eq!(
            filter_host_req(req, 7, false),
            Some(HostReq::Watch { apps: vec![7] })
        );
        assert_eq!(
            filter_host_req(HostReq::Watch { apps: vec![] }, 7, true),
            Some(HostReq::Watch { apps: vec![7] })
        );
    }

    #[test]
    fn filter_passes_read_text_for_granted_app_in_both_modes() {
        let req = HostReq::ReadText { req_id: 1, app: 7, from: 0, count: 10 };
        assert_eq!(filter_host_req(req.clone(), 7, false), Some(HostReq::ReadText { req_id: 1, app: 7, from: 0, count: 10 }));
        assert_eq!(filter_host_req(req, 7, true), Some(HostReq::ReadText { req_id: 1, app: 7, from: 0, count: 10 }));
    }

    #[test]
    fn filter_drops_read_text_for_other_app() {
        assert_eq!(
            filter_host_req(HostReq::ReadText { req_id: 1, app: 9, from: 0, count: 10 }, 7, false),
            None
        );
        assert_eq!(
            filter_host_req(HostReq::ReadText { req_id: 1, app: 9, from: 0, count: 10 }, 7, true),
            None
        );
    }

    #[test]
    fn filter_passes_input_resize_for_granted_app_only_interactive() {
        let input = HostReq::Input { app: 7, bytes: b"hi".to_vec() };
        let resize = HostReq::Resize { app: 7, cols: 100, rows: 40 };
        assert_eq!(filter_host_req(input.clone(), 7, false), Some(HostReq::Input { app: 7, bytes: b"hi".to_vec() }));
        assert_eq!(filter_host_req(resize.clone(), 7, false), Some(HostReq::Resize { app: 7, cols: 100, rows: 40 }));
        assert_eq!(filter_host_req(input, 7, true), None);
        assert_eq!(filter_host_req(resize, 7, true), None);
    }

    #[test]
    fn filter_drops_input_resize_for_other_app() {
        assert_eq!(
            filter_host_req(HostReq::Input { app: 9, bytes: vec![1] }, 7, false),
            None
        );
        assert_eq!(
            filter_host_req(HostReq::Resize { app: 9, cols: 10, rows: 10 }, 7, false),
            None
        );
    }

    #[test]
    fn filter_drops_destructive_requests_in_both_modes() {
        let destructive = vec![
            HostReq::Spawn { req_id: 1, cmd: "sh".into(), args: vec![], cwd: None, cols: 80, rows: 24 },
            HostReq::Kill { app: 7 },
            HostReq::Respawn { req_id: 2, app: 7, cmd: None, args: None, cwd: None },
            HostReq::SetMeta { app: 7, meta: vec![] },
            HostReq::Shutdown,
        ];
        for req in destructive {
            assert_eq!(
                filter_host_req(req.clone(), 7, false),
                None,
                "{req:?} must drop interactive"
            );
            assert_eq!(
                filter_host_req(req.clone(), 7, true),
                None,
                "{req:?} must drop read-only"
            );
        }
    }

    #[test]
    fn filter_drops_scroll_and_list_apps() {
        assert_eq!(
            filter_host_req(HostReq::Scroll { app: 7, lines: 3 }, 7, false),
            None
        );
        assert_eq!(filter_host_req(HostReq::ListApps, 7, false), None);
    }

    // ── filter_host_evt ───────────────────────────────────────────────

    #[test]
    fn event_scope_passes_granted_app_frames_and_gone() {
        assert!(matches!(filter_host_evt(evt_frame(7, '7'), 7), Some(HostEvt::Frame { app, .. }) if app == 7));
        assert!(matches!(filter_host_evt(evt_gone(7), 7), Some(HostEvt::Gone { app }) if app == 7));
    }

    #[test]
    fn event_scope_drops_other_app_frames_and_gone() {
        assert_eq!(filter_host_evt(evt_frame(9, '9'), 7), None);
        assert_eq!(filter_host_evt(evt_gone(9), 7), None);
    }

    #[test]
    fn event_scope_filters_applist_and_roster_rows() {
        let list = HostEvt::AppList { apps: vec![
            crate::apphost::AppListEntry { app: 7, cmd: "a".into(), args: vec![], pid: None, cols: 80, rows: 24, age_secs: 1, alive: true, meta: vec![], title: None, cwd: None },
            crate::apphost::AppListEntry { app: 9, cmd: "b".into(), args: vec![], pid: None, cols: 80, rows: 24, age_secs: 1, alive: true, meta: vec![], title: None, cwd: None },
        ]};
        match filter_host_evt(list, 7) {
            Some(HostEvt::AppList { apps }) => assert_eq!(apps.len(), 1, "other app's row must be dropped"),
            other => panic!("expected filtered AppList, got {other:?}"),
        }
        let roster = HostEvt::Roster { apps: vec![
            crate::apphost::proto::RosterEntry { app: 7, meta: vec![], pid: None },
            crate::apphost::proto::RosterEntry { app: 9, meta: vec![], pid: None },
        ], proto: 7};
        match filter_host_evt(roster, 7) {
            Some(HostEvt::Roster { apps, proto }) => {
                assert_eq!(apps.len(), 1);
                assert_eq!(proto, 7);
            }
            other => panic!("expected filtered Roster, got {other:?}"),
        }
    }

    // ── drop-to-latest queue ──────────────────────────────────────────

    #[test]
    fn queue_keeps_newest_frame_and_orders_other_events() {
        // The card's literal scenario: push F1, F2, F3 for app 1 plus an
        // Exited event while the writer is blocked (no drain in between),
        // then drain: only F3 and the Exited event come out, in that order.
        let mut q = AppQueues::default();
        q.push(1, evt_frame(1, '1')); // F1
        q.push(1, evt_frame(1, '2')); // F2 (replaces F1)
        q.push(1, evt_frame(1, '3')); // F3 (replaces F2)
        q.push(1, evt_gone(1));       // Exited (queued in order, after the frames)
        let out = q.drain_all();
        assert_eq!(out.len(), 2, "only the newest frame and the Exited event");
        // The drained frame must be F3 (the newest), identifiable by its cell.
        match &out[0] {
            HostEvt::Frame { app, grid, .. } => {
                assert_eq!(*app, 1);
                assert_eq!(grid.get(0, 0).map(|c| c.ch), Some('3'));
            }
            other => panic!("expected F3 frame, got {other:?}"),
        }
        assert!(matches!(out[1], HostEvt::Gone { app: 1 }));
        // Drain again: nothing left.
        assert!(q.drain_all().is_empty());
    }

    #[test]
    fn queue_drains_other_events_in_order_across_frames() {
        let mut q = AppQueues::default();
        q.push(1, evt_gone(1));
        q.push(1, evt_frame(1, '1'));
        q.push(1, evt_gone(1));
        let out = q.drain_all();
        assert_eq!(out.len(), 3);
        assert!(matches!(out[0], HostEvt::Frame { .. })); // latest frame first
        assert!(matches!(out[1], HostEvt::Gone { .. }));
        assert!(matches!(out[2], HostEvt::Gone { .. }));
    }
}
