//! tuiui entry point — a thin dispatcher over the daemon/client split.
//!
//! - `tuiui`            ensure the daemon is running, then attach a client.
//! - `tuiui open`       start the daemon if needed, then attach, taking over
//!   from any client attached elsewhere (desk-to-phone hand-off).
//! - `tuiui attach`     attach to an already-running daemon (refuses while
//!   another client is attached; `--takeover` / `-d` detaches that client
//!   first, like `tmux attach -d`).
//! - `tuiui ps [--json]` list hosted apps (`--json`: see `tuiui::pslist`).
//! - `tuiui text <id> [--from N] [--count N]` print an app's scrollback as text.
//! - `tuiui restart <id> [--cwd DIR] [--json] [-- <cmd> [args...]]` replace an
//!   app's program in place without losing its pane (apphost proto 5+).
//! - `tuiui view <id>`  show one hosted app full-screen (see `tuiui::viewer`).
//! - `tuiui --daemon`   run the daemon (normally spawned automatically).
//! - `tuiui kill`       shut the daemon down (closing all windows).
//! - `tuiui reload`     restart the frontend only; apps keep running.
//! - `tuiui service …`  install|uninstall|status the per-user apphost service.
//! - `tuiui launch …`   open a new app window in the running desktop.
//! - `tuiui tile`       tile all windows into the configured grid.
//! - `tuiui theme <t>`  switch the theme.
//! - `tuiui msg '<j>'`  send a raw ClientMsg (the assistant's escape hatch).
//!
//! The daemon owns the windows and child processes and persists across client
//! detaches, so closing a client (or an SSH disconnect) leaves everything running.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::time::Duration;
use tuiui::protocol::socket_path;

/// A server that fails to start (e.g. a socket dir we must not use) prints one
/// clear line instead of the default `Error: Os { .. }` debug dump.
fn server_exit(r: std::io::Result<()>) -> std::io::Result<()> {
    if let Err(e) = r {
        eprintln!("tuiui: {e}");
        std::process::exit(1);
    }
    Ok(())
}

/// `parse_mode` takes the whole argv after the program name (subcommand
/// included); `rest` has the subcommand stripped, so put it back.
fn with_cmd(cmd: &str, rest: &[String]) -> Vec<String> {
    std::iter::once(cmd.to_string()).chain(rest.iter().cloned()).collect()
}

