//! `tuiui bridge --app <app> [--read-only]`: a stdio pipe to the apphost,
//! scoped to one app, for a carrier that has already decided who is on the
//! other end. It speaks the apphost wire protocol: `HostReq` lines on stdin,
//! `HostEvt` lines on stdout, diagnostics on stderr only.
//!
//! **The far end of stdin is untrusted and this process is the boundary.**
//! Both directions go through a filter that is default deny: each `match`
//! names every variant, so a new one does not compile until someone decides.
//! `viewer::ViewSink` is not reused: the bridge also rewrites `Watch`, lets
//! `ListApps` through and filters replies.
//!
//! The bridge never waits for stdout while reading the apphost. Frames are
//! drop-to-latest (see [`Outbox`]), so a slow link only slows itself.

use crate::apphost::proto::{recv, send, HostEvt, HostReq, ImgBlob, INPUT_REPLY_PROTO, MAX_READ_LINES};
use crate::protocol::{read_line_capped, MAX_HOST_LINE};
use crate::target::{resolve_app, AppRef, TargetError};
use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Largest grid a remote `Resize` may ask for: more than a full 4K screen
/// shows. The process that resizes also hosts every other app and copies the
/// grid many times a second: one of 1000x500 made typing in the others take
/// seconds.
const MAX_COLS: i32 = 500;
const MAX_ROWS: i32 = 200;
const MAX_CELLS: i32 = 50_000;
/// Longest `Input`: a full paste with its markers.
const MAX_INPUT_BYTES: usize = crate::paste::MAX_PASTE_BYTES + 12;
/// Largest scroll step either way (the emulator keeps 10k lines).
const MAX_SCROLL: i32 = 10_000;
/// Most non-frame events (and unanswered requests) before stdin is left unread.
const MAX_WAITING: usize = 64;
/// What a `ListApps` counts for: it looks at every app.
const LIST_WEIGHT: usize = 8;
/// After a check the bridge sends nothing for this many times as long as the
/// answer took, so that the other apps get most of the apphost's time.
const REST_FACTOR: u32 = 4;
/// Longest such rest.
const MAX_REST: Duration = Duration::from_secs(3);
/// Most base64 image bytes carried over from replaced frames.
const MAX_CARRIED_IMAGE_BYTES: usize = 64 << 20;
/// How long the apphost has to answer while attaching.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long stdout has to take what is queued once the app or apphost is gone.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Parsed `tuiui bridge` arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeOpts {
    /// The granted app: an id, or its exact launch name. Never a title or a
    /// prefix, which other commands accept: see [`granted_app`].
    pub app: String,
    pub read_only: bool,
}

const USAGE: &str = "usage: tuiui bridge --app <app> [--read-only]   (ids and names: `tuiui ps`)";

/// Parse `tuiui bridge --app <app> [--read-only]`.
pub fn parse_args(args: &[String]) -> Result<BridgeOpts, String> {
    let mut app = None;
    let mut read_only = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--app" if app.is_none() => match it.next() {
                Some(v) if !v.is_empty() && !v.starts_with('-') => app = Some(v.clone()),
                _ => return Err(format!("--app needs a value\n{USAGE}")),
            },
            "--read-only" => read_only = true,
            other => return Err(format!("unknown option '{other}'\n{USAGE}")),
        }
    }
    app.map(|app| BridgeOpts { app, read_only }).ok_or_else(|| USAGE.to_string())
}

/// The app a target grants. Whoever starts the bridge again after a lost link
/// must not reach another app because the granted one is down, so only an id or
/// the exact launch name counts. Several running apps with that name are
/// ambiguous: the current name, which an app can set itself, decides nothing.
fn granted_app(target: &str, mut apps: Vec<AppRef>) -> Result<u64, TargetError> {
    apps.retain(|a| a.launch_name == target);
    for a in &mut apps {
        a.name.clone_from(&a.launch_name);
    }
    resolve_app(target, &apps)
}

/// What a remote request becomes on the apphost socket: `None` = dropped.
fn filter_request(mut req: HostReq, app: u64, read_only: bool) -> Option<HostReq> {
    let control = |target: u64| target == app && !read_only;
    let keep = match &mut req {
        // Whatever it asked to watch, it watches the granted app.
        HostReq::Watch { apps } => {
            *apps = vec![app];
            true
        }
        // The reply is cut to the granted app.
        HostReq::ListApps => true,
        HostReq::ReadText { app: a, .. } => *a == app,
        HostReq::Input { app: a, bytes, .. } => control(*a) && bytes.len() <= MAX_INPUT_BYTES,
        HostReq::Resize { app: a, cols, rows } => {
            control(*a)
                && (2..=MAX_COLS).contains(cols)
                && (1..=MAX_ROWS).contains(rows)
                && *cols * *rows <= MAX_CELLS
        }
        // Scrolling moves the view everyone shares, so it is control.
        HostReq::Scroll { app: a, lines } => {
            *lines = (*lines).clamp(-MAX_SCROLL, MAX_SCROLL);
            control(*a)
        }
        HostReq::Spawn { .. }
        | HostReq::Kill { .. }
        | HostReq::Respawn { .. }
        | HostReq::SetMeta { .. }
        | HostReq::ReplaceIfIdle { .. }
        | HostReq::Shutdown => false,
    };
    keep.then_some(req)
}

