//! The tuiui daemon: owns the [`SessionCore`] (windows + PTYs) and serves frames
//! to one attached client at a time over a Unix socket. Apps keep running while
//! detached, so reattaching restores the live session.
//!
//! A second `tuiui attach` would queue behind the attached client forever, so
//! the CLI first asks the control socket (`ClientMsg::AttachStatus`) whether a
//! client is attached: plain `attach` then refuses with a hint, and
//! `attach --takeover` sends `ClientMsg::DetachClient` (the attached client
//! gets a normal detach) and connects once the daemon is free.

use crate::compositor::Compositor;
use crate::config::Config;
use crate::protocol::{daemon_ctl_path, server_argv, socket_dir, socket_path, FrameMsg};
use crate::session::{ClientMsg, SessionCore};
use notify::{Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, event};
use std::fs::Permissions;
use std::io::{BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

/// Out-of-band control messages (`tuiui launch/tile/theme/msg`) queued by the
/// control-socket thread and drained into the session by the render loop.
type CtlQueue = Arc<std::sync::Mutex<Vec<ClientMsg>>>;

/// Shared out-of-band control state, set by the control-socket thread and polled
/// by the render loop: 0 = none, 1 = shutdown, 2 = reload.
const CTL_NONE: u8 = 0;
const CTL_SHUTDOWN: u8 = 1;
const CTL_RELOAD: u8 = 2;

/// Message from the socket watcher thread to the main loop.
enum WatcherMsg {
    /// The socket directory was recreated; rebind the sockets.
    RebindSockets,
}

/// Shared state for the control socket thread, allowing graceful shutdown.
struct ControlThreadState {
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    ctl: Arc<AtomicU8>,
    queue: CtlQueue,
    attached: Arc<AtomicBool>,
}

impl ControlThreadState {
    fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    fn queue(&self) -> CtlQueue {
        Arc::clone(&self.queue)
    }

    fn attached(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.attached)
    }

    fn ctl(&self) -> Arc<AtomicU8> {
        Arc::clone(&self.ctl)
    }

    fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Wake up the control thread by connecting to the control socket.
        // The socket path is the same, but the new listener is already bound.
        // We connect to trigger the accept() on the old listener (which will fail
        // because the fd is closed when we drop the old listener in spawn_control_thread).
        // Actually, the old listener fd is still open until the thread exits.
        // We just need to wait for the thread to notice the shutdown flag.
        // The thread uses non-blocking accept with a timeout, so it will check
        // the flag periodically.
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Spawn a control socket thread with the given listener and shared state.
/// Returns a ControlThreadState that can be used to shut down the thread.
fn spawn_control_thread(
    listener: UnixListener,
    shutdown: Arc<AtomicBool>,
    ctl: Arc<AtomicU8>,
    queue: CtlQueue,
    attached: Arc<AtomicBool>,
) -> ControlThreadState {
    let ctl_clone = Arc::clone(&ctl);
    let queue_clone = Arc::clone(&queue);
    let attached_clone = Arc::clone(&attached);
    let shutdown_clone = Arc::clone(&shutdown);
    let handle = std::thread::spawn(move || {
        serve_control(listener, ctl_clone, queue_clone, attached_clone, shutdown_clone);
    });
    ControlThreadState {
        shutdown,
        handle: Some(handle),
        ctl,
        queue,
        attached,
    }
}

/// Run the daemon event loop until `tuiui kill` (or a fatal socket error).
pub fn run() -> std::io::Result<()> {
    crate::dbg_init();
    // Confine the socket to a per-user 0700 directory so other local users
    // cannot connect to (and thus drive/observe) the session. Creating the
    // restrictive directory first avoids any window where the socket is exposed.
    let dir = socket_dir();
    if let Err(e) = crate::protocol::ensure_private_dir(&dir) {
        crate::dbg_log(&format!("daemon: refusing socket dir: {e}"));
        return Err(e);
    }

    // Bind the main and control sockets.
    let (mut listener, ctl_listener) = bind_sockets(&dir)?;

    // Start the socket watcher thread. It watches the parent directory (XDG_RUNTIME_DIR)
    // for deletion/recreation of our socket directory.
    let (watcher_tx, watcher_rx) = mpsc::channel::<WatcherMsg>();
    let _watcher_thread = spawn_socket_watcher(&dir, watcher_tx);

    let ctl_path = daemon_ctl_path();
    let ctl = Arc::new(AtomicU8::new(CTL_NONE));
    let ctl_queue: CtlQueue = Arc::new(std::sync::Mutex::new(Vec::new()));
    // Whether a desktop client is attached right now (answered on the control
    // socket so a second `tuiui attach` can refuse / take over instead of hanging).
    let attached = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));

    // Spawn the initial control socket thread with shutdown capability.
    let mut ctl_thread = spawn_control_thread(ctl_listener, shutdown, Arc::clone(&ctl), Arc::clone(&ctl_queue), Arc::clone(&attached));

    let cfg = Config::load();
    crate::theme::set(&cfg.theme);
    // Provisional until the first client reports its size. `tuiui start --size`
    // hands its override down in TUIUI_HEADLESS_SIZE; otherwise the config key.
    let (w, h) = std::env::var("TUIUI_HEADLESS_SIZE")
        .ok()
        .and_then(|v| crate::config::parse_size(&v))
        .unwrap_or_else(|| cfg.headless_size());
    crate::dbg_log(&format!("daemon: provisional desktop {w}x{h}"));
    let apphost = ensure_apphost()?;
    let mut core = SessionCore::with_apphost(w, h, cfg.clone(), Box::new(apphost));
    // Start the background system poller and feed its shared snapshot to the
    // session so the menubar tray reflects live host state. Keep `_poller` bound
    // for the daemon's lifetime so its thread is not detached/dropped.
    let _poller = crate::poller::SystemPoller::start();
    core.attach_tray_state(_poller.state());
    // Rebuild windows for any apps the apphost already owns (reload / crash
    // recovery). Only auto-launch the configured apps on a truly fresh start.
    // Auto-launch the configured apps ONLY on a genuinely fresh apphost. If the
    // apphost already owns apps (reload / crash recovery), restore their windows
    // instead — never re-launch, or we'd spawn duplicates of apps that are still
    // alive (e.g. when a window's restore meta is missing).
    if core.host_app_count() == 0 {
        for app in &cfg.apps {
            core.apply(ClientMsg::Launch {
                name: app.name.clone(),
                command: app.command.clone(),
                args: app.args.clone(),
                cwd: None,
                maximized: false,
            });
        }
    } else {
        let restored = core.restore_windows_from_host();
        crate::dbg_log(&format!("frontend: restored {restored} app window(s) from apphost"));
        // Wait briefly for the apphost to stream each restored app's first frame
        // so the first paint shows real content instead of a blank window flash.
        for _ in 0..30 {
            if core.app_windows_ready() {
                break;
            }
            std::thread::sleep(Duration::from_millis(16));
        }
    }
    // Safety check: if the running apphost is older than this binary can
    // safely talk to AND owns live apps, raise the "restart app server"
    // dialog so the user can save work first (instead of silent breakage).
    core.check_apphost_compat();
    // Honour a one-shot UI reopen hint (e.g. reopen Settings → Updates after an
    // in-app update reloaded the frontend).
    core.reopen_ui_from_hint();
    let mut comp = Compositor::new(w, h);

    // While unattached, the loop blocks in `accept()`; a control message can't be
    // seen until a client connects. So `tuiui kill`/`reload` ALSO poke the main
    // socket (a no-op connection) to wake this accept — see `main.rs`. Either way
    // we re-check the control flag on each wake.
    let mut reloading = false;
    // Use a non-blocking accept loop with a timeout so we can check the watcher channel.
    listener.set_nonblocking(true)?;
    let mut last_socket_check = std::time::Instant::now();
    loop {
        // Check for socket rebind request from the watcher thread.
        if watcher_rx.try_recv().is_ok() {
            crate::dbg_log("daemon: socket directory recreated, rebinding sockets");
            match rebind_sockets(&dir, &mut listener, &mut ctl_thread) {
                Ok(()) => {
                    crate::dbg_log("daemon: sockets rebound successfully");
                }
                Err(e) => {
                    crate::dbg_log(&format!("daemon: failed to rebind sockets: {e}"));
                }
            }
        }

        // Periodically check if our socket files still exist (e.g. XDG_RUNTIME_DIR
        // was recreated by logind). If they're gone, rebind them.
        if last_socket_check.elapsed() >= Duration::from_secs(1) {
            last_socket_check = std::time::Instant::now();
            let path = socket_path();
            let ctl_path = daemon_ctl_path();
            if !path.exists() || !ctl_path.exists() {
                crate::dbg_log("daemon: socket files missing, rebinding");
                match rebind_sockets(&dir, &mut listener, &mut ctl_thread) {
                    Ok(()) => {
                        crate::dbg_log("daemon: sockets rebound successfully");
                    }
                    Err(e) => {
                        crate::dbg_log(&format!("daemon: failed to rebind sockets: {e}"));
                    }
                }
            }
        }

        let ctl_handled = apply_ctl(&ctl, &ctl_queue, &mut core);
        // Headless launches (`tuiui launch` with no client) create windows here;
        // push their meta to the apphost now, since the per-frame sync only
        // runs while a client is attached. `tuiui ps --json` reads the name
        // from this meta.
        core.sync_app_meta();
        if ctl_handled {
            // A control message arrived while unattached; this stream is the wake
            // poke. Don't serve it as a client.
        } else {
            match listener.accept() {
                Ok((stream, _)) => {
                    if crate::peercred::check_or_log(&stream, "daemon") {
                        // A detach queued while nobody was attached (a late takeover) must
                        // not bounce the client that is attaching now.
                        core.clear_quit();
                        attached.store(true, Ordering::SeqCst);
                        serve_client(&mut core, &mut comp, stream, &ctl, &ctl_queue);
                        attached.store(false, Ordering::SeqCst);
                        // A CLI that saw us attached skipped its wake poke; apply anything
                        // it queued now rather than waiting for the next connection.
                        apply_ctl(&ctl, &ctl_queue, &mut core);
                        core.sync_app_meta();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // No connection ready, continue loop.
                }
                Err(e) => {
                    crate::dbg_log(&format!("daemon: accept error: {e}"));
                }
            }
        }
        core.clear_quit();
        if core.shutdown_requested() {
            break;
        }
        if core.reload_requested() {
            reloading = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    // Shutdown the control thread on exit.
    ctl_thread.shutdown();
    let _ = std::fs::remove_file(socket_path());
    let _ = std::fs::remove_file(daemon_ctl_path());
    if !reloading {
        core.shutdown(); // full stop: kills apps + tells the apphost to exit
    } else {
        crate::dbg_log("daemon: reload — exiting to restart, apphost preserved");
    }
    // On reload we just drop `core` (its RemoteAppHost disconnects); the apphost
    // keeps running so the next frontend can restore the apps.
    Ok(())
}

/// Bind the main daemon socket and the control socket in `dir`.
/// Returns (main_listener, control_listener).
fn bind_sockets(dir: &Path) -> std::io::Result<(UnixListener, UnixListener)> {
    let path = socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, Permissions::from_mode(0o600))?;

    let ctl_path = daemon_ctl_path();
    let _ = std::fs::remove_file(&ctl_path);
    let ctl_listener = UnixListener::bind(&ctl_path)?;
    std::fs::set_permissions(&ctl_path, Permissions::from_mode(0o600))?;

    Ok((listener, ctl_listener))
}

/// Rebind the sockets after the socket directory was recreated.
/// Takes the existing main listener by mutable reference and replaces the control thread.
fn rebind_sockets(
    dir: &Path,
    listener: &mut UnixListener,
    ctl_thread: &mut ControlThreadState,
) -> std::io::Result<()> {
    // Ensure the directory exists with correct permissions.
    crate::protocol::ensure_private_dir(dir)?;

    // Bind new sockets.
    let (new_listener, new_ctl_listener) = bind_sockets(dir)?;

    // Replace the old main listener.
    *listener = new_listener;

    // Set non-blocking on the new main listener.
    listener.set_nonblocking(true)?;

    // Shutdown the old control thread and spawn a new one with the new listener.
    let ctl = ctl_thread.ctl();
    let queue = ctl_thread.queue();
    let attached = ctl_thread.attached();
    ctl_thread.shutdown();
    *ctl_thread = spawn_control_thread(new_ctl_listener, ctl_thread.shutdown_flag(), ctl, queue, attached);

    Ok(())
}

/// Spawn a thread that watches the parent directory of `socket_dir` for
/// deletion/recreation of our socket directory.
fn spawn_socket_watcher(socket_dir: &Path, tx: mpsc::Sender<WatcherMsg>) -> std::thread::JoinHandle<()> {
    let socket_dir = socket_dir.to_path_buf();
    let parent_dir = socket_dir.parent().map(PathBuf::from);
    let our_dir_name = socket_dir.file_name().map(|s| s.to_os_string());

    std::thread::spawn(move || {
        let (parent_dir, our_dir_name) = match (parent_dir, our_dir_name) {
            Some((p, n)) => (p, n),
            None => {
                crate::dbg_log("daemon: cannot determine parent dir for socket watcher");
                return;
            }
        };

        let mut watcher = match RecommendedWatcher::new(
            move |res: Result<Event, notify::Error>| {
                if let Ok(event) = res {
                    // Check if the event concerns our socket directory.
                    // We care about Create(Folder) and Remove(Folder) events.
                    let is_create_folder = matches!(event.kind, EventKind::Create(event::CreateKind::Folder));
                    let is_remove_folder = matches!(event.kind, EventKind::Remove(event::RemoveKind::Folder));
                    if is_create_folder || is_remove_folder {
                        for path in &event.paths {
                            if path.file_name() == Some(&our_dir_name) {
                                // Our socket directory was created or removed.
                                // We only care about creation (recreation after removal).
                                if path.exists() && path.is_dir() {
                                    let _ = tx.send(WatcherMsg::RebindSockets);
                                }
                            }
                        }
                    }
                }
            },
            NotifyConfig::default(),
        ) {
            Ok(w) => w,
            Err(e) => {
                crate::dbg_log(&format!("daemon: failed to create socket watcher: {e}"));
                return;
            }
        };

        if let Err(e) = watcher.watch(&parent_dir, RecursiveMode::NonRecursive) {
            crate::dbg_log(&format!("daemon: failed to watch parent dir {}: {e}", parent_dir.display()));
            return;
        }

        // Keep the watcher alive by parking the thread.
        // The watcher runs its callbacks on a background thread.
        std::thread::park();
    })
}

/// Ensure the apphost process is running and return a connected handle. Spawns
/// `tuiui --apphost` (detached) if its socket is absent, then connects.
fn ensure_apphost() -> std::io::Result<crate::apphost::RemoteAppHost> {
    use crate::protocol::apphost_socket_path;
    let path = apphost_socket_path();
    if UnixStream::connect(&path).is_err() {
        // Prefer the installed per-user service so the *supervised* apphost owns
        // the apps. On macOS that one runs in the GUI login session, which is why
        // Keychain-backed logins (e.g. the Claude Code CLI) work inside it — a
        // detached on-demand apphost we spawn here would not. Only spawn our own
        // when no service is installed, or as a fallback if the service didn't
        // bring its socket up in time.
        let used_service = crate::service::ensure_started();
        if !used_service {
            spawn_detached_apphost()?;
        }
        if !wait_for_socket(&path) && used_service {
            // The service was installed but didn't start in time; fall back so the
            // daemon still gets a working apphost rather than failing to connect.
            spawn_detached_apphost()?;
            wait_for_socket(&path);
        }
    }
    crate::apphost::RemoteAppHost::connect(&path)
}

/// Spawn `tuiui --apphost` detached into its own process group, tagged with
/// this instance's socket dir so its processes are distinguishable in `ps`.
fn spawn_detached_apphost() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(server_argv("--apphost", &socket_dir()))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()?;
    Ok(())
}