/// `tuiui --version`, `tuiui -V` and `tuiui version` print `tuiui <version>`;
/// `tuiui version --json` also emits the client and apphost protocol versions.
/// Runs before any config load, socket or terminal work.
fn version(json: bool) -> std::io::Result<()> {
    let ver = env!("CARGO_PKG_VERSION");
    if json {
        let doc = serde_json::json!({
            "version": ver,
            "client_proto": tuiui::protocol::CLIENT_PROTO,
            "apphost_proto": tuiui::apphost::proto::PROTO_VERSION,
        });
        println!(
            "{}",
            serde_json::to_string(&doc).map_err(std::io::Error::other)?
        );
    } else {
        println!("tuiui {ver}");
    }
    Ok(())
}

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let cmd = args.next();
    let rest: Vec<String> = args.collect();
    match cmd.as_deref() {
        Some("--version") | Some("-V") => version(false),
        Some("version") => version(rest.iter().any(|a| a == "--json")),
        Some("--daemon") => server_exit(tuiui::daemon::run()),
        Some("--apphost") => server_exit(tuiui::apphost::server::run()),
        Some("kill") => kill(),
        Some("kill-app") => kill_app(&rest),
        Some("ps") => ps(&rest),
        Some("text") => text(&rest),
        Some("restart") => restart(&rest),
        Some("view") => match tuiui::viewer::parse_args(&rest) {
            Ok(opts) => std::process::exit(tuiui::viewer::run(opts)?),
            Err(e) => {
                eprintln!("tuiui view: {e}");
                std::process::exit(2);
            }
        },
        Some("open") => match tuiui::open_mode::parse_mode(&with_cmd("open", &rest)) {
            Some((spawn, takeover)) => attach(spawn, takeover),
            None => {
                eprintln!("usage: tuiui open");
                std::process::exit(2);
            }
        },
        Some("attach") => match tuiui::open_mode::parse_mode(&with_cmd("attach", &rest)) {
            Some((spawn, takeover)) => attach(spawn, takeover),
            None => {
                eprintln!("usage: tuiui attach [--takeover|-d]");
                std::process::exit(2);
            }
        },
        Some("reload") => reload(),
        Some("service") => match rest.first().map(String::as_str) {
            Some("install") => tuiui::service::install(),
            Some("uninstall") => tuiui::service::uninstall(),
            Some("status") | None => tuiui::service::status(),
            Some(other) => {
                eprintln!("tuiui service: unknown '{other}' (try: install, uninstall, status)");
                Ok(())
            }
        },
        Some("places") => places(&rest),
        Some("launch") => {
            let mut rest = std::env::args().skip(2).peekable();
            let mut place: Option<String> = None;
            if rest.peek().map(String::as_str) == Some("--place") {
                rest.next();
                match rest.next() {
                    Some(id) => place = Some(id),
                    None => {
                        eprintln!("usage: tuiui launch [--place <id>] <command> [args…]");
                        std::process::exit(2);
                    }
                }
            }
            let Some(command) = rest.next() else {
                eprintln!("usage: tuiui launch [--place <id>] <command> [args…]");
                std::process::exit(2);
            };
            let args: Vec<String> = rest.collect();
            let Some(place) = place else {
                let name = command.rsplit('/').next().unwrap_or(&command).to_string();
                return ctl(&tuiui::session::ClientMsg::Launch { name, command, args });
            };
            let cfg = tuiui::config::Config::load();
            let Some(template) = cfg.remote_launch else {
                eprintln!("tuiui launch --place: `remote_launch` is not set in config.toml");
                std::process::exit(1);
            };
            let Some((program, pargs)) = tuiui::places::remote_argv(&template, &place, &command, &args)
            else {
                eprintln!("tuiui launch --place: invalid place id or empty `remote_launch`");
                std::process::exit(1);
            };
            let base = command.rsplit('/').next().unwrap_or(&command);
            tuiui::dbg_log(&format!("launch --place {place}: {program} {pargs:?}"));
            ctl(&tuiui::session::ClientMsg::Launch {
                name: format!("{base} @ {place}"),
                command: program,
                args: pargs,
            })
        }
        Some("tile") => ctl(&tuiui::session::ClientMsg::TileAll),
        Some("theme") => match std::env::args().nth(2) {
            Some(name) => ctl(&tuiui::session::ClientMsg::SetTheme(name)),
            None => {
                eprintln!("usage: tuiui theme <{}>", tuiui::theme::PRESETS.join("|"));
                Ok(())
            }
        },
        Some("msg") => match std::env::args().nth(2) {
            Some(json) => match serde_json::from_str::<tuiui::session::ClientMsg>(&json) {
                Ok(msg) => ctl(&msg),
                Err(e) => {
                    eprintln!("tuiui msg: not a valid ClientMsg: {e}");
                    Ok(())
                }
            },
            None => {
                eprintln!("usage: tuiui msg '<ClientMsg JSON>'  e.g.  tuiui msg '\"MaximizeFocused\"'");
                Ok(())
            }
        },
        Some(other) => {
            eprintln!(
                "tuiui: unknown command '{other}' (try: open, attach, kill, kill-app, ps, places, view, reload, restart, launch, tile, theme, msg, service, --daemon)"
            );
            Ok(())
        }
        None => attach(true, false),
    }
}

/// Send one control message to the running daemon (used by `tuiui launch/tile/
/// theme/msg` — and by the desktop assistant to drive the UI).
fn ctl(msg: &tuiui::session::ClientMsg) -> std::io::Result<()> {
    if send_control(msg)? {
        println!("tuiui: sent");
    } else {
        eprintln!("tuiui: no daemon running (start it with `tuiui`)");
    }
    Ok(())
}

/// Connect to the daemon and run a client. If `spawn_if_missing`, start a daemon
/// first when none is running. On a `ClientExit::Reload`, waits for the old
/// daemon socket to drop, then loops to spawn/connect a fresh daemon.
fn attach(spawn_if_missing: bool, takeover: bool) -> std::io::Result<()> {
    loop {
        let path = socket_path();
        // The daemon serves one client at a time; a second connection would
        // sit in its accept queue until the first detaches. Ask first.
        if attach_status() == Some(true) {
            if !takeover {
                eprintln!(
                    "tuiui: another client is already attached to this desktop.\n\
                     tuiui: run `tuiui attach --takeover` to detach it and attach here (its apps keep running)."
                );
                std::process::exit(1);
            }
            tuiui::dbg_log("client: takeover — detaching the attached client");
            if let Ok(mut s) = UnixStream::connect(tuiui::protocol::daemon_ctl_path()) {
                let mut buf = serde_json::to_vec(&tuiui::session::ClientMsg::DetachClient).map_err(std::io::Error::other)?;
                buf.push(b'\n');
                let _ = send_and_drain(&mut s, &buf);
            }
            let mut freed = false;
            for _ in 0..100 {
                if attach_status() != Some(true) { freed = true; break; }
                std::thread::sleep(Duration::from_millis(50));
            }
            if !freed {
                eprintln!("tuiui: the attached client did not detach within 5s");
                std::process::exit(1);
            }
        }
        if UnixStream::connect(&path).is_err() {
            if !spawn_if_missing {
                eprintln!("tuiui: no daemon running (start it with `tuiui`)");
                return Ok(());
            }
            spawn_daemon()?;
            let mut ready = false;
            for _ in 0..100 {
                if UnixStream::connect(&path).is_ok() { ready = true; break; }
                std::thread::sleep(Duration::from_millis(50));
            }
            if !ready {
                eprintln!("tuiui: daemon failed to start");
                return Ok(());
            }
        }
        let stream = UnixStream::connect(&path)?;
        match tuiui::client::run(stream)? {
            tuiui::client::ClientExit::Detached => return Ok(()),
            tuiui::client::ClientExit::Switch(spec) => {
                // Run ssh (and any first-time setup) in the real terminal; when
                // the remote session ends, loop to re-attach to the local
                // daemon — its apps kept running the whole time.
                run_switch(&spec);
                continue;
            }
            tuiui::client::ClientExit::Reload => {
                // The daemon is restarting; wait briefly for the old socket to
                // drop, then loop to spawn/connect the fresh daemon.
                tuiui::dbg_log("client: daemon reload — waiting for old socket to drop, then respawning");
                for _ in 0..100 {
                    if UnixStream::connect(socket_path()).is_err() { break; }
                    std::thread::sleep(Duration::from_millis(20));
                }
                continue;
            }
        }
    }
}