/// What an apphost event becomes on stdout: `None` = not about the granted app.
fn filter_event(mut evt: HostEvt, app: u64) -> Option<HostEvt> {
    let keep = match &mut evt {
        HostEvt::Frame { app: a, .. }
        | HostEvt::Gone { app: a, .. }
        | HostEvt::Text { app: a, .. }
        | HostEvt::InputDone { app: a, .. }
        | HostEvt::Respawned { app: a, .. } => *a == app,
        HostEvt::Roster { apps, .. } => {
            apps.retain(|e| e.app == app);
            true
        }
        HostEvt::AppList { apps } => {
            apps.retain(|e| e.app == app);
            true
        }
        // Replies to `Spawn` and `ReplaceIfIdle`, which are never forwarded.
        HostEvt::Spawned { .. } | HostEvt::SpawnFailed { .. } | HostEvt::ReplaceResult { .. } => false,
    };
    keep.then_some(evt)
}

/// Events waiting for stdout. Only the newest `Frame` of an app is kept, and
/// it takes its place at the END, so it stays in order with `Respawned` and
/// `Gone`. Only the newest `InputDone` nobody asked for (`req_id` 0) is kept
/// too, or input to an app that is not reading would queue any number of them.
/// Everything else queues in order.
#[derive(Default)]
struct Outbox {
    events: VecDeque<HostEvt>,
    /// Forwarded requests whose reply has not left the queue yet.
    owed: usize,
}

impl Outbox {
    fn push(&mut self, mut evt: HostEvt) {
        if let HostEvt::Frame { app: new, .. } = &evt {
            let same = |e: &HostEvt| matches!(e, HostEvt::Frame { app, .. } if app == new);
            if let Some(old) = self.events.iter().position(same).and_then(|i| self.events.remove(i)) {
                carry(old, &mut evt);
            }
        }
        if unasked(&evt) {
            self.events.retain(|e| !unasked(e));
        }
        self.events.push_back(evt);
    }

    fn pop(&mut self) -> Option<HostEvt> {
        let evt = self.events.pop_front()?;
        let input = matches!(evt, HostEvt::InputDone { .. }) && !unasked(&evt);
        if input || matches!(evt, HostEvt::Text { .. } | HostEvt::AppList { .. }) {
            self.owed = self.owed.saturating_sub(1);
        }
        Some(evt)
    }

    /// Note a forwarded request that will be answered.
    fn expect_reply(&mut self) {
        self.owed += 1;
    }

    /// Whether stdin should be left unread. Unanswered requests count, or a
    /// burst of them would queue any number of replies before the first one.
    fn is_full(&self) -> bool {
        let others = self.events.iter().filter(|e| !matches!(e, HostEvt::Frame { .. })).count();
        self.owed > MAX_WAITING || others > MAX_WAITING
    }
}

/// An `InputDone` for an `Input` without a `req_id`: a notice, not a reply.
fn unasked(evt: &HostEvt) -> bool {
    matches!(evt, HostEvt::InputDone { req_id: 0, .. })
}

/// Move into `new` what a `Frame` carries only once, from the unwritten `old`
/// one it replaces: image blobs (the apphost sends each id once per
/// connection), the bell count and the clipboard store. Every other field is
/// the app's whole current state.
///
/// An image the new frame does not place is still carried: it can be placed
/// again later (the app re-places it, or the view scrolls back to live) and
/// will not be sent again. Only over [`MAX_CARRIED_IMAGE_BYTES`] are blobs
/// dropped, unplaced ones first, oldest first.
fn carry(old: HostEvt, new: &mut HostEvt) {
    let (
        HostEvt::Frame { images: old_images, bells: old_bells, clip: old_clip, .. },
        HostEvt::Frame { images, placements, bells, clip, .. },
    ) = (old, new)
    else {
        return;
    };
    *bells = bells.saturating_add(old_bells);
    *clip = clip.take().or(old_clip);
    let mut carried: Vec<ImgBlob> = old_images
        .into_iter()
        .filter(|o| !images.iter().any(|n| n.image_id == o.image_id))
        .collect();
    let mut total: usize = carried.iter().map(|b| b.png_b64.len()).sum();
    for placed in [false, true] {
        carried.retain(|b| {
            let evict = total > MAX_CARRIED_IMAGE_BYTES
                && placements.iter().any(|p| p.image_id == b.image_id) == placed;
            if evict {
                total -= b.png_b64.len();
            }
            !evict
        });
    }
    carried.append(images);
    *images = carried;
}

/// The size to put back on detach: `original`, the one seen before the remote
/// resized, or `None` to leave the app as it is. It is left alone when the
/// remote changed nothing, and when the newest frame has a size the remote
/// never asked for (someone else changed it). A newest frame that still shows
/// `original` may lag behind the remote's last `Resize`, so `original` is sent
/// then as well. Best effort: a resize by someone else that no frame has shown
/// yet is overwritten.
fn restore_size(original: (i32, i32), asked: &HashSet<(i32, i32)>, newest: (i32, i32)) -> Option<(i32, i32)> {
    let changed = asked.iter().any(|a| *a != original);
    (changed && (newest == original || asked.contains(&newest))).then_some(original)
}

/// How long to leave the apphost alone after a check that took `took`.
fn rest_after(took: Duration) -> Duration {
    took.saturating_mul(REST_FACTOR).min(MAX_REST)
}

/// What the threads share.
#[derive(Default)]
struct State {
    outbox: Outbox,
    /// Grid size in the last frame before the remote asked for one, and in the
    /// newest frame.
    original: Option<(i32, i32)>,
    newest: (i32, i32),
    /// Every size the remote asked for; [`filter_request`] bounds how many
    /// there can be.
    asked: HashSet<(i32, i32)>,
    /// Weight of the requests since the last check. See
    /// [`State::forward`].
    unchecked: usize,
    /// For each `ListApps` the apphost still has to answer: is it a check?
    lists: VecDeque<bool>,
    /// When the newest check was noted. One at a time: stdin is unread until
    /// it is answered.
    checked: Option<Instant>,
    /// Stdin is left unread until then.
    rest_until: Option<Instant>,
    /// Nothing more will be queued (the app or the apphost is gone).
    closed: bool,
}