/// Poll the apphost socket for up to ~5s. Returns whether it came up.
fn wait_for_socket(path: &std::path::Path) -> bool {
    for _ in 0..100 {
        if UnixStream::connect(path).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Serve one attached client until it detaches (socket closes) or asks to detach.
fn serve_client(
    core: &mut SessionCore,
    comp: &mut Compositor,
    stream: UnixStream,
    ctl: &Arc<AtomicU8>,
    ctl_queue: &CtlQueue,
) {
    let Ok(reader_stream) = stream.try_clone() else { return };
    let mut writer = stream;

    // Read client messages on a thread; the main loop drains them and ticks.
    let (tx, rx) = mpsc::channel::<ClientMsg>();
    std::thread::spawn(move || {
        let mut r = BufReader::new(reader_stream);
        let mut line: Vec<u8> = Vec::new();
        loop {
            line.clear();
            match crate::protocol::read_line_capped(&mut r, &mut line, crate::protocol::MAX_CLIENT_LINE) {
                Ok(0) => break, // EOF == detached
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::InvalidData {
                        crate::dbg_log(&format!(
                            "daemon: client sent a line over the {} byte limit; closing that connection",
                            crate::protocol::MAX_CLIENT_LINE
                        ));
                    }
                    break;
                }
                Ok(_) => {
                    if let Ok(msg) = serde_json::from_slice::<ClientMsg>(line.trim_ascii()) {
                        if tx.send(msg).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });

    // Force a full repaint for the freshly attached client.
    comp.resize(comp.width(), comp.height());
    // Image ids whose bytes this client has already received (reset per attach,
    // mirroring the full cell-repaint above).
    let mut sent_image_ids: std::collections::HashSet<u64> = std::collections::HashSet::new();
    // Ask the client to wipe the terminal (cells + images) before the next
    // frame. Set on attach and on every resize: the emulator may have reflowed
    // cells and kept image placements the incremental diff/delete stream no
    // longer knows about, so only a full re-baseline is trustworthy.
    let mut clear_pending = true;

    loop {
        // Apply all pending input.
        loop {
            match rx.try_recv() {
                Ok(ClientMsg::Resize { w, h }) => {
                    comp.resize(w, h);
                    core.apply(ClientMsg::Resize { w, h });
                    clear_pending = true;
                    // The client's wipe frees transmitted image data; re-send it.
                    sent_image_ids.clear();
                }
                Ok(msg) => core.apply(msg),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return, // client gone
            }
        }
        // Out-of-band `tuiui kill` / `tuiui reload` (control socket) — honored even
        // though this client is attached.
        apply_ctl(ctl, ctl_queue, core);
        if core.shutdown_requested() {
            return;
        }

        core.reap_dead();
        core.pump_app_events();
        core.sync_app_titles();
        core.refresh_app_graphics();
        core.sync_app_meta();
        core.pump_thumbnails();
        core.refresh_activity();
        core.poll_desktop_dir();
        let frame = core.build_frame();
        comp.composite(&frame.layers, frame.cursor);
        let changes = comp.diff();
        let flags = core.frame_flags();
        // Send PNG bytes once per image id (base64); later frames carry only the
        // small placement list.
        let mut image_data = Vec::new();
        for p in &frame.images {
            if p.visible && sent_image_ids.insert(p.id) {
                if let Some(png) = core.image_png(p.id) {
                    image_data.push(crate::protocol::ImageBlob {
                        id: p.id,
                        png_base64: crate::kitty::b64(&png),
                    });
                }
            }
        }
        let mut buf = serde_json::to_vec(&FrameMsg {
            changes,
            cursor: frame.cursor,
            flags,
            images: frame.images.clone(),
            image_data,
            clear: clear_pending,
            switch_to: core.switch_spec(),
            clipboard: core.take_clipboard(),
        })
            .unwrap_or_default();
        buf.push(b'\n');
        if writer.write_all(&buf).is_err() {
            return; // client gone
        }
        comp.commit();
        clear_pending = false;

        if core.quit_requested() {
            if let Some(spec) = core.switch_spec() {
                crate::dbg_log(&format!("daemon: switch frame delivered (→ {} {})", spec.name, spec.host));
            }
            return; // detach (flag already delivered)
        }
        if core.reload_requested() {
            return; // reload flag delivered; daemon will restart, apphost untouched
        }
        std::thread::sleep(Duration::from_millis(16));
    }
}

/// If a control message has arrived, apply it to `core` (setting its
/// shutdown/reload flag, which the loops already act on) and return `true`.
fn apply_ctl(ctl: &Arc<AtomicU8>, queue: &CtlQueue, core: &mut SessionCore) -> bool {
    // Drain under the lock into a local batch, then release it before applying:
    // `core.apply` can be slow (spawns, theme reload), and holding the lock
    // across it would block the control thread's push. `into_inner` recovers a
    // poisoned lock so one panic can't wedge the control path forever.
    let batch: Vec<ClientMsg> = {
        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
        q.drain(..).collect()
    };
    for msg in batch {
        core.apply(msg);
    }
    match ctl.swap(CTL_NONE, Ordering::SeqCst) {
        CTL_SHUTDOWN => {
            core.apply(ClientMsg::Shutdown);
            true
        }
        CTL_RELOAD => {
            core.apply(ClientMsg::Reload);
            true
        }
        _ => false,
    }
}

/// Accept control connections for the daemon's lifetime, flipping the shared flag
/// on `Shutdown` / `Reload`. Each connection is one short-lived message from the
/// `tuiui kill` / `tuiui reload` CLI. Exits when `shutdown` is set.
fn serve_control(
    mut listener: UnixListener,
    ctl: Arc<AtomicU8>,
    queue: CtlQueue,
    attached: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
) {
    // Use non-blocking accept so we can check the shutdown flag periodically.
    let _ = listener.set_nonblocking(true);
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if !crate::peercred::check_or_log(&stream, "daemon control") {
                    continue;
                }
                let mut r = BufReader::new(stream);
                let mut line: Vec<u8> = Vec::new();
                let read = crate::protocol::read_line_capped(&mut r, &mut line, crate::protocol::MAX_CLIENT_LINE);
                if let Err(e) = &read {
                    if e.kind() == std::io::ErrorKind::InvalidData {
                        crate::dbg_log(&format!(
                            "daemon: control peer sent a line over the {} byte limit; closing that connection",
                            crate::protocol::MAX_CLIENT_LINE
                        ));
                    }
                }
                if read.is_ok() {
                    match serde_json::from_slice::<ClientMsg>(line.trim_ascii()) {
                        Ok(ClientMsg::AttachStatus) => {
                            let reply = format!("{{\"attached\":{}}}\n", attached.load(Ordering::SeqCst));
                            let _ = r.get_mut().write_all(reply.as_bytes());
                        }
                        Ok(ClientMsg::Shutdown) => ctl.store(CTL_SHUTDOWN, Ordering::SeqCst),
                        Ok(ClientMsg::Reload) => ctl.store(CTL_RELOAD, Ordering::SeqCst),
                        // Any other message (e.g. `tuiui launch/tile/theme/msg` from the
                        // CLI or the desktop assistant) queues for the render loop.
                        Ok(msg) => {
                            crate::dbg_log(&format!("ctl: queued {msg:?}"));
                            queue.lock().unwrap_or_else(|e| e.into_inner()).push(msg);
                        }
                        Err(_) => {}
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // No connection ready, check shutdown flag and sleep briefly.
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                crate::dbg_log(&format!("daemon: control accept error: {e}"));
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}