/// Switch to a remote system: run the generated ssh/setup script with inherited
/// stdio so password and host-key prompts are fully interactive. The setup
/// password (if any) is passed via the `SSHPASS` env var — never on a command
/// line and never written anywhere.
fn run_switch(spec: &tuiui::systems::SwitchSpec) {
    println!(
        "tuiui: switching to {} ({}{}){}…",
        spec.name,
        spec.host,
        spec.port.map(|p| format!(":{p}")).unwrap_or_default(),
        if spec.setup { " — first-time setup" } else { "" },
    );
    let script = tuiui::systems::switch_script(spec);
    // With TUIUI_DEBUG set, show exactly what will run (the password is never
    // embedded in the script) and mirror it to ~/tuiui-debug.log.
    if std::env::var_os("TUIUI_DEBUG").is_some() {
        eprintln!("tuiui: switch script:\n{script}");
    }
    tuiui::dbg_log(&format!(
        "switch: name={} host={} port={:?} theme={:?} setup={} password={}",
        spec.name, spec.host, spec.port, spec.theme, spec.setup,
        if spec.password.is_some() { "yes (via SSHPASS)" } else { "no" },
    ));
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c").arg(&script);
    if let Some(pw) = &spec.password {
        cmd.env("SSHPASS", pw);
    }
    match cmd.status() {
        Ok(status) if status.success() => {
            tuiui::dbg_log("switch: remote session ended cleanly");
            println!("tuiui: remote session ended — back to this machine.");
        }
        Ok(status) => {
            tuiui::dbg_log(&format!("switch: ended with {status}"));
            eprintln!("tuiui: switch to {} ended with {status} — back to this machine.", spec.name);
            eprintln!("tuiui: (re-run with TUIUI_DEBUG=1 to see the exact script; log: ~/tuiui-debug.log)");
        }
        Err(e) => {
            tuiui::dbg_log(&format!("switch: could not run sh/ssh: {e}"));
            eprintln!("tuiui: could not run ssh: {e}");
        }
    }
    // Give the user a beat to read any setup/ssh output before tuiui's
    // alternate screen swallows it on re-attach.
    if spec.setup {
        println!("tuiui: re-attaching to the local session in 3s… (Ctrl-C to stay in the shell)");
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// Spawn the daemon detached into its own process group so it survives the
/// client exiting (and SSH disconnects).
fn spawn_daemon() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    tuiui::dbg_log(&format!("daemon: spawning {} --daemon", exe.display()));
    std::process::Command::new(exe)
        .arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()?;
    Ok(())
}

/// Send one newline-framed message, then keep the connection open reading to EOF
/// so the recipient processes the message before our socket closes.
///
/// Without this, a control command (`kill`/`reload`) that writes-then-exits can
/// race the daemon: the daemon hits a broken pipe on its next frame *write* and
/// bails before its reader thread has delivered our queued message. Holding the
/// connection open (until the daemon acts and closes its end) removes the race.
fn send_and_drain(stream: &mut UnixStream, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Read;
    stream.write_all(bytes)?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut sink = [0u8; 256];
    loop {
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    Ok(())
}

/// Send a control message (Shutdown/Reload) to the daemon. Returns whether a
/// daemon was reachable.
///
/// The daemon serves its single attached client serially, so a control message
/// on the main socket would queue behind that client and never be read. We send
/// to the out-of-band control socket (read by the daemon's control thread even
/// while attached), and also poke the main socket so an *unattached* daemon —
/// blocked in `accept()` — wakes and re-checks the control flag (this also covers
/// an older daemon that predates the control socket).
fn send_control(msg: &tuiui::session::ClientMsg) -> std::io::Result<bool> {
    let mut buf = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    buf.push(b'\n');
    let mut reached = false;
    if let Ok(mut s) = UnixStream::connect(tuiui::protocol::daemon_ctl_path()) {
        let _ = send_and_drain(&mut s, &buf);
        reached = true;
    }
    // Only an UNATTACHED daemon (blocked in accept) needs the poke. While a
    // client is attached the control thread already has the message, and a
    // poke would sit in the accept queue until that client detaches — then be
    // served as if it were a client, re-applying the message.
    let attached = if reached { attach_status() } else { None };
    if attached != Some(true) {
        if let Ok(mut s) = UnixStream::connect(socket_path()) {
            // Best-effort wake poke: write and close without draining so we don't
            // block when the daemon is busy serving an attached client.
            let _ = s.write_all(&buf);
            let _ = s.shutdown(std::net::Shutdown::Write);
            reached = true;
        }
    }
    Ok(reached)
}

/// Ask the daemon's control socket whether a desktop client is attached.
/// `None` when no daemon answers (none running, or one that predates the
/// `AttachStatus` query).
fn attach_status() -> Option<bool> {
    let mut s = UnixStream::connect(tuiui::protocol::daemon_ctl_path()).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = serde_json::to_vec(&tuiui::session::ClientMsg::AttachStatus).ok()?;
    buf.push(b'\n');
    s.write_all(&buf).ok()?;
    let _ = s.shutdown(std::net::Shutdown::Write);
    let mut line = Vec::new();
    let mut r = std::io::BufReader::new(s);
    tuiui::protocol::read_line_capped(&mut r, &mut line, tuiui::protocol::MAX_CLIENT_LINE).ok()?;
    serde_json::from_slice::<serde_json::Value>(line.trim_ascii()).ok()?.get("attached")?.as_bool()
}

/// Tell a running daemon to reload its frontend (apps keep running via the
/// apphost). An attached client reconnects on its own.
fn reload() -> std::io::Result<()> {
    if send_control(&tuiui::session::ClientMsg::Reload)? {
        println!("tuiui: reload requested");
    } else {
        println!("tuiui: no daemon running");
    }
    Ok(())
}

/// Tell a running daemon to shut down, and stop the apphost.
fn kill() -> std::io::Result<()> {
    if send_control(&tuiui::session::ClientMsg::Shutdown)? {
        println!("tuiui: shutdown requested");
    } else {
        println!("tuiui: no daemon running");
    }
    // Also stop the apphost directly. When a daemon is attached it shuts the
    // apphost down in-band; this covers the case where the apphost is running
    // with no daemon (e.g. the per-user service apphost on its own).
    if let Ok(mut s) = UnixStream::connect(tuiui::protocol::apphost_socket_path()) {
        let req = tuiui::apphost::proto::HostReq::Shutdown;
        if let Ok(mut buf) = serde_json::to_vec(&req) {
            buf.push(b'\n');
            let _ = send_and_drain(&mut s, &buf);
        }
    }
    Ok(())
}

/// Format a `secs` duration as a short human-readable age ("12s", "3m", "1h12m",
/// "2d04h"). Used by `tuiui ps` and the in-app activity monitor.
fn format_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 60 * 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else if secs < 24 * 60 * 60 {
        format!("{}h{:02}m", secs / 3600, (secs / 60) % 60)
    } else {
        format!("{}d{:02}h", secs / 86400, (secs / 3600) % 24)
    }
}

fn format_cmdline(cmd: &str, args: &[String]) -> String {
    if args.is_empty() {
        cmd.to_string()
    } else {
        format!("{} {}", cmd, args.join(" "))
    }
}

/// Connect to the apphost, send one `ListApps` request, and return the
/// resulting row set.
///
/// Drains the `Roster` that the apphost sends on every connection (before it
/// will answer commands), inspects the apphost's declared protocol version,
/// and drains any non-AppList events that arrive between the request and
/// reply. Bounded to a small event count so a pre-v2 apphost (which silently
/// ignores `ListApps`) cannot hang the CLI indefinitely.
fn fetch_app_list() -> std::io::Result<(u32, Vec<tuiui::apphost::AppListEntry>)> {
    use tuiui::apphost::proto::{send, HostEvt, HostReq};
    // The on-wire variant that introduced ListApps. Kept inline (instead of
    // imported from `PROTO_VERSION`) so the CLI's behavior against a pre-v2
    // apphost is independent of the running binary's PROTO_VERSION (which
    // changes as the apphost grows new fields).
    const LIST_APPS_MIN_PROTO: u32 = 2;
    let path = tuiui::protocol::apphost_socket_path();
    let s = UnixStream::connect(&path).unwrap_or_else(|_| {
        eprintln!("tuiui: no apphost running (start it with `tuiui`)");
        std::process::exit(1);
    });
    // The apphost sends a Roster on every accepted connection before it
    // processes any commands. Read it first so we can:
    //   1. Bail out cleanly against a pre-v2 apphost (one that doesn't
    //      understand ListApps and would otherwise hang the drain loop).
    //   2. Get an honest proto version to report.
    // A pre-v2 apphost that predates the `proto` field reports `0`.
    // Never hang: a pre-v3 apphost serves one frontend at a time and the
    // daemon stays connected for its whole life, so we'd queue forever.
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let mut r = std::io::BufReader::new(s.try_clone().unwrap());
    let first = match tuiui::apphost::proto::recv::<HostEvt, _>(&mut r) {
        Ok(evt) => evt,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
            eprintln!("{}", tuiui::pslist::BUSY_HINT);
            std::process::exit(1);
        }
        Err(e) => return Err(e),
    };
    let proto: u32 = match first {
        Some(HostEvt::Roster { proto, .. }) => proto,
        Some(_) => {
            // First event isn't a Roster? Unexpected but the apphost might
            // still be a newer version that just reorders. Continue with
            // the request and see what happens.
            0
        }
        None => {
            eprintln!("tuiui: apphost closed before sending roster");
            std::process::exit(1);
        }
    };
    if proto < LIST_APPS_MIN_PROTO && proto != 0 {
        // A peer that explicitly declared proto=1 doesn't speak ListApps.
        // (proto=0 means the field is missing, i.e. the apphost predates
        // the `proto` field — likely the very first apphost release; we
        // still attempt the request and let the bound save us.)
        eprintln!(
            "tuiui: apphost speaks protocol v{proto}; 'ps' / 'kill-app' require v{LIST_APPS_MIN_PROTO}+ \
             (update the apphost binary to enable)"
        );
        std::process::exit(1);
    }
    // v3+: no frame stream on this connection (an older apphost skips the
    // unknown request and we drain its frames below instead).
    send(&mut r.get_mut(), &HostReq::Watch { apps: vec![] })?;
    send(&mut r.get_mut(), &HostReq::ListApps)?;
    // Bound the drain: a v3 apphost returns AppList within 1-2 non-AppList
    // events (Roster already consumed + a Frame or two). 64 is a generous
    // ceiling that still aborts in well under a second on a misbehaving peer.
    const MAX_DRAIN: usize = 64;
    for _ in 0..MAX_DRAIN {
        let evt: HostEvt = match tuiui::apphost::proto::recv(&mut r) {
            Ok(Some(e)) => e,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                eprintln!("{}", tuiui::pslist::BUSY_HINT);
                std::process::exit(1);
            }
            Err(e) => return Err(e),
            Ok(None) => {
                eprintln!("tuiui: apphost closed before replying");
                std::process::exit(1);
            }
        };
        if let HostEvt::AppList { apps } = evt {
            return Ok((proto, apps));
        }
        // Drop any other event (Frame events for live apps, Gone for exited
        // ones) and keep reading until the AppList arrives.
    }
    eprintln!(
        "tuiui: apphost did not reply with an AppList after {MAX_DRAIN} events \
         (pre-v2 apphost? update the apphost binary to enable 'ps' / 'kill-app')"
    );
    std::process::exit(1);
}