impl State {
    /// Queue an apphost event, filtered.
    fn admit(&mut self, evt: HostEvt, app: u64) {
        if self.closed {
            return;
        }
        let Some(evt) = filter_event(evt, app) else { return };
        // Answers come in the order of the requests; the remote sees only its own.
        if matches!(evt, HostEvt::AppList { .. }) && self.lists.pop_front() == Some(true) {
            let now = Instant::now();
            self.rest_until = self.checked.take().map(|t| now + rest_after(now - t));
            return;
        }
        match &evt {
            HostEvt::Frame { grid, .. } => {
                self.newest = (grid.width(), grid.height());
                if self.asked.is_empty() {
                    self.original = Some(self.newest);
                }
            }
            HostEvt::Gone { .. } => self.closed = true,
            _ => {}
        }
        self.outbox.push(evt);
    }

    /// Note a request about to be forwarded. `true`: a check must follow it.
    ///
    /// The apphost queues what a connection sends without a limit, and applies
    /// it under the lock every app shares. [`Outbox::is_full`] limits how many
    /// replies are owed, not how busy that keeps it. So the bridge now and then
    /// sends a `ListApps` of its own, the check, and leaves stdin unread until
    /// the answer shows that the apphost has caught up, and for a while after
    /// that ([`rest_after`]): one request at a time can still hold the lock
    /// nearly always. A `Resize` rebuilds the whole grid, so each one is checked.
    fn forward(&mut self, req: &HostReq) -> bool {
        self.unchecked += match req {
            HostReq::ListApps => {
                self.lists.push_back(false);
                self.outbox.expect_reply();
                LIST_WEIGHT
            }
            HostReq::ReadText { count, .. } => {
                self.outbox.expect_reply();
                // The longest one is checked at once, as a `Resize` is.
                1 + (*count).min(MAX_READ_LINES) as usize * MAX_WAITING / MAX_READ_LINES as usize
            }
            HostReq::Input { req_id, .. } if *req_id != 0 => {
                self.outbox.expect_reply();
                1
            }
            HostReq::Resize { cols, rows, .. } => {
                self.asked.insert((*cols, *rows));
                MAX_WAITING
            }
            _ => 1,
        };
        let check = self.unchecked >= MAX_WAITING;
        if check {
            self.unchecked = 0;
            self.lists.push_back(true);
            self.checked = Some(Instant::now());
        }
        check
    }

    /// Whether stdin should be left unread.
    fn is_full(&self) -> bool {
        self.outbox.is_full() || self.lists.contains(&true)
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, st: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed.wait(st).unwrap_or_else(|e| e.into_inner())
    }
}

/// Why the bridge is ending.
enum End {
    /// Stdin ended, stdout is closed, or a signal asked the bridge to stop.
    Detach,
    /// The app exited; `Gone` is queued.
    Gone,
    /// The apphost connection closed.
    Closed,
    /// Everything queued has been written.
    Drained,
}

/// The granted app, the apphost's protocol version, and the queue seeded with
/// the roster and everything up to the app's first frame.
struct Attached {
    app: u64,
    proto: u32,
    state: State,
}

/// Connect-time exchange: read the roster, resolve the target, `Watch` it.
/// `Err` is the exit code, with the reason already on stderr.
fn attach(
    opts: &BridgeOpts,
    r: &mut BufReader<UnixStream>,
    w: &mut UnixStream,
) -> std::io::Result<Result<Attached, i32>> {
    let deadline = Instant::now() + ATTACH_TIMEOUT;
    let busy = || {
        eprintln!("{}", crate::pslist::BUSY_HINT);
        Ok(Err(1))
    };
    let (proto, build, roster) = match recv::<HostEvt, _>(r) {
        Ok(Some(HostEvt::Roster { apps, proto, build })) => (proto, build, apps),
        Ok(_) => {
            eprintln!("tuiui bridge: unexpected first message from the apphost");
            return Ok(Err(1));
        }
        Err(_) => return busy(),
    };
    if proto < 3 {
        eprintln!(
            "tuiui bridge: the running app server speaks protocol v{proto}; the bridge needs v3+ \
             (restart the app server: this closes its apps)"
        );
        return Ok(Err(1));
    }
    // Without a queue per app, input to one that is not reading stalls every
    // app, and the far end is untrusted.
    if !opts.read_only && proto < INPUT_REPLY_PROTO {
        eprintln!(
            "tuiui bridge: the running app server speaks protocol v{proto}; typing through the bridge needs \
             v{INPUT_REPLY_PROTO}+ (--read-only works; or restart the app server: this closes its apps)"
        );
        return Ok(Err(1));
    }
    // The apphost streams every app until it reads our `Watch`, and never
    // resends an unchanged frame: keep what arrives before the app is known.
    let mut held = Vec::new();
    let app = match opts.app.parse::<u64>() {
        Ok(id) => id,
        Err(_) => {
            // The bridge's own request, so it is sent in read-only mode too.
            send(w, &HostReq::ListApps)?;
            let apps = loop {
                match recv::<HostEvt, _>(r) {
                    Ok(Some(HostEvt::AppList { apps })) => break apps,
                    Ok(Some(evt)) if Instant::now() < deadline => held.push(evt),
                    _ => return busy(),
                }
            };
            match granted_app(&opts.app, crate::pslist::app_targets(&apps)) {
                Ok(id) => id,
                Err(e) => {
                    eprintln!("{e}");
                    return Ok(Err(e.exit_code()));
                }
            }
        }
    };
    if !roster.iter().any(|e| e.app == app) {
        eprintln!("tuiui bridge: no app {app} (see `tuiui ps`)");
        return Ok(Err(1));
    }
    send(w, &HostReq::Watch { apps: vec![app] })?;
    let mut state = State::default();
    state.admit(HostEvt::Roster { apps: roster, proto, build }, app);
    for evt in held {
        state.admit(evt, app);
    }
    // Read up to the first frame before any remote request is: it gives the
    // size to restore.
    while state.original.is_none() && !state.closed {
        match recv::<HostEvt, _>(r) {
            Ok(Some(evt)) if Instant::now() < deadline => state.admit(evt, app),
            _ => return busy(),
        }
    }
    Ok(Ok(Attached { app, proto, state }))
}