/// `tuiui places [--json]`: list the places from the configured
/// `places_command` hook (off while unset).
fn places(args: &[String]) -> std::io::Result<()> {
    let cfg = tuiui::config::Config::load();
    let Some(cmd) = cfg.places_command else {
        eprintln!("tuiui places: `places_command` is not set in config.toml (see README, Configuration)");
        std::process::exit(1);
    };
    let list = match tuiui::places::fetch_places(&cmd) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("tuiui places: {e}");
            std::process::exit(1);
        }
    };
    if args.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string(&list).unwrap_or_else(|_| "[]".into()));
        return Ok(());
    }
    println!("{:<24} {:<8} {:<24} REACHABLE", "ID", "KIND", "LOCATION");
    for p in &list {
        println!(
            "{:<24} {:<8} {:<24} {}",
            p.id,
            p.kind,
            p.location,
            if p.reachable { "yes" } else { "no" }
        );
    }
    Ok(())
}

fn ps(args: &[String]) -> std::io::Result<()> {
    let json = args.iter().any(|a| a == "--json");
    let (proto, apps) = fetch_app_list()?;
    if json {
        let doc = tuiui::pslist::PsList { proto, apps: tuiui::pslist::rows(&apps, tuiui::pslist::claude_lookup()) };
        println!("{}", serde_json::to_string(&doc).map_err(std::io::Error::other)?);
        return Ok(());
    }
    if apps.is_empty() {
        println!("(no apps running)");
        return Ok(());
    }
    println!(
        "{:>5}  {:>7}  {:<32}  {:>10}  {:>7}  STATE",
        "APPID", "PID", "CMD", "COLSxROWS", "AGE"
    );
    for a in &apps {
        let pid = a.pid.map(|p| p.to_string()).unwrap_or_else(|| "—".into());
        let cmdline = format_cmdline(&a.cmd, &a.args);
        let cmdline = if cmdline.chars().count() > 60 {
            let mut s: String = cmdline.chars().take(59).collect();
            s.push('…');
            s
        } else {
            cmdline
        };
        let state = if a.alive { "alive" } else { "dead" };
        println!(
            "{:>5}  {:>7}  {:<32}  {:>4}x{:<4}  {:>7}  {}",
            a.app,
            pid,
            cmdline,
            a.cols,
            a.rows,
            format_age(a.age_secs),
            state,
        );
    }
    Ok(())
}

/// `tuiui kill-app <id|all>` — send `HostReq::Kill` for one (or all dead)
/// hosted apps. `<id>` may be the apphost's numeric AppId. `all` is a safe
/// cleanup target: it kills only apps in the `dead` state (already exited);
/// live apps need an explicit id. Errors clearly when the apphost isn't
/// running.
/// `tuiui text <id> [--from N] [--count N]`: print lines of an app's
/// scrollback (0 = oldest retained line). Needs an apphost speaking proto 4+.
fn text(args: &[String]) -> std::io::Result<()> {
    use tuiui::apphost::proto::{recv, send, HostEvt, HostReq};
    const READ_TEXT_MIN_PROTO: u32 = 4;
    let usage = || -> ! {
        eprintln!("usage: tuiui text <app-id> [--from N] [--count N]");
        std::process::exit(2);
    };
    let mut app: Option<u64> = None;
    let (mut from, mut count) = (0u32, tuiui::apphost::proto::MAX_READ_LINES);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--from" => from = it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| usage()),
            "--count" => count = it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| usage()),
            v => {
                if app.is_some() {
                    usage(); // one app id only
                }
                app = Some(v.parse().unwrap_or_else(|_| usage()));
            }
        }
    }
    let Some(app) = app else { usage() };
    let s = UnixStream::connect(tuiui::protocol::apphost_socket_path()).unwrap_or_else(|_| {
        eprintln!("tuiui: no apphost running (start it with `tuiui`)");
        std::process::exit(1);
    });
    // One overall deadline: frames for other apps must not keep extending it.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let arm = |s: &UnixStream| -> bool {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        !left.is_zero() && s.set_read_timeout(Some(left)).is_ok()
    };
    let busy = || -> ! {
        eprintln!("{}", tuiui::pslist::BUSY_HINT);
        std::process::exit(1);
    };
    if !arm(&s) {
        busy();
    }
    let mut r = std::io::BufReader::new(s.try_clone()?);
    let timed_out = |e: &std::io::Error| matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut);
    let proto = match recv::<HostEvt, _>(&mut r) {
        Ok(Some(HostEvt::Roster { proto, .. })) => proto,
        Ok(_) => 0,
        Err(e) if timed_out(&e) => {
            eprintln!("{}", tuiui::pslist::BUSY_HINT);
            std::process::exit(1);
        }
        Err(e) => return Err(e),
    };
    // A pre-v4 apphost would skip ReadText and never answer: refuse up front.
    if proto < READ_TEXT_MIN_PROTO {
        eprintln!(
            "tuiui: apphost speaks protocol v{proto}; 'text' requires v{READ_TEXT_MIN_PROTO}+ \
             (restart the app server to update it; this closes its apps)"
        );
        std::process::exit(1);
    }
    send(&mut r.get_mut(), &HostReq::Watch { apps: vec![] })?;
    send(&mut r.get_mut(), &HostReq::ReadText { req_id: 1, app, from, count })?;
    loop {
        if !arm(r.get_ref()) {
            busy();
        }
        match recv::<HostEvt, _>(&mut r) {
            Ok(Some(HostEvt::Text { req_id: 1, lines, total, .. })) => {
                if total == 0 {
                    eprintln!("tuiui text: no app {app} (see `tuiui ps`)");
                    std::process::exit(1);
                }
                let mut out = std::io::stdout().lock();
                for l in &lines {
                    match writeln!(out, "{l}") {
                        Ok(()) => {}
                        // e.g. piped into `head`: stop quietly.
                        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => break,
                        Err(e) => return Err(e),
                    }
                }
                return Ok(());
            }
            Ok(Some(_)) => continue,
            Ok(None) => {
                eprintln!("tuiui: apphost closed before replying");
                std::process::exit(1);
            }
            Err(e) if timed_out(&e) => {
                eprintln!("{}", tuiui::pslist::BUSY_HINT);
                std::process::exit(1);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Outcome of `tuiui restart`, returned by `restart_inner` so both the CLI
/// and tests can drive it without `std::process::exit` inside.
#[derive(Debug)]
enum RestartOutcome {
    /// The app was respawned in place; `pid` is the new child's OS pid.
    Restarted { app: u64, pid: Option<u32> },
    /// The apphost replied `SpawnFailed`; `error` is its message.
    SpawnFailed { error: String },
    /// The running apphost is too old for restart.
    TooOld { proto: u32 },
    /// No apphost is running.
    NoApphost,
}

/// The apphost protocol version required for `restart`; bumped together with
/// [`crate::apphost::proto::PROTO_VERSION`].
const RESPAWN_MIN_PROTO: u32 = 5;
/// A fixed request id is fine here: `restart_inner` opens a short-lived
/// connection and sends a single `Respawn`.
const RESPAWN_REQ_ID: u64 = 1;

/// `tuiui restart <app-id> [--cwd DIR] [--json] [-- <cmd> [args...]]` — core
/// logic, separated from the CLI so tests can point it at a fake apphost.
/// Never touches the terminal.
fn restart_inner(args: &[String], path: &Path) -> std::io::Result<RestartOutcome> {
    use tuiui::apphost::proto::{recv, send, HostEvt, HostReq};
    let usage = || -> ! {
        eprintln!("usage: tuiui restart <app-id> [--cwd DIR] [--json] [-- <cmd> [args...]]");
        std::process::exit(2);
    };
    let mut app: Option<u64> = None;
    let mut cwd: Option<String> = None;
    let mut cmd: Option<String> = None;
    let mut cmd_args: Vec<String> = Vec::new();
    let mut saw_dash_dash = false;
    let mut rest = args.iter();
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--cwd" => match rest.next() {
                Some(v) => cwd = Some(v.clone()),
                None => usage(),
            },
            "--json" => {}
            "--" => {
                saw_dash_dash = true;
                break;
            }
            v => {
                if app.is_some() {
                    usage(); // one app id only
                }
                app = Some(v.parse().unwrap_or_else(|_| usage()));
            }
        }
    }
    if saw_dash_dash {
        cmd = rest.next().map(|v| v.clone());
        cmd_args = rest.cloned().collect();
    }
    let Some(app) = app else { usage() };
    let s = match UnixStream::connect(path) {
        Ok(s) => s,
        // A missing apphost is a clear, expected failure: the user starts it
        // with `tuiui`.
        Err(_) => return Ok(RestartOutcome::NoApphost),
    };
    // One overall deadline: frames for other apps must not keep extending it.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let arm = |s: &UnixStream| -> bool {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        !left.is_zero() && s.set_read_timeout(Some(left)).is_ok()
    };
    let timed_out = |e: &std::io::Error| matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut);
    let mut r = std::io::BufReader::new(s.try_clone()?);
    // The apphost sends Roster on every accepted connection before it answers
    // commands; read it first to learn the protocol version.
    let proto = match recv::<HostEvt, _>(&mut r) {
        Ok(Some(HostEvt::Roster { proto, .. })) => proto,
        Ok(_) => 0,
        Err(e) if timed_out(&e) => return Ok(RestartOutcome::NoApphost),
        Err(e) => return Err(e),
    };
    // A pre-v5 apphost skips Respawn and never answers: refuse up front.
    if proto < RESPAWN_MIN_PROTO {
        return Ok(RestartOutcome::TooOld { proto });
    }
    if !arm(r.get_ref()) {
        return Ok(RestartOutcome::NoApphost);
    }
    send(
        &mut r.get_mut(),
        &HostReq::Respawn {
            req_id: RESPAWN_REQ_ID,
            app,
            cmd,
            args: if saw_dash_dash { Some(cmd_args) } else { None },
            cwd,
        },
    )?;
    loop {
        if !arm(r.get_ref()) {
            return Ok(RestartOutcome::NoApphost);
        }
        match recv::<HostEvt, _>(&mut r) {
            Ok(Some(HostEvt::Respawned { req_id, app: a, pid }))
                if req_id == RESPAWN_REQ_ID && a == app =>
            {
                return Ok(RestartOutcome::Restarted { app, pid });
            }
            Ok(Some(HostEvt::SpawnFailed { req_id, error }))
                if req_id == RESPAWN_REQ_ID =>
            {
                return Ok(RestartOutcome::SpawnFailed { error });
            }
            Ok(Some(_)) => continue, // Frames for other apps, Gone, etc.
            Ok(None) => return Ok(RestartOutcome::NoApphost),
            Err(e) if timed_out(&e) => return Ok(RestartOutcome::NoApphost),
            Err(e) => return Err(e),
        }
    }
}