/// Apphost to queue. Never waits for stdout.
fn read_apphost(mut r: BufReader<UnixStream>, shared: &Shared, app: u64, end: &mpsc::Sender<End>) {
    loop {
        let evt = recv::<HostEvt, _>(&mut r);
        let mut st = shared.lock();
        if st.closed {
            // `read_stdin` found the connection broken and has said so.
            return;
        }
        let why = match evt {
            Ok(Some(evt)) => {
                st.admit(evt, app);
                st.closed.then_some(End::Gone)
            }
            _ => {
                st.closed = true;
                Some(End::Closed)
            }
        };
        shared.changed.notify_all();
        if let Some(why) = why {
            // Sent under the lock, so it arrives before the writer's `Drained`.
            let _ = end.send(why);
            return;
        }
    }
}

/// Queue to stdout, one flushed line at a time.
fn write_stdout(shared: &Shared, end: &mpsc::Sender<End>) {
    let mut out = std::io::stdout();
    loop {
        let evt = {
            let mut st = shared.lock();
            loop {
                match st.outbox.pop() {
                    Some(evt) => break Some(evt),
                    None if st.closed => break None,
                    None => st = shared.wait(st),
                }
            }
        };
        shared.changed.notify_all();
        let Some(evt) = evt else {
            let _ = end.send(End::Drained);
            return;
        };
        if send(&mut out, &evt).and_then(|()| out.flush()).is_err() {
            let _ = end.send(End::Detach);
            return;
        }
    }
}

/// Stdin to apphost, filtered. `writer` is `None` once the bridge is detaching.
/// Nothing read here is ever logged.
fn read_stdin(
    input: impl BufRead,
    writer: &Mutex<Option<UnixStream>>,
    shared: &Shared,
    app: u64,
    proto: u32,
    read_only: bool,
    end: &mpsc::Sender<End>,
) {
    let mut input = input;
    let mut line = Vec::new();
    let mut logged_drop = false;
    loop {
        {
            let mut st = shared.lock();
            while !st.closed {
                if st.is_full() {
                    st = shared.wait(st);
                    continue;
                }
                let rest = st.rest_until.map_or(Duration::ZERO, |t| t.saturating_duration_since(Instant::now()));
                if rest.is_zero() {
                    break;
                }
                st = shared.changed.wait_timeout(st, rest).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        line.clear();
        match read_line_capped(&mut input, &mut line, MAX_HOST_LINE) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                if e.kind() == ErrorKind::InvalidData {
                    eprintln!("tuiui bridge: a request line is over {MAX_HOST_LINE} bytes; detaching");
                    crate::dbg_log("bridge: over-long request line");
                }
                break;
            }
        }
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        // Not `recv_capped`: it logs the parse error, which can quote the line.
        let req = serde_json::from_slice::<HostReq>(trimmed)
            .ok()
            .and_then(|req| filter_request(req, app, read_only))
            // An apphost before v4 never answers `ReadText`.
            .filter(|req| proto >= 4 || !matches!(req, HostReq::ReadText { .. }));
        let Some(req) = req else {
            if !logged_drop {
                logged_drop = true;
                crate::dbg_log(&format!("bridge: app {app}: dropping requests that are not allowed (logged once)"));
            }
            continue;
        };
        let check = shared.lock().forward(&req);
        let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
        let Some(w) = w.as_mut() else { return };
        let sent = send(w, &req).and_then(|()| if check { send(w, &HostReq::ListApps) } else { Ok(()) });
        // A failed write can leave half a line on the socket: it is unusable.
        if sent.is_err() {
            let mut st = shared.lock();
            if !std::mem::replace(&mut st.closed, true) {
                // Under the lock, as in `read_apphost`.
                let _ = end.send(End::Closed);
            }
            shared.changed.notify_all();
            return;
        }
    }
    let _ = end.send(End::Detach);
}

/// Make the signals that ask a process to stop end the bridge like a closed
/// stdin does, so the size is put back. Call it before other threads start:
/// they inherit the mask, and only the waiting thread gets the signal. A second
/// signal ends the process at once.
fn detach_on_signal(end: mpsc::Sender<End>) {
    // SAFETY: `set` is initialised by `sigemptyset` before any other use, and
    // the calls only read or write it and `got`.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            libc::sigaddset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };
    std::thread::spawn(move || {
        let wait = || {
            let mut got = 0;
            // SAFETY: as above.
            unsafe { libc::sigwait(&set, &mut got) == 0 }
        };
        if wait() {
            let _ = end.send(End::Detach);
        }
        if wait() {
            std::process::exit(1);
        }
    });
}

/// The result of setting a socket timeout, where a closed connection is no
/// error: macOS then answers EINVAL, Linux accepts it. Reads do not block any
/// more in that state, and what was sent before the close is still readable.
fn closed_is_ok(set: std::io::Result<()>) -> std::io::Result<()> {
    match set {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        other => other,
    }
}