/// `tuiui restart <app-id> [--cwd DIR] [--json] [-- <cmd> [args...]]`:
/// replace the program running in an app's pane without losing its window,
/// position, label or dock entry. Needs an apphost speaking proto 5+.
fn restart(args: &[String]) -> std::io::Result<()> {
    let path = tuiui::protocol::apphost_socket_path();
    match restart_inner(args, &path)? {
        RestartOutcome::Restarted { app, pid } => {
            let json = args.iter().any(|a| a == "--json");
            if json {
                let doc = serde_json::json!({ "app": app, "pid": pid });
                println!("{}", serde_json::to_string(&doc).map_err(std::io::Error::other)?);
            } else {
                let pid_s = pid.map(|p| p.to_string()).unwrap_or_else(|| "—".into());
                println!("restarted app {app} (pid {pid_s})");
            }
        }
        RestartOutcome::SpawnFailed { error } => {
            eprintln!("tuiui restart: {error}");
            std::process::exit(1);
        }
        RestartOutcome::TooOld { proto } => {
            eprintln!(
                "tuiui: the running app server is too old for restart (proto {proto}, needs {RESPAWN_MIN_PROTO}). \
                 It updates the next time the app server starts, for example after tuiui kill (this closes all apps)."
            );
            std::process::exit(1);
        }
        RestartOutcome::NoApphost => {
            eprintln!("tuiui: no apphost running (start it with `tuiui`)");
            std::process::exit(1);
        }
    }
    Ok(())
}

fn kill_app(args: &[String]) -> std::io::Result<()> {
    use tuiui::apphost::proto::{send, HostReq};
    let target = match args.first().map(String::as_str) {
        Some(t) => t,
        None => {
            eprintln!("usage: tuiui kill-app <id|all>");
            std::process::exit(2);
        }
    };
    let (_, apps) = fetch_app_list()?;
    let to_kill: Vec<u64> = if target == "all" {
        // `all` is a safe-by-default cleanup: it only reaps apps that have
        // already exited (the apphost still holds the bookkeeping entry until
        // `HostReq::Kill` removes it). Killing a live app needs its id, so a
        // user can't blow away their session with a single typo.
        apps.iter().filter(|a| !a.alive).map(|a| a.app).collect()
    } else {
        let id: u64 = match target.parse() {
            Ok(n) => n,
            Err(_) => {
                eprintln!("tuiui kill-app: '{target}' is not a numeric id or 'all'");
                std::process::exit(2);
            }
        };
        if !apps.iter().any(|a| a.app == id) {
            let known: Vec<String> = apps.iter().map(|a| a.app.to_string()).collect();
            eprintln!(
                "tuiui kill-app: no such app (have: {})",
                if known.is_empty() { "(none)".into() } else { known.join(", ") }
            );
            std::process::exit(1);
        }
        vec![id]
    };
    if to_kill.is_empty() {
        println!("tuiui kill-app: no dead apps to reap");
        return Ok(());
    }
    // Reconnect for each Kill — the previous connection's reader consumed
    // the ListApps reply (and the side-reader can't share a socket safely),
    // so the cleanest path is one short-lived connection per Kill.
    let path = tuiui::protocol::apphost_socket_path();
    for id in &to_kill {
        let mut s = match UnixStream::connect(&path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("tuiui kill-app: connect failed: {e}");
                std::process::exit(1);
            }
        };
        send(&mut s, &HostReq::Kill { app: *id })?;
    }
    if to_kill.len() == 1 {
        println!("tuiui kill-app: sent kill to app {}", to_kill[0]);
    } else {
        println!("tuiui kill-app: sent kill to {} app(s)", to_kill.len());
    }
    Ok(())
}