/// Run the bridge. Returns the process exit code. The caller must exit with
/// it: threads may still be blocked on stdin or stdout.
pub fn run(opts: BridgeOpts) -> std::io::Result<i32> {
    let Ok(stream) = UnixStream::connect(crate::protocol::apphost_socket_path()) else {
        eprintln!("tuiui bridge: no apphost running (start it with `tuiui`)");
        return Ok(1);
    };
    let mut w = stream.try_clone()?;
    closed_is_ok(w.set_write_timeout(Some(Duration::from_secs(5))))?;
    let mut r = BufReader::new(stream);
    closed_is_ok(r.get_ref().set_read_timeout(Some(Duration::from_secs(3))))?;
    let Attached { app, proto, state } = match attach(&opts, &mut r, &mut w)? {
        Ok(attached) => attached,
        Err(code) => return Ok(code),
    };
    closed_is_ok(r.get_ref().set_read_timeout(None))?;
    let read_only = opts.read_only;
    crate::dbg_log(&format!("bridge: attached to app {app} read_only={read_only}"));

    let gone = state.closed;
    let shared = Arc::new(Shared { state: Mutex::new(state), changed: Condvar::new() });
    let writer = Arc::new(Mutex::new(Some(w)));
    let (end, ends) = mpsc::channel();
    detach_on_signal(end.clone());
    if gone {
        let _ = end.send(End::Gone);
    } else {
        let (shared, end) = (Arc::clone(&shared), end.clone());
        std::thread::spawn(move || read_apphost(r, &shared, app, &end));
    }
    {
        let (shared, end) = (Arc::clone(&shared), end.clone());
        std::thread::spawn(move || write_stdout(&shared, &end));
    }
    {
        let (shared, writer) = (Arc::clone(&shared), Arc::clone(&writer));
        std::thread::spawn(move || {
            read_stdin(std::io::stdin().lock(), &writer, &shared, app, proto, read_only, &end)
        });
    }

    // Wait for a reason to end. Once the app or apphost is gone, stdout gets a
    // bounded time to take the rest.
    let mut closing: Option<(i32, Instant)> = None;
    loop {
        let next = match closing {
            None => ends.recv().ok(),
            Some((_, deadline)) => ends.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok(),
        };
        match next {
            Some(End::Gone) => closing = Some((0, Instant::now() + DRAIN_TIMEOUT)),
            Some(End::Closed) => closing = Some((1, Instant::now() + DRAIN_TIMEOUT)),
            Some(End::Detach | End::Drained) | None => break,
        }
    }
    match closing {
        Some((code, _)) => {
            if code != 0 {
                eprintln!("tuiui bridge: app server connection closed");
            }
            crate::dbg_log(&format!("bridge: app {app}: ended, exit {code}"));
            Ok(code)
        }
        None => {
            // Holding the writer keeps the stdin thread from resizing after us.
            let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
            let restore = {
                let st = shared.lock();
                st.original.and_then(|o| restore_size(o, &st.asked, st.newest))
            };
            if let (Some((cols, rows)), Some(mut w)) = (restore, w.take()) {
                let sent = send(&mut w, &HostReq::Resize { app, cols, rows }).is_ok();
                crate::dbg_log(&format!("bridge: app {app}: restoring size {cols}x{rows} sent={sent}"));
            }
            *w = None;
            crate::dbg_log(&format!("bridge: app {app}: detached"));
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apphost::proto::{ImgBlob, InputOutcome, RosterEntry};
    use crate::apphost::AppListEntry;
    use crate::buffer::CellBuffer;
    use crate::kittygfx::Placement;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// An app server that ends right after its first message: the timeouts must
    /// not hide that message behind "Invalid argument" (macOS).
    #[test]
    fn a_connection_closed_by_the_other_side_is_still_read() {
        let (a, mut b) = UnixStream::pair().unwrap();
        std::io::Write::write_all(&mut b, b"last words").unwrap();
        drop(b);
        let limit = Some(Duration::from_secs(3));
        #[cfg(target_os = "macos")]
        assert_eq!(a.set_read_timeout(limit).unwrap_err().raw_os_error(), Some(libc::EINVAL));
        closed_is_ok(a.set_write_timeout(limit)).unwrap();
        closed_is_ok(a.set_read_timeout(limit)).unwrap();
        let mut got = String::new();
        std::io::Read::read_to_string(&mut &a, &mut got).unwrap();
        assert_eq!(got, "last words");
        closed_is_ok(a.set_read_timeout(None)).unwrap();
        let other = std::io::Error::from_raw_os_error(libc::EBADF);
        assert!(closed_is_ok(Err(other)).is_err());
    }

    #[test]
    fn parses_bridge_args() {
        assert_eq!(parse_args(&s(&["--app", "7"])), Ok(BridgeOpts { app: "7".into(), read_only: false }));
        assert!(parse_args(&s(&["--read-only", "--app", "x"])).unwrap().read_only);
        for bad in [
            &[][..],
            &["--app"],
            &["--app", "--read-only"],
            &["--app", ""],
            &["7"],
            &["--desktop"],
            &["--app", "1", "--desktop"],
            &["--app", "1", "--app", "2"],
        ] {
            assert!(parse_args(&s(bad)).is_err(), "{bad:?} must be refused");
        }
    }

    /// Every `HostReq` variant aimed at app `a`. The match makes a new variant
    /// fail to compile here too.
    fn requests(a: u64) -> Vec<HostReq> {
        let all = vec![
            HostReq::Spawn { req_id: 1, cmd: "sh".into(), args: vec![], cwd: None, cols: 80, rows: 24 },
            HostReq::Input { app: a, bytes: vec![b'x'], req_id: 3 },
            HostReq::Resize { app: a, cols: 80, rows: 24 },
            HostReq::Scroll { app: a, lines: 3 },
            HostReq::SetMeta { app: a, meta: vec![1] },
            HostReq::Kill { app: a },
            HostReq::ListApps,
            HostReq::Shutdown,
            HostReq::Watch { apps: vec![a] },
            HostReq::ReadText { req_id: 1, app: a, from: 0, count: 10 },
            HostReq::Respawn { req_id: 1, app: a, cmd: None, args: None, cwd: None },
            HostReq::ReplaceIfIdle { req_id: 1 },
        ];
        for r in &all {
            match r {
                HostReq::Spawn { .. }
                | HostReq::Input { .. }
                | HostReq::Resize { .. }
                | HostReq::Scroll { .. }
                | HostReq::SetMeta { .. }
                | HostReq::Kill { .. }
                | HostReq::ListApps
                | HostReq::Shutdown
                | HostReq::Watch { .. }
                | HostReq::ReadText { .. }
                | HostReq::ReplaceIfIdle { .. }
                | HostReq::Respawn { .. } => {}
            }
        }
        all
    }

    fn name(r: &HostReq) -> String {
        format!("{r:?}").split([' ', '{', '(']).next().unwrap_or_default().to_string()
    }

    #[test]
    fn request_filter_covers_every_variant_mode_and_app() {
        const APP: u64 = 7;
        for read_only in [true, false] {
            for target in [APP, 8] {
                for req in requests(target) {
                    let what = format!("{} ro={read_only} app={target}", name(&req));
                    let own = target == APP;
                    let expect: Option<HostReq> = match &req {
                        // Rewritten whatever it asked for.
                        HostReq::Watch { .. } => Some(HostReq::Watch { apps: vec![APP] }),
                        HostReq::ListApps => Some(HostReq::ListApps),
                        HostReq::ReadText { .. } => own.then(|| req.clone()),
                        HostReq::Input { .. } | HostReq::Resize { .. } | HostReq::Scroll { .. } => {
                            (own && !read_only).then(|| req.clone())
                        }
                        _ => None,
                    };
                    let got = filter_request(req, APP, read_only);
                    assert_eq!(format!("{got:?}"), format!("{expect:?}"), "{what}");
                }
            }
        }
    }

    #[test]
    fn request_filter_rewrites_any_watch() {
        for apps in [vec![], vec![8], vec![7, 8, 9]] {
            let got = filter_request(HostReq::Watch { apps }, 7, true);
            assert_eq!(format!("{got:?}"), format!("{:?}", Some(HostReq::Watch { apps: vec![7] })));
        }
    }

    #[test]
    fn request_filter_bounds_the_numbers_it_forwards() {
        let pass = |r| filter_request(r, 1, false);
        for (cols, rows) in [(1, 10), (0, 10), (10, 0), (-1, 10), (MAX_COLS + 1, 10), (10, MAX_ROWS + 1), (i32::MAX, i32::MAX), (65537, 24), (MAX_COLS, MAX_ROWS)] {
            assert!(pass(HostReq::Resize { app: 1, cols, rows }).is_none(), "resize {cols}x{rows}");
        }
        assert!(pass(HostReq::Resize { app: 1, cols: 2, rows: 1 }).is_some());
        assert!(pass(HostReq::Resize { app: 1, cols: MAX_COLS, rows: 100 }).is_some());
        for (asked, sent) in [(i32::MAX, MAX_SCROLL), (i32::MIN, -MAX_SCROLL), (-3, -3)] {
            match pass(HostReq::Scroll { app: 1, lines: asked }) {
                Some(HostReq::Scroll { lines, .. }) => assert_eq!(lines, sent),
                other => panic!("scroll {asked}: {other:?}"),
            }
        }
    }

    #[test]
    fn request_filter_bounds_one_input() {
        let input = |n| filter_request(HostReq::Input { app: 1, bytes: vec![b'a'; n], req_id: 0 }, 1, false);
        let max = crate::paste::MAX_PASTE_BYTES + 12;
        assert!(input(max).is_some(), "a full paste with its markers");
        assert!(input(max + 1).is_none());
    }

    fn frame(app: u64, mark: &str, images: &[(u32, &str)], bells: u32, clip: Option<&str>) -> HostEvt {
        sized_frame(app, (2, 1), mark, images, bells, clip)
    }

    fn sized_frame(app: u64, size: (i32, i32), mark: &str, images: &[(u32, &str)], bells: u32, clip: Option<&str>) -> HostEvt {
        HostEvt::Frame {
            app,
            grid: CellBuffer::new(size.0, size.1),
            placements: vec![],
            images: images.iter().map(|(i, d)| ImgBlob { image_id: *i, png_b64: d.to_string() }).collect(),
            alive: true,
            mouse: Default::default(),
            bells,
            clip: clip.map(str::to_string),
            title: Some(mark.into()),
            cursor: None,
            bracketed_paste: false,
            scroll_offset: 0,
        }
    }

    fn list_entry(app: u64) -> AppListEntry {
        AppListEntry { app, cmd: "sh".into(), args: vec![], pid: None, cols: 80, rows: 24, age_secs: 0, alive: true, meta: vec![], title: None, cwd: None }
    }

    #[test]
    fn a_peer_that_does_not_read_cannot_pile_up_input_answers() {
        let done = |req_id, outcome| HostEvt::InputDone { req_id, app: 1, outcome };
        let mut out = Outbox::default();
        for _ in 0..1000 {
            out.push(done(0, InputOutcome::Full));
        }
        out.push(done(0, InputOutcome::EnterHeld));
        assert_eq!(out.events.len(), 1, "only the newest notice waits");
        assert!(matches!(out.pop(), Some(HostEvt::InputDone { outcome: InputOutcome::EnterHeld, .. })));

        // Asked-for answers are each kept, and hold stdin back while they are owed.
        for _ in 0..=MAX_WAITING {
            out.expect_reply();
        }
        assert!(out.is_full());
        for id in 0..=MAX_WAITING as u64 {
            out.push(done(id + 1, InputOutcome::Queued));
        }
        out.push(done(0, InputOutcome::Full));
        assert_eq!(out.events.len(), MAX_WAITING + 2);
        while out.pop().is_some() {}
        assert_eq!(out.owed, 0, "a notice pays for no reply, each answer for one");
        assert!(!out.is_full());
    }

    #[test]
    fn event_filter_passes_only_the_granted_app() {
        const APP: u64 = 7;
        for target in [APP, 8] {
            let own = target == APP;
            let events = vec![
                frame(target, "f", &[], 0, None),
                HostEvt::Gone { app: target, exit: Some(0) },
                HostEvt::Text { req_id: 1, app: target, lines: vec![], total: 0 },
                HostEvt::Respawned { req_id: 0, app: target, pid: None },
                HostEvt::Spawned { req_id: 1, app: target, pid: None },
                HostEvt::SpawnFailed { req_id: 1, error: "no".into() },
                HostEvt::ReplaceResult { req_id: 1, replaced: false, reason: None },
                HostEvt::InputDone { req_id: 1, app: target, outcome: InputOutcome::Full },
            ];
            for evt in events {
                let keep = own && !matches!(evt, HostEvt::Spawned { .. } | HostEvt::SpawnFailed { .. } | HostEvt::ReplaceResult { .. });
                let what = format!("{evt:?} app={target}");
                assert_eq!(filter_event(evt, APP).is_some(), keep, "{what}");
            }
        }
    }

    #[test]
    fn event_filter_cuts_roster_and_app_list() {
        let entry = |app| RosterEntry { app, meta: vec![], pid: None };
        match filter_event(HostEvt::Roster { apps: vec![entry(8), entry(7), entry(9)], proto: 10, build: Some("1.2.3".into()) }, 7) {
            Some(HostEvt::Roster { apps, proto, build }) => {
                assert_eq!(apps.iter().map(|a| a.app).collect::<Vec<_>>(), [7]);
                assert_eq!(proto, 10);
                assert_eq!(build.as_deref(), Some("1.2.3"));
            }
            other => panic!("{other:?}"),
        }
        match filter_event(HostEvt::AppList { apps: vec![list_entry(8), list_entry(7)] }, 7) {
            Some(HostEvt::AppList { apps }) => assert_eq!(apps.iter().map(|a| a.app).collect::<Vec<_>>(), [7]),
            other => panic!("{other:?}"),
        }
    }

    fn drain(o: &mut Outbox) -> Vec<String> {
        std::iter::from_fn(|| o.pop())
            .map(|e| match e {
                HostEvt::Frame { title, .. } => title.unwrap_or_default(),
                HostEvt::Gone { .. } => "Gone".into(),
                HostEvt::Respawned { .. } => "Respawned".into(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn only_the_newest_frame_is_kept_and_it_moves_to_the_end() {
        let mut o = Outbox::default();
        for m in ["F1", "F2", "F3"] {
            o.push(frame(1, m, &[], 0, None));
        }
        o.push(HostEvt::Gone { app: 1, exit: None });
        assert_eq!(drain(&mut o), ["F3", "Gone"]);
        o.push(frame(1, "F1", &[], 0, None));
        o.push(HostEvt::Respawned { req_id: 0, app: 1, pid: None });
        o.push(frame(1, "F2", &[], 0, None));
        assert_eq!(drain(&mut o), ["Respawned", "F2"]);
    }

    fn popped(o: &mut Outbox) -> (Vec<(u32, String)>, u32, Option<String>) {
        match o.pop() {
            Some(HostEvt::Frame { images, bells, clip, .. }) => {
                (images.into_iter().map(|b| (b.image_id, b.png_b64)).collect(), bells, clip)
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_replaced_frame_hands_on_images_bells_and_clip() {
        let mut o = Outbox::default();
        o.push(frame(1, "F1", &[(1, "old1"), (2, "two")], 2, Some("first")));
        o.push(frame(1, "F2", &[(1, "new1")], 3, None));
        o.push(frame(1, "F3", &[(3, "three")], 0, None));
        let (images, bells, clip) = popped(&mut o);
        let want = [(2, "two"), (1, "new1"), (3, "three")].map(|(i, d)| (i, d.to_string()));
        assert_eq!(images, want);
        assert_eq!(bells, 5);
        assert_eq!(clip.as_deref(), Some("first"));
        // A newer clip wins; bells saturate.
        o.push(frame(1, "F1", &[], u32::MAX, Some("a")));
        o.push(frame(1, "F2", &[], 4, Some("b")));
        let (_, bells, clip) = popped(&mut o);
        assert_eq!((bells, clip.as_deref()), (u32::MAX, Some("b")));
    }

    #[test]
    fn carried_images_are_bounded_and_unplaced_ones_go_first() {
        let big = "A".repeat(MAX_CARRIED_IMAGE_BYTES / 2);
        let mut o = Outbox::default();
        // 1 is placed by the newest frame, 2 and 3 are not.
        o.push(frame(1, "F1", &[(1, &big), (2, &big), (3, "small")], 0, None));
        let mut newest = frame(1, "F2", &[(4, "new")], 0, None);
        if let HostEvt::Frame { placements, .. } = &mut newest {
            placements.push(Placement { image_id: 1, col: 0, row: 0, cols: 1, rows: 1 });
        }
        o.push(newest);
        let (images, _, _) = popped(&mut o);
        assert_eq!(images.iter().map(|b| b.0).collect::<Vec<_>>(), [1, 3, 4]);
        // A blob over the bound on its own is dropped once it is carried.
        let huge = "A".repeat(MAX_CARRIED_IMAGE_BYTES + 1);
        o.push(frame(1, "F1", &[(1, &huge)], 0, None));
        o.push(frame(1, "F2", &[], 0, None));
        assert!(popped(&mut o).0.is_empty());
    }

    #[test]
    fn stdin_waits_on_unanswered_requests_and_queued_events() {
        let reply = |n| HostEvt::Text { req_id: n, app: 1, lines: vec![], total: 0 };
        let mut o = Outbox::default();
        for _ in 0..MAX_WAITING {
            o.expect_reply();
        }
        assert!(!o.is_full(), "exactly the bound is not over it");
        o.expect_reply();
        assert!(o.is_full(), "unanswered requests count before any reply arrives");
        o.push(reply(1));
        assert!(o.is_full(), "a queued reply is still waiting");
        let _ = o.pop();
        assert!(!o.is_full());
        // Events nobody asked for count while they wait; frames do not.
        let mut o = Outbox::default();
        o.push(frame(1, "F", &[], 0, None));
        for _ in 0..MAX_WAITING {
            o.push(HostEvt::Respawned { req_id: 0, app: 1, pid: None });
        }
        assert!(!o.is_full());
        o.push(HostEvt::Respawned { req_id: 0, app: 1, pid: None });
        assert!(o.is_full());
    }

    #[test]
    fn requests_without_a_reply_are_checked_and_the_check_stays_private() {
        let list = || HostEvt::AppList { apps: vec![list_entry(1)] };
        let mut st = State::default();
        let scroll = HostReq::Scroll { app: 1, lines: 1 };
        assert!(!st.forward(&HostReq::ListApps), "the remote's own");
        let left = MAX_WAITING - LIST_WEIGHT;
        for n in 1..=left {
            assert!(!st.is_full(), "{n}");
            assert_eq!(st.forward(&scroll), n == left, "{n}");
        }
        assert!(st.is_full());
        st.admit(list(), 1);
        assert!(st.is_full(), "that was the answer to the remote");
        assert_eq!(st.outbox.events.len(), 1);
        st.admit(list(), 1);
        assert!(!st.is_full());
        assert_eq!(st.outbox.events.len(), 1, "the remote does not see the check");
        assert!(st.outbox.pop().is_some() && st.outbox.owed == 0);
        assert!(st.forward(&HostReq::Resize { app: 1, cols: 9, rows: 9 }), "each resize is checked");
    }

    #[test]
    fn two_running_apps_with_the_granted_name_are_refused() {
        let app = |id, name: &str, alive| AppRef { id, launch_name: "shell".into(), name: name.into(), alive };
        let two = vec![app(1, "shell", true), app(2, "vim", true)];
        assert_eq!(granted_app("shell", two), Err(TargetError::Ambiguous("shell".into(), vec![1, 2])));
        assert_eq!(granted_app("shell", vec![app(1, "shell", false), app(2, "vim", true)]), Ok(2));
    }

    #[test]
    fn restores_the_size_only_if_the_remote_changed_it_and_nobody_else_did() {
        let was = (80, 24);
        let back = |asked: &[(i32, i32)], newest| restore_size(was, &asked.iter().copied().collect(), newest);
        assert_eq!(back(&[], was), None, "never resized");
        assert_eq!(back(&[], (100, 30)), None, "someone else resized");
        assert_eq!(back(&[(50, 10)], (50, 10)), Some(was));
        assert_eq!(back(&[(50, 10)], was), Some(was), "the frame may lag behind");
        assert_eq!(back(&[(50, 10), (60, 12)], (50, 10)), Some(was), "an earlier ask");
        assert_eq!(back(&[(50, 10)], (100, 30)), None, "changed by someone else since");
        assert_eq!(back(&[was], was), None, "asked for what it already was");
    }

    #[test]
    fn the_size_to_restore_is_the_newest_before_the_remote_asks() {
        let sized = |cols, rows| sized_frame(1, (cols, rows), "F", &[], 0, None);
        let resize = |cols, rows| HostReq::Resize { app: 1, cols, rows };
        let mut st = State::default();
        st.admit(sized(80, 24), 1);
        st.admit(sized(100, 30), 1);
        assert_eq!(st.original, Some((100, 30)), "someone else resized it first");
        st.forward(&resize(50, 10));
        st.admit(sized(50, 10), 1);
        assert_eq!(st.original, Some((100, 30)), "the remote's own size does not count");
        // Many later sizes, no newer frame: the size seen is still the remote's.
        for n in 0..100 {
            st.forward(&resize(200 + n, 10));
        }
        assert_eq!(restore_size((100, 30), &st.asked, st.newest), Some((100, 30)));
    }

    #[test]
    fn requests_with_an_answer_are_checked_too() {
        let read = |count| HostReq::ReadText { req_id: 1, app: 1, from: 0, count };
        assert!(State::default().forward(&read(MAX_READ_LINES)));
        assert!(State::default().forward(&read(u32::MAX)));
        for (req, nth) in [
            (read(1), MAX_WAITING),
            (HostReq::ListApps, MAX_WAITING / LIST_WEIGHT),
            (HostReq::Input { app: 1, bytes: vec![], req_id: 1 }, MAX_WAITING),
        ] {
            let mut st = State::default();
            for n in 1..=nth {
                assert_eq!(st.forward(&req), n == nth, "{req:?} {n}");
            }
        }
    }

    #[test]
    fn the_rest_grows_with_the_request_and_is_bounded() {
        assert_eq!(rest_after(Duration::from_millis(5)), Duration::from_millis(20));
        assert_eq!(rest_after(Duration::from_secs(60)), MAX_REST);
    }
}