#[cfg(test)]
mod dispatch_tests {
    use super::with_cmd;
    use tuiui::open_mode::parse_mode;

    // main strips the subcommand into `rest`; these pin that dispatch puts it back.
    #[test]
    fn open_dispatch_takes_over() {
        assert_eq!(parse_mode(&with_cmd("open", &[])), Some((true, true)));
    }

    #[test]
    fn attach_takeover_dispatch_still_works() {
        assert_eq!(parse_mode(&with_cmd("attach", &["--takeover".into()])), Some((false, true)));
        assert_eq!(parse_mode(&with_cmd("attach", &["-d".into()])), Some((false, true)));
        assert_eq!(parse_mode(&with_cmd("attach", &[])), Some((false, false)));
    }
}

#[cfg(test)]
mod restart_tests {
    use super::restart_inner;
    use super::RestartOutcome;
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;
    use tuiui::apphost::proto::{send, HostEvt};

    /// (f) `tuiui restart` against an apphost reporting proto 4 exits with the
    /// too-old message instead of sending `Respawn`.
    #[test]
    fn restart_refuses_pre_v5_apphost() {
        let dir = tuiui::protocol::socket_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("apphost-restart-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        // Fake apphost: accept one connection, report proto 4, then go away.
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = send(
                    &mut stream,
                    &HostEvt::Roster { apps: vec![], proto: 4 },
                );
                let _ = stream.flush();
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        let outcome = restart_inner(&["999".into()], &path).expect("restart_inner must not IO-error");
        match outcome {
            RestartOutcome::TooOld { proto } => assert_eq!(proto, 4, "expected proto-4 too-old"),
            other => panic!("expected TooOld {{ proto: 4 }}, got {other:?}"),
        }
        let _ = server.join();
        let _ = std::fs::remove_file(&path);
    }
}
