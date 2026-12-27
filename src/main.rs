//! tuiui entry point — a thin dispatcher over the daemon/client split.
//!
//! - `tuiui`            ensure the daemon is running, then attach a client.
//! - `tuiui open`       start the daemon if needed, then attach, taking over
//!   from any client attached elsewhere (desk-to-phone hand-off).
//! - `tuiui attach`     attach to an already-running daemon (refuses while
//!   another client is attached; `--takeover` / `-d` detaches that client
//!   first, like `tmux attach -d`).
//! - `tuiui ps [--json]` list hosted apps (`--json`: see `tuiui::pslist`);
//!   `tuiui ps --watch --json` keeps printing every change (`tuiui::pswatch`).
//! - `tuiui text <app> [--from N] [--count N]` print an app's scrollback as text.
//! - `tuiui restart <app> [--cwd DIR] [--json] [-- <cmd> [args...]]` replace an
//!   app's program in place, keeping its window (apphost proto 7+).
//! - `tuiui send <app> [--enter] [--keys] [--json] [--] <text...>` type into an
//!   app's PTY (see `tuiui::sendargs`, `tuiui::sendkeys`).
//! - `tuiui view <app>`  show one hosted app full-screen (see `tuiui::viewer`).
//! - `tuiui start [--json]` start the daemon headless (no terminal, idempotent)
//!   and every saved seat that is not running.
//! - `tuiui seat …`     add|list|remove|start|stop saved seats (see `tuiui::seats`).
//! - `tuiui --daemon`   run the daemon (normally spawned automatically).
//! - `tuiui kill`       shut the daemon down (closing all windows). It asks first,
//!   like every command that ends an app (see `tuiui::stopask`).
//! - `tuiui reload`     restart the frontend only; apps keep running.
//! - `tuiui service …`  install|uninstall|status the per-user service (apphost and saved seats).
//! - `tuiui launch …`   open a new app window in the running desktop.
//! - `tuiui tile`       tile all windows into the configured grid.
//! - `tuiui theme <t>`  switch the theme.
//! - `tuiui msg '<j>'`  send a raw ClientMsg (the assistant's escape hatch).
//! - `tuiui tmux`       read a tmux 3.5a command line. The same when this
//!   program is named `tmux`. Commands are recognised and then refused.
//!
//! The daemon owns the windows and child processes and persists across client
//! detaches, so closing a client (or an SSH disconnect) leaves everything running.

mod cli_seat;
mod cli_store;

use std::ffi::{CString, OsString};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tuiui::clihelp;
use tuiui::protocol::{server_argv, socket_dir, socket_path};
use tuiui::reexec::{self, Decision, Identity};
use tuiui::stopask::{self, Caller, Plan, Session};
use tuiui::system::run_capped;
use tuiui::agentstate::{State, WaitStep};
use tuiui::apphost::proto::InputOutcome;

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
/// `tuiui version` takes only `--json`; any other argument is a usage error
/// (exit 2). Runs before any config load, socket or terminal work.
fn version(json: bool) -> std::io::Result<()> {
    let ver = env!("CARGO_PKG_VERSION");
    if json {
        let doc = serde_json::json!({
            "version": ver,
            "client_proto": tuiui::protocol::CLIENT_PROTO,
            "apphost_proto": tuiui::apphost::proto::PROTO_VERSION,
        });
        put_line(&serde_json::to_string(&doc).map_err(std::io::Error::other)?)
    } else {
        put_line(&format!("tuiui {ver}"))
    }
}

/// Every CLI I/O failure ends here: one clear line, exit 1, never the
/// `Error: Os { .. }` debug dump a bare `io::Result` from `main` prints.
fn main() {
    if let Err(e) = run() {
        eprintln!("tuiui: {e}");
        std::process::exit(1);
    }
}

/// Interactive modes need a real terminal. Scripts get a clear refusal
/// (exit 2) before anything is spawned or connected.
fn need_terminal() {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        eprintln!("tuiui: needs a terminal (stdin is not a TTY); use tuiui start / tuiui launch from scripts");
        std::process::exit(2);
    }
}

/// How long any CLI socket read or write may block.
const IO_TIMEOUT: Duration = Duration::from_secs(3);

/// Give a CLI socket read and write timeouts so no subcommand can hang.
fn bound(s: &UnixStream) {
    let _ = s.set_read_timeout(Some(IO_TIMEOUT));
    let _ = s.set_write_timeout(Some(IO_TIMEOUT));
}

/// Reads that together end at a deadline. A read timeout alone starts again
/// with every byte, so a peer that trickles would never run into it.
struct Until {
    s: UnixStream,
    end: Instant,
}

impl std::io::Read for Until {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.s.set_read_timeout(Some(left.min(IO_TIMEOUT)))?;
        self.s.read(buf)
    }
}

/// A bad `--instance` is a usage error: one line, exit 2.
fn instance_error(e: String) -> ! {
    eprintln!("tuiui: {e}\nusage: tuiui --instance DIR [command]");
    std::process::exit(2);
}

/// Take `--instance DIR` out of `args` and select that instance. It stands
/// before any command, or right after `--daemon` / `--apphost`, which is how
/// those are spawned. Returns whether it was there; a bad one is refused, never
/// replaced by the default.
fn take_instance(args: &mut Vec<std::ffi::OsString>) -> bool {
    let server = args.first().is_some_and(|a| a == "--daemon" || a == "--apphost");
    let at = usize::from(server);
    if args.get(at).is_none_or(|a| a != "--instance") {
        return false;
    }
    let dir = tuiui::protocol::instance_arg(args.get(at + 1).map(|d| d.as_os_str()))
        .unwrap_or_else(|e| instance_error(e));
    tuiui::protocol::use_instance(dir);
    args.drain(at..at + 2);
    true
}

/// How this process was started, taken before anything changes it: the file it
/// runs, what was there, and the raw command line (argv 0 included).
struct Started {
    exe: PathBuf,
    id: Identity,
    argv: Vec<OsString>,
}

impl Started {
    /// `None` when the file cannot be named or read: the client then never
    /// replaces itself.
    fn record() -> Option<Started> {
        let exe = std::env::current_exe().ok()?;
        let id = Identity::of(&std::fs::metadata(&exe).ok()?);
        Some(Started { exe, id, argv: std::env::args_os().collect() })
    }

    /// After a reload: exec the file now at the remembered path, with the same
    /// command line and environment, when it is another build that runs.
    /// Returns only when this process is to carry on. Only the remembered path
    /// is ever run, never one named by the daemon or a socket. The caller has
    /// restored the terminal.
    fn exec_newer(&self, explicit_instance: bool) {
        let exe = self.exe.display();
        let now = std::fs::metadata(&self.exe).ok().map(|m| Identity::of(&m));
        match reexec::decide(self.id, now, || tuiui::same_as_running(&self.exe)) {
            Decision::Same => return,
            Decision::Missing => {
                tuiui::dbg_log(&format!("reexec: {exe} cannot be read; keeping this client"));
                return;
            }
            Decision::Other => {}
        }
        let dir = socket_dir();
        let instance = if explicit_instance { dir.to_str() } else { None };
        let out = self.exe.to_str().and_then(|p| run_capped(p, &reexec::probe_args(instance), PROBE_SECS));
        if !reexec::probe_ok(out.as_deref()) {
            tuiui::dbg_log(&format!("reexec: {exe} did not answer `version`; keeping this client"));
            return;
        }
        tuiui::dbg_log(&format!("reexec: replacing this client with {exe}"));
        let _ = std::io::stdout().flush();
        let e = execv(&self.exe, &self.argv);
        tuiui::dbg_log(&format!("reexec: could not exec {exe}: {e}; keeping this client"));
    }
}

/// How long the new file has to say its version.
const PROBE_SECS: u64 = 3;

/// `execv(2)`, which inherits the environment and changes nothing when it
/// fails (`CommandExt::exec` does not promise that). Returns only on failure.
fn execv(path: &Path, argv: &[OsString]) -> std::io::Error {
    let c = |s: &std::ffi::OsStr| CString::new(s.as_bytes());
    let path = c(path.as_os_str());
    let argv: Result<Vec<CString>, _> = argv.iter().map(|a| c(a)).collect();
    let (Ok(path), Ok(argv)) = (path, argv) else {
        return std::io::Error::from(std::io::ErrorKind::InvalidInput);
    };
    let mut ptrs: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    // SAFETY: `path` and every entry of `ptrs` are NUL-terminated strings that
    // outlive the call, and `ptrs` ends with a null pointer.
    unsafe { libc::execv(path.as_ptr(), ptrs.as_ptr()) };
    std::io::Error::last_os_error()
}

/// `tuiui tmux`, and the same when this program is named `tmux`. The words are
/// not tuiui flags: `--help` is tmux's.
fn tmux_main(args: &[std::ffi::OsString]) -> std::io::Result<()> {
    let args: Vec<String> = args
        .iter()
        .map(|a| {
            a.clone().into_string().unwrap_or_else(|bad| {
                eprintln!("tuiui: argument {bad:?} is not valid UTF-8");
                std::process::exit(2);
            })
        })
        .collect();
    let out = tuiui::tmux::args::run(&args);
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    stdout.write_all(out.out.as_bytes())?;
    stderr.write_all(out.err.as_bytes())?;
    stdout.flush()?;
    stderr.flush()?;
    std::process::exit(out.code);
}

fn run() -> std::io::Result<()> {
    let started = Started::record();
    // Raw arguments: `std::env::args()` panics on one that is not UTF-8.
    let os_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    // The program name `tmux` is the same command as `tuiui tmux`. Nothing installs that name.
    if os_args.first().is_some_and(|a| tuiui::tmux::args::program_is_tmux(a)) {
        return tmux_main(&os_args[1..]);
    }
    let mut args: Vec<std::ffi::OsString> = os_args.into_iter().skip(1).collect();
    let explicit = take_instance(&mut args);
    let mut args = args.into_iter().map(|a| {
        a.into_string().unwrap_or_else(|a| {
            eprintln!("tuiui: argument {a:?} is not valid UTF-8");
            std::process::exit(2);
        })
    });
    let cmd = args.next();
    let rest: Vec<String> = args.collect();
    // Before anything else: help never runs a command, and a command that is
    // not in the table does not exist.
    if let Some(name) = cmd.as_deref() {
        if matches!(name, "--help" | "-h" | "help") {
            no_words("help", &rest);
            return print_lines(&[clihelp::overview()]);
        }
        let Some(c) = clihelp::find(name) else {
            eprintln!("tuiui: unknown command '{name}' (try: {}, --instance DIR <command>, --help)", clihelp::names());
            std::process::exit(2);
        };
        // What follows `tmux` is a tmux command line, including `--help` and `-h`.
        if name != "tmux" && clihelp::wants_help(name, &rest) {
            return print_lines(&[clihelp::text(c)]);
        }
        if matches!(name, "--daemon" | "--apphost" | "reload" | "tile") {
            no_words(name, &rest);
        }
    }
    match cmd.as_deref() {
        Some("--daemon") => server_exit(tuiui::daemon::run()),
        Some("--apphost") => server_exit(tuiui::apphost::server::run()),
        Some("--version") | Some("-V") | Some("version") => {
            // `--version`, `-V` and `version` take only `--json`; anything
            // else is a usage error, exit 2, before any socket or terminal work.
            if rest.iter().any(|a| a.as_str() != "--json") {
                eprintln!("usage: tuiui version [--json]");
                std::process::exit(2);
            }
            version(rest.iter().any(|a| a == "--json"))
        }
        // The installed service always runs the default instance.
        Some("service") if explicit => instance_error("service does not take --instance".into()),
        Some("start") => start(&rest),
        Some("kill") => kill(&rest),
        Some("kill-app") => kill_app(&rest),
        Some("wait") => wait_cmd(&rest),
        Some("ps") => ps(&rest),
        Some("text") => text(&rest),
        Some("capture") => capture(&rest),
        Some("restart") => restart(&rest),
        Some("send") => send_input(&rest),
        Some("view") => match tuiui::viewer::parse_args(&rest) {
            Ok(opts) => {
                need_terminal();
                std::process::exit(tuiui::viewer::run(opts)?)
            }
            Err(e) => {
                eprintln!("tuiui view: {e}");
                std::process::exit(2);
            }
        },
        Some("open") => match tuiui::open_mode::parse_mode(&with_cmd("open", &rest)) {
            Some((spawn, takeover)) => {
                need_terminal();
                attach(spawn, takeover, started.as_ref(), explicit)
            }
            None => {
                eprintln!("usage: tuiui open");
                std::process::exit(2);
            }
        },
        Some("attach") => match tuiui::open_mode::parse_mode(&with_cmd("attach", &rest)) {
            Some((spawn, takeover)) => {
                need_terminal();
                attach(spawn, takeover, started.as_ref(), explicit)
            }
            None => {
                eprintln!("usage: tuiui attach [--takeover|-d]");
                std::process::exit(2);
            }
        },
        Some("reload") => reload(),
        Some("service") => service(&rest),
        Some("places") => places(&rest),
        Some("launch") => launch(&rest),
        Some("seat") => cli_seat::run(&rest),
        Some("store") => cli_store::run(&rest),
        Some("tile") => ctl(&tuiui::session::ClientMsg::TileAll),
        Some("theme") => match rest.as_slice() {
            [name] if !name.starts_with('-') => ctl(&tuiui::session::ClientMsg::SetTheme(name.clone())),
            _ => {
                eprintln!("usage: tuiui theme <{}>", tuiui::theme::PRESETS.join("|"));
                std::process::exit(2);
            }
        },
        Some("msg") => match rest.as_slice() {
            [json] => match serde_json::from_str::<tuiui::session::ClientMsg>(json) {
                // These answer a question on somebody's screen, or need none.
                Ok(msg) if msg.ends_apps() => {
                    eprintln!("tuiui msg: nothing was stopped; use `tuiui kill` or `tuiui kill-app <app>`, which ask first");
                    std::process::exit(2);
                }
                Ok(msg) => ctl(&msg),
                Err(e) => {
                    eprintln!("tuiui msg: not a valid ClientMsg: {e}");
                    std::process::exit(2);
                }
            },
            _ => {
                eprintln!("usage: tuiui msg '<ClientMsg JSON>'  e.g.  tuiui msg '\"MaximizeFocused\"'");
                std::process::exit(2);
            }
        },
        Some("tmux") => tmux_main(&rest.iter().map(std::ffi::OsString::from).collect::<Vec<_>>()),
        // In the table but not above: a mistake in this file, and nothing runs.
        Some(other) => usage_exit(&clihelp::unexpected(other, other)),
        None => {
            need_terminal();
            attach(true, false, started.as_ref(), explicit)
        }
    }
}

/// `tuiui launch [--place <id>] [--cwd DIR] [--name NAME] [--json] <command> [args...]`:
/// open an app window in the running desktop and report the new app id.
/// Needs no attached client and never touches the terminal.
fn launch(rest: &[String]) -> std::io::Result<()> {
    let cur = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    let la = match tuiui::launchargs::parse_launch_args(rest, &cur) {
        Ok(la) => la,
        Err(e) => {
            eprintln!("tuiui launch: {e}");
            std::process::exit(2);
        }
    };
    match launch_app(&la) {
        Ok(l) if la.json => put_line(&serde_json::json!({"app": l.app, "pid": l.pid, "name": l.name}).to_string()),
        Ok(l) => put_line(&format!("launched app {}", l.app)),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

const NO_DAEMON: &str = "tuiui: no daemon running (start it with `tuiui`)";

/// The app a launch opened.
struct Launched {
    app: u64,
    pid: Option<u32>,
    name: String,
}

/// A token `tuiui launch` puts on its `Launch` so the desktop can say which app
/// it opened even when the program exits at once. Random enough per launch: the
/// nanosecond clock, the process id and a counter, hex-encoded. No dependency,
/// and the desktop only ever matches this exact string back to the launch it
/// stored.
fn launch_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mixed = nanos ^ ((std::process::id() as u64) << 32) ^ (seq.wrapping_mul(0x9E3779B97F4A7C15));
    format!("{mixed:016x}")
}

/// One answer to a `LaunchResult` token question.
#[derive(Clone)]
enum LaunchAnswer {
    /// The desktop opened this app (it may already have exited: a fast program).
    App { app: u64, pid: Option<u32> },
    /// The desktop could not spawn it (no such program, bad cwd, ...).
    Error(String),
    /// The desktop has the launch but has not opened it in an app server yet.
    Waiting,
}

/// What one `LaunchResult` probe found.
enum Probe {
    /// A real answer: the app, the spawn error, or still waiting.
    Answered(LaunchAnswer),
    /// The desktop closed the connection without an answer: it predates this
    /// feature (it rejects the unknown line) and today's diff must be used.
    Closed,
    /// The connection is still open but nothing came back yet: a new desktop
    /// that is slow (loaded machine), so keep waiting.
    Pending,
}

/// Ask the running desktop about one launch token, on its own control connection.
/// `Answered(_)` is a real answer; `Closed` means the desktop does not know the
/// request (it is older than this and closed the connection); `Pending` means it
/// has not answered yet and is still there. Only `Closed` triggers the old
/// before/after diff, so a slow-but-new desktop is never mistaken for an old one
/// (which used to report another launch's app under load).
fn probe_launch_result(token: &str) -> std::io::Result<Probe> {
    let mut s = UnixStream::connect(tuiui::protocol::daemon_ctl_path())?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(1200)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(1200)));
    let mut buf = serde_json::to_vec(&tuiui::session::ClientMsg::LaunchResult { token: token.to_string() })
        .map_err(std::io::Error::other)?;
    buf.push(b'\n');
    s.write_all(&buf)?;
    let _ = s.shutdown(std::net::Shutdown::Write);
    let mut line = String::new();
    use std::io::Read;
    match s.read_to_string(&mut line) {
        // Nothing at all and the peer is gone: it does not know the request.
        Ok(0) => return Ok(Probe::Closed),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut || e.kind() == std::io::ErrorKind::WouldBlock => {
            return Ok(Probe::Pending);
        }
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(Probe::Closed),
        Err(e) => return Err(e),
    }
    let v: serde_json::Value = serde_json::from_str(line.trim()).map_err(std::io::Error::other)?;
    let answer = if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
        LaunchAnswer::Error(e.to_string())
    } else if v.get("waiting").and_then(|w| w.as_bool()).unwrap_or(false) {
        LaunchAnswer::Waiting
    } else if let Some(app) = v.get("app").and_then(|a| a.as_u64()) {
        let pid = v.get("pid").and_then(|p| p.as_u64()).map(|p| p as u32);
        LaunchAnswer::App { app, pid }
    } else {
        // An answer with neither error, waiting nor app: treat as still working.
        LaunchAnswer::Waiting
    };
    Ok(Probe::Answered(answer))
}

/// Wait until the window the launch opened carries its launch name in the app
/// host, so a script can `launch --name x` and then `send x` straight away.
/// A program that exited before it could be named needs no name: return at once.
/// Bounded so a stuck window still answers.
fn await_named(app: u64, name: &str) -> bool {
    let named = |apps: &[tuiui::apphost::AppListEntry]| {
        apps.iter()
            .any(|a| a.app == app && tuiui::session::decode_window_meta(&a.meta).is_some_and(|m| m.group == name))
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut have = query_app_list().map(|l| named(&l.apps)).unwrap_or(false);
    while !have && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        // Gone (exited, or the app server is being replaced): there is no name
        // left to wait for, and the launch itself still succeeded.
        match query_app_list() {
            Ok(l) => {
                match l.apps.iter().find(|a| a.app == app) {
                    None => return false,
                    Some(a) if !a.alive => return false,
                    Some(_) => {}
                }
                have = named(&l.apps);
            }
            // App server gone: the desktop will open it in the next one; the
            // number is still the answer.
            Err(_) => return false,
        }
    }
    have
}

/// Open an app window in the running desktop and report the new app id.
/// Waits until it can be addressed by its launch name when possible.
fn launch_app(la: &tuiui::launchargs::LaunchArgs) -> Result<Launched, String> {
    use tuiui::session::ClientMsg;
    let base = la.command.rsplit('/').next().unwrap_or(&la.command).to_string();
    let (name, command, args) = match &la.place {
        None => (la.name.clone().unwrap_or(base), la.command.clone(), la.args.clone()),
        Some(place) => {
            let cfg = tuiui::config::Config::load();
            let Some(template) = cfg.remote_launch else {
                return Err("tuiui launch --place: `remote_launch` is not set in config.toml".into());
            };
            let Some((program, pargs)) = tuiui::places::remote_argv(&template, place, &la.command, &la.args) else {
                return Err("tuiui launch --place: invalid place id or empty `remote_launch`".into());
            };
            tuiui::dbg_log(&format!("launch --place {place}: {program}, {} arguments", pargs.len()));
            (la.name.clone().unwrap_or_else(|| format!("{base} @ {place}")), program, pargs)
        }
    };
    // Fail fast, with the usual wording, when no daemon answers.
    match UnixStream::connect(tuiui::protocol::daemon_ctl_path()) {
        Ok(s) => bound(&s),
        Err(_) => return Err(NO_DAEMON.into()),
    }
    // No app server: the last one ended, and its apps with it. The daemon keeps
    // the launch and starts the next one for it, so send it all the same.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let before = loop {
        match query_app_list() {
            Ok(l) => break Some(l.apps),
            Err(e) if !e.no_host() && !e.ended() => return Err(e.to_string()),
            Err(_) if std::time::Instant::now() >= deadline => break None,
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let away = before.is_none();
    let before = before.unwrap_or_default();
    // A given name is the app's address, so two running apps never share one.
    if la.name.is_some() {
        if let Some(a) = tuiui::pslist::app_targets(&before).iter().find(|a| a.alive && a.launch_name == name) {
            return Err(format!("tuiui launch: app {} already has the launch name {name}; pick another --name", a.id));
        }
    }
    let known: std::collections::HashMap<u64, Option<u32>> = before.iter().map(|a| (a.app, a.pid)).collect();
    let cwd = la.cwd.as_ref().map(|p| p.to_string_lossy().to_string());
    tuiui::dbg_log(&format!("launch: name={name} cmd={command} cwd={cwd:?} max={}", la.maximized));
    // A token tells the desktop which app this launch opened, so it does not
    // have to diff the app list: a program that exits at once is still named,
    // and two launches at once never report each other.
    let token = launch_token();
    let msg = ClientMsg::Launch {
        name: name.clone(),
        command: command.clone(),
        args,
        cwd,
        maximized: la.maximized,
        answers: la.answers.clone(),
        answer_timeout: la.answer_timeout,
        token: Some(token.clone()),
    };
    if !send_control(&msg).map_err(|e| format!("tuiui: {e}"))? {
        return Err(NO_DAEMON.into());
    }
    // Ask the desktop for the result. Wait for it for as long as this launch may
    // take: a new desktop that is slow to answer (loaded machine) is not an old
    // desktop, and only a desktop that CLOSES the connection without answering
    // (it predates this feature) falls back to today's before/after diff. Falling
    // back on a short silence used to let a slow desktop answer with another
    // launch's app, so two launches at once could report each other.
    let limit = if away { 10 } else { 5 };
    let deadline = std::time::Instant::now() + Duration::from_secs(limit);
    loop {
        match probe_launch_result(&token).map_err(|e| format!("tuiui launch: {e}"))? {
            Probe::Answered(LaunchAnswer::App { app, pid }) => {
                // The app number is the desktop's, not a diff. Wait for the name
                // (so `launch --name x` then `send x` works) unless the app
                // already exited, in which case there is no name to wait for.
                if !await_named(app, &name) {
                    tuiui::dbg_log(&format!("launch: app {app} has no name {name:?} yet, or has ended"));
                }
                return Ok(Launched { app, pid, name });
            }
            Probe::Answered(LaunchAnswer::Error(e)) => return Err(e),
            // Still working (waiting for an app server, or slow): keep waiting.
            Probe::Answered(LaunchAnswer::Waiting) | Probe::Pending => {}
            Probe::Closed => {
                // The desktop does not know the request: today's behaviour.
                return launch_old_diff(&name, &command, &known, away, limit, deadline);
            }
        }
        if std::time::Instant::now() >= deadline {
            // No guess from the app list here: it could name the app of another
            // launch, and it would wait the whole limit a second time.
            return Err(format!("tuiui launch: the desktop did not say within {limit}s which app it opened. It may still open; look with `tuiui ps` before you launch it again"));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Today's before/after diff, used when the desktop does not answer a launch
/// token (it predates this feature). Kept as it was: the same limits and the
/// same race under simultaneous launches.
fn launch_old_diff(
    name: &str,
    command: &str,
    known: &std::collections::HashMap<u64, Option<u32>>,
    mut away: bool,
    limit: u64,
    deadline: std::time::Instant,
) -> Result<Launched, String> {
    let same_cmd = |a: &str| a == command || a.rsplit('/').next() == command.rsplit('/').next();
    let named = |a: &tuiui::apphost::AppListEntry| {
        tuiui::session::decode_window_meta(&a.meta).is_some_and(|m| m.group == name)
    };
    loop {
        let now = match query_app_list() {
            Ok(l) => l.apps,
            // The app server ended or is being replaced: the desktop opens the
            // app in the next one, which counts its apps from 1 again.
            Err(e) => {
                away = true;
                if std::time::Instant::now() >= deadline {
                    return Err(format!("{e}\ntuiui launch: the app opens as soon as the app server is back; do not launch it again"));
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let is_new = |a: &tuiui::apphost::AppListEntry| known.get(&a.app).is_none_or(|pid| away && *pid != a.pid);
        let fresh: Vec<_> = now.iter().filter(|a| is_new(a)).collect();
        let found = if away {
            fresh.iter().find(|a| named(a))
        } else {
            fresh.iter().find(|a| same_cmd(&a.cmd)).or(if fresh.len() == 1 { fresh.first() } else { None })
        };
        if let Some(app) = found {
            let id = app.app;
            let is_named = |apps: &[tuiui::apphost::AppListEntry]| apps.iter().any(|a| a.app == id && named(a));
            let meta_deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut have = is_named(&now);
            while !have && std::time::Instant::now() < meta_deadline {
                std::thread::sleep(Duration::from_millis(50));
                have = is_named(&query_app_list().map_err(|e| e.to_string())?.apps);
            }
            if !have {
                tuiui::dbg_log(&format!("launch: app {id} not yet named {name:?} after 3s"));
            }
            return Ok(Launched { app: id, pid: app.pid, name: name.to_string() });
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("tuiui launch: no new app appeared within {limit}s (is the command valid? If the app server is just being replaced, the app still opens)"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Send one control message to the running daemon (used by `tuiui launch/tile/
/// theme/msg` — and by the desktop assistant to drive the UI).
fn ctl(msg: &tuiui::session::ClientMsg) -> std::io::Result<()> {
    if send_control(msg)? {
        put_line("tuiui: sent")?;
    } else {
        eprintln!("tuiui: no daemon running (start it with `tuiui`)");
        std::process::exit(1);
    }
    Ok(())
}

/// If `TERM` names a terminal with no terminfo entry (e.g. `xterm-kitty` or
/// `foot` inside a container), fall back to `xterm-256color` for this process
/// before spawning anything, so crossterm/raw mode never errors out with an
/// "unsuitable terminal" style failure. The original TERM is preserved in
/// `TUIUI_ORIG_TERM` so capability detection (kitty graphics) still sees the
/// real terminal. The spawned daemon inherits the adjusted environment.
fn apply_term_fallback() {
    let env: Vec<(String, String)> = std::env::vars().collect();
    let term = std::env::var("TERM").ok();
    let has = term
        .as_deref()
        .map(|t| tuiui::terminfo::terminfo_exists(t, &env))
        .unwrap_or(false);
    if let Some(orig) = tuiui::terminfo::term_fallback(term.as_deref(), has) {
        std::env::set_var("TUIUI_ORIG_TERM", &orig);
        std::env::set_var("TERM", "xterm-256color");
        tuiui::dbg_log(&format!("term: no terminfo for {orig}, using xterm-256color"));
    }
}

/// Connect to the daemon and run a client. If `spawn_if_missing`, start a daemon
/// first when none is running. On a `ClientExit::Reload`, waits for the old
/// daemon socket to drop, moves to a newer file at the path it was started from
/// ([`Started::exec_newer`]) or loops to spawn/connect a fresh daemon.
fn attach(spawn_if_missing: bool, takeover: bool, started: Option<&Started>, explicit_instance: bool) -> std::io::Result<()> {
    apply_term_fallback();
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
                // `client::run` has returned, so the terminal is restored.
                if let Some(s) = started {
                    s.exec_newer(explicit_instance);
                }
                continue;
            }
        }
    }
}

/// The person chose **Install mosh and connect** and mosh works: only now is a
/// saved "always use ssh" taken back, so that a "no" does not lose it.
fn keep_mosh(spec: &tuiui::systems::SwitchSpec) {
    if spec.offer_mosh {
        let msg = tuiui::session::ClientMsg::MoshWorks { name: spec.name.clone(), host: spec.host.clone(), port: spec.port };
        if let Err(e) = send_control(&msg) {
            tuiui::dbg_log(&format!("switch: could not keep that mosh works: {e}"));
        }
    }
}

/// Switch to a remote system: the setup script if it is new, then mosh or ssh
/// (see [`tuiui::mosh`]), with inherited stdio so password and host-key prompts
/// are fully interactive. The setup password (if any) is passed via the
/// `SSHPASS` env var — never on a command line and never written anywhere.
fn run_switch(spec: &tuiui::systems::SwitchSpec) {
    println!(
        "tuiui: switching to {} ({}{}){}…",
        tuiui::mosh::plain(&spec.name),
        tuiui::mosh::plain(&spec.host),
        spec.port.map(|p| format!(":{p}")).unwrap_or_default(),
        if spec.setup { " — first-time setup" } else { "" },
    );
    tuiui::dbg_log(&format!(
        "switch: name={} host={} port={:?} theme={:?} setup={} password={} ssh_only={}",
        spec.name, spec.host, spec.port, spec.theme, spec.setup,
        if spec.password.is_some() { "yes (via SSHPASS)" } else { "no" },
        spec.ssh_only,
    ));
    // With TUIUI_DEBUG set, show exactly what will run (the password is never
    // embedded in a script) and mirror it to ~/tuiui-debug.log.
    let debug = std::env::var_os("TUIUI_DEBUG").is_some();
    let set_up = if spec.setup {
        let script = tuiui::systems::setup_script(spec);
        if debug {
            eprintln!("tuiui: setup script:\n{script}");
        }
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(&script);
        if let Some(pw) = &spec.password {
            cmd.env("SSHPASS", pw);
        }
        Some(cmd.status())
    } else {
        None
    };
    let ended = match set_up {
        Some(Ok(status)) if !status.success() => Ok(status),
        Some(Err(e)) => Err(e),
        _ => {
            if debug {
                eprintln!("tuiui: attach script, if it goes over ssh:\n{}", tuiui::systems::attach_script(spec, "ssh"));
            }
            let truecolor = tuiui::terminal::Caps::detect().truecolor;
            tuiui::mosh::connect(spec, &Default::default(), truecolor, &mut tuiui::mosh::AtTerminal { uses_mosh: keep_mosh })
        }
    };
    match ended {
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
            tuiui::dbg_log(&format!("switch: could not run sh/ssh/mosh: {e}"));
            eprintln!("tuiui: could not connect: {e}");
        }
    }
    // Give the user a beat to read any setup/ssh output before tuiui's
    // alternate screen swallows it on re-attach.
    if spec.setup {
        println!("tuiui: re-attaching to the local session in 3s… (Ctrl-C to stay in the shell)");
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// Spawn the daemon fully detached: its own session (`setsid`, which also
/// makes it a new process group leader and drops any controlling TTY), with
/// stdin/stdout/stderr on /dev/null. It survives the client exiting, SSH
/// disconnects and terminal hangups.
///
/// The spawn is serialised with `SpawnLock`: a `tuiui start` racing a bare
/// `tuiui` both see no daemon, but only one spawns. The lock is held until the
/// control socket answers (or the deadline passes), so the loser re-checks
/// `attach_status()` under the lock and spawns nothing.
fn spawn_daemon() -> std::io::Result<()> {
    spawn_daemon_sized(None).map(|_| ())
}

/// What a serialised spawn attempt did.
#[derive(Debug, PartialEq)]
enum Spawned {
    /// This process spawned the daemon and it is fully up.
    Started,
    /// Another spawner won the lock race; its daemon already answers.
    AlreadyRunning,
    /// This process spawned the daemon and it answers, but the apphost was
    /// not listening by the deadline. The daemon is running.
    ApphostSlow,
}

/// [`spawn_daemon`] with an optional provisional desktop size ("COLSxROWS"),
/// handed to the daemon in `TUIUI_HEADLESS_SIZE` (beats the config key).
/// Errors name what failed: the spawn lock, the spawn itself, or the daemon
/// never answering within the deadline.
fn spawn_daemon_sized(size: Option<&str>) -> std::io::Result<Spawned> {
    let _lock = SpawnLock::take()?;
    if attach_status().is_some() {
        // Another spawner won the race while we waited for the lock.
        return Ok(Spawned::AlreadyRunning);
    }
    let exe = tuiui::own_exe()?;
    tuiui::dbg_log(&format!("daemon: spawning {} --daemon --instance {}", exe.display(), socket_dir().display()));
    let mut cmd = std::process::Command::new(exe);
    if let Some(sz) = size {
        cmd.env("TUIUI_HEADLESS_SIZE", sz);
    }
    cmd.args(server_argv("--daemon", &socket_dir()))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches no Rust state; it runs
    // in the forked child before exec. Failure (already a group leader) is
    // not fatal, so its result is ignored.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
        .map_err(|e| std::io::Error::new(e.kind(), format!("could not spawn the daemon: {e}")))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if attach_status().is_some() {
            // The control socket answers before the apphost is listening;
            // wait for it so scripts can `ps`/`launch` right after `start`.
            return Ok(if wait_apphost(deadline) {
                Spawned::Started
            } else {
                Spawned::ApphostSlow
            });
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "daemon did not answer on the control socket within 5s (see ~/tuiui-debug.log)",
    ))
}

/// `tuiui start [--json]`: start the daemon with no terminal and no attach,
/// like `tmux new -d`. Idempotent. Readiness is judged on the control socket
/// (`attach_status`), never by connecting to the main socket, which the daemon
/// would treat as a client attach. The spawn is serialised with `SpawnLock`, so
/// a `tuiui start` racing another spawner (both seeing no daemon) cannot spawn
/// two daemons; the loser reports "already running". Once the daemon is up it
/// starts the saved seats, also when it was already running.
fn start(rest: &[String]) -> std::io::Result<()> {
    let mut json = false;
    let mut size: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--json" => json = true,
            "--size" => {
                i += 1;
                let v = rest.get(i).map(String::as_str).unwrap_or("");
                if tuiui::config::parse_size(v).is_none() {
                    eprintln!("tuiui start: --size wants COLSxROWS (cols 40-1000, rows 10-500), e.g. 200x50");
                    std::process::exit(2);
                }
                size = Some(v.to_string());
            }
            f => {
                eprintln!("tuiui start: unknown argument {f}\nusage: tuiui start [--size COLSxROWS] [--json]");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let (store, seats) = cli_seat::load_or_exit();
    // `print_lines`, not `put_line`: a closed pipe must not end the process
    // before the seats are up.
    let say = |started: bool, text: &str| -> std::io::Result<()> {
        if json {
            print_lines(&[format!("{{\"started\":{started},\"running\":true}}")])
        } else {
            print_lines(&[text.to_string()])
        }
    };
    let note_size = |size: &Option<String>| {
        if size.is_some() && !json {
            let _ = print_lines(&["tuiui: --size applies only to a fresh start (run `tuiui kill` first)".to_string()]);
        }
    };
    tuiui::comeback::forget(&socket_dir());
    if attach_status().is_some() {
        say(false, "tuiui: already running")?;
        note_size(&size);
        // Also without a saved seat: one that was stopped comes back here.
        if !wait_apphost(Instant::now()) {
            cli_seat::need_host().map_err(std::io::Error::other)?;
        }
        return start_seats(&store, &seats);
    }
    match spawn_daemon_sized(size.as_deref()) {
        Ok(Spawned::Started) => say(true, "tuiui: started")?,
        Ok(Spawned::ApphostSlow) => {
            // The daemon is up; only the apphost wait ran out. Not a failure.
            eprintln!("tuiui: daemon started but the app server is not ready yet; retry in a moment");
            say(true, "tuiui: started")?;
        }
        Ok(Spawned::AlreadyRunning) => {
            say(false, "tuiui: already running")?;
            note_size(&size);
        }
        Err(e) => {
            tuiui::dbg_log(&format!("start: failed: {e}"));
            eprintln!("tuiui: start failed: {e}");
            std::process::exit(1);
        }
    }
    start_seats(&store, &seats)
}

/// The last step of `tuiui start`. The daemon is up whatever happens here; exit
/// 1 says that a seat is not.
fn start_seats(store: &tuiui::seats::Store, seats: &tuiui::seats::Seats) -> std::io::Result<()> {
    match cli_seat::start_enabled(store, seats) {
        Ok(true) => Ok(()),
        Ok(false) => std::process::exit(1),
        Err(e) => Err(std::io::Error::other(format!("the daemon is running, but not every seat was started: {e}"))),
    }
}

/// Advisory lock serialising daemon spawns. Lives as `spawn.lock` in the
/// private socket dir. It is held from the spawn decision until the control
/// socket answers (or the deadline passes), so a `tuiui start` racing a bare
/// `tuiui` both see no daemon, but only one spawns: the loser re-checks
/// `attach_status()` under the lock and spawns nothing. `flock` locks die with
/// their process (the fd closes), so there are no stale locks after a crash.
struct SpawnLock {
    _file: std::fs::File,
}

/// How long a spawner waits for another spawner's lock before giving up.
const SPAWN_LOCK_WAIT: Duration = Duration::from_secs(6);

impl SpawnLock {
    /// Take the lock with a non-blocking `flock` retried until
    /// [`SPAWN_LOCK_WAIT`], so a stuck holder can never hang a loser forever.
    fn take() -> std::io::Result<Self> {
        let dir = tuiui::protocol::socket_dir();
        tuiui::protocol::ensure_private_dir(&dir)
            .map_err(|e| std::io::Error::new(e.kind(), format!("could not prepare the socket dir: {e}")))?;
        let path = dir.join("spawn.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| std::io::Error::new(e.kind(), format!("could not open the spawn lock: {e}")))?;
        let deadline = std::time::Instant::now() + SPAWN_LOCK_WAIT;
        loop {
            // SAFETY: `flock` touches no Rust state.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(SpawnLock { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::WouldBlock {
                return Err(std::io::Error::new(err.kind(), format!("could not take the spawn lock: {err}")));
            }
            if std::time::Instant::now() >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("timed out after {}s waiting for another tuiui to finish starting the daemon", SPAWN_LOCK_WAIT.as_secs()),
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for SpawnLock {
    fn drop(&mut self) {
        let _ = unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Wait (until `deadline`) for the apphost socket to accept connections.
fn wait_apphost(deadline: std::time::Instant) -> bool {
    loop {
        if UnixStream::connect(tuiui::protocol::apphost_socket_path()).is_ok() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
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
    bound(stream);
    stream.write_all(bytes)?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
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
    Ok(send_control_pid(msg)?.0)
}

/// `send_control`, with the pid of the daemon that got the message on its
/// control socket (`None` when the system cannot tell).
fn send_control_pid(msg: &tuiui::session::ClientMsg) -> std::io::Result<(bool, Option<libc::pid_t>)> {
    let mut buf = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    buf.push(b'\n');
    let mut reached = false;
    let mut pid = None;
    if let Ok(mut s) = UnixStream::connect(tuiui::protocol::daemon_ctl_path()) {
        pid = tuiui::peercred::peer_pid(&s);
        let _ = send_and_drain(&mut s, &buf);
        reached = true;
    }
    // Only an UNATTACHED daemon (blocked in accept) needs the poke. While a
    // client is attached the control thread already has the message, and a
    // poke would sit in the accept queue until that client detaches — then be
    // served as if it were a client, re-applying the message.
    let delivered = reached;
    let attached = if reached { attach_status() } else { None };
    if attached != Some(true) {
        if let Ok(mut s) = UnixStream::connect(socket_path()) {
            // Best-effort wake poke: close without draining so we don't block
            // when the daemon is busy. Once the control socket has the message
            // the poke must carry NOTHING: one wake can drain several queued
            // messages, and a later poke then gets served as a client, which
            // re-applied the message it carried (a headless `tuiui launch` x5
            // gave 6 apps). An empty poke served as a client is just an EOF.
            // Only a daemon with no control socket gets the message this way.
            bound(&s);
            if !delivered {
                let _ = s.write_all(&buf);
            }
            let _ = s.shutdown(std::net::Shutdown::Write);
            reached = true;
        }
    }
    Ok((reached, pid))
}

/// Ask the daemon's control socket whether a desktop client is attached.
/// `None` when no daemon answers (none running, or one that predates the
/// `AttachStatus` query).
fn attach_status() -> Option<bool> {
    daemon_status().1
}

/// `attach_status`, with the pid of the process that holds the control socket.
/// The pid is there also when that process does not answer; it is `None` when
/// nothing listens, or when the system cannot tell.
fn daemon_status() -> (Option<libc::pid_t>, Option<bool>) {
    match UnixStream::connect(tuiui::protocol::daemon_ctl_path()) {
        Ok(s) => (tuiui::peercred::peer_pid(&s), ask_attached(s)),
        Err(_) => (None, None),
    }
}

fn ask_attached(mut s: UnixStream) -> Option<bool> {
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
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
    let (reached, old) = send_control_pid(&tuiui::session::ClientMsg::Reload)?;
    if !reached {
        eprintln!("tuiui: no daemon running (start it with `tuiui`)");
        std::process::exit(1);
    }
    // An attached client respawns the daemon on its own. Headless (`tuiui
    // start`, agent seats) nobody would. Deciding up front from
    // `attach_status` is unreliable (a wake poke briefly reads as attached),
    // so wait for the old daemon to exit, give a client a moment to bring
    // the new one up, and respawn it ourselves if nobody did.
    // A client can do that within a few milliseconds, so the moment without a
    // daemon is easily missed: another process on the socket also means that
    // the old one is gone. Without a pid, only the answers count.
    let until = |up: bool, d: Duration| {
        let reached = || {
            let (pid, answer) = daemon_status();
            let still_old = pid.is_some() && pid == old;
            if up {
                answer.is_some() && !still_old
            } else {
                !still_old && (answer.is_none() || (pid.is_some() && old.is_some()))
            }
        };
        let deadline = std::time::Instant::now() + d;
        loop {
            if reached() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    if !until(false, Duration::from_secs(5)) {
        eprintln!("tuiui: the daemon did not exit for the reload within 5s");
        std::process::exit(1);
    }
    if !until(true, Duration::from_millis(1500)) {
        tuiui::dbg_log("reload: no client respawned the daemon, respawning it");
        if let Err(e) = spawn_daemon() {
            eprintln!("tuiui: the daemon is down after the reload and could not be respawned ({e}); start it with `tuiui start` (apps are still running)");
            std::process::exit(1);
        }
        if !until(true, Duration::from_secs(5)) {
            eprintln!("tuiui: the daemon is down after the reload (no daemon within 5s); start it with `tuiui start` (apps are still running, see ~/tuiui-debug.log)");
            std::process::exit(1);
        }
    }
    put_line("tuiui: reloaded")?;
    Ok(())
}

/// Stop a running daemon and wait until it is gone, for `tuiui service`, which
/// has stopped the app server under it.
fn end_daemon() {
    if attach_status().is_none() {
        return;
    }
    // Whoever ran `tuiui service` has confirmed it, or nothing ran.
    let daemon = UnixStream::connect(tuiui::protocol::daemon_ctl_path()).ok().and_then(|s| tuiui::stopnote::Run::behind(&s));
    if let Err(e) = tuiui::stopnote::write(&socket_dir(), &daemon.into_iter().collect::<Vec<_>>()) {
        eprintln!("tuiui: the old daemon can not be stopped: {e}");
    }
    let _ = send_control(&tuiui::session::ClientMsg::Shutdown);
    let deadline = Instant::now() + Duration::from_secs(5);
    while attach_status().is_some() {
        if Instant::now() >= deadline {
            eprintln!("tuiui: the old daemon did not exit within 5s; run `tuiui kill`, then `tuiui start`");
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A usage error: nothing was done, exit 2.
fn usage_exit(text: &str) -> ! {
    let _ = writeln!(std::io::stderr(), "{text}");
    std::process::exit(2);
}

/// Refuse every word after a command that takes none.
fn no_words(cmd: &str, rest: &[String]) {
    if let Some(a) = rest.first() {
        usage_exit(&clihelp::unexpected(cmd, a));
    }
}

/// `--confirm` and `--json` out of the words of a command that stops apps.
fn take_stop(cmd: &str, args: &[String]) -> stopask::Taken {
    stopask::take(args).unwrap_or_else(|e| usage_exit(&format!("tuiui {cmd}: {e}")))
}

/// Where this command runs: in one of `apps`, in another tuiui app, or in none.
/// The parents say it, and the session, for a process whose parent has ended.
/// App servers older than this build are recognised too, so no variable is read.
fn caller(apps: &[tuiui::apphost::AppListEntry]) -> Caller {
    let mut at = tuiui::procs::proc(std::process::id());
    let sid = at.map_or(0, |p| p.sid);
    for _ in 0..64 {
        let Some(p) = at else { break };
        if let Some(a) = apps.iter().find(|a| a.alive && a.pid == Some(p.pid)) {
            return Caller::App(a.app);
        }
        if tuiui::procs::argv(p.pid).get(1).is_some_and(|a| a == "--apphost") {
            return Caller::OtherApp;
        }
        at = tuiui::procs::proc(p.ppid);
    }
    let own = apps.iter().find(|a| a.alive && sid != 0 && a.pid == Some(sid));
    own.map_or(Caller::Outside, |a| Caller::App(a.app))
}

/// Whether `tuiui-seats.service` runs this command, and not somebody inside an
/// app of the desktop that the unit started.
fn run_by_seats_unit() -> bool {
    tuiui::service::in_seats_unit() && matches!(caller(&[]), Caller::Outside)
}

/// What `cmd args` would end: the running ones of `apps` that `ends` picks.
fn stop_plan(cmd: &'static str, args: &[String], list: Result<&AppList, String>, ends: impl Fn(u64) -> bool) -> Plan {
    let apps = list.as_ref().map_or(&[][..], |l| &l.apps);
    let caller = caller(apps);
    let rows = ps_rows(apps, &tuiui::pslist::Probe::new());
    let run = list.as_ref().map_or((None, None), |l| (l.server.pid, l.server.started));
    let sessions = rows.into_iter().filter(|r| r.alive && ends(r.id)).map(|r| Session {
        caller: caller == Caller::App(r.id),
        id: r.id,
        name: r.launch_name,
        cmd: r.cmd.rsplit('/').next().unwrap_or(&r.cmd).to_string(),
        pid: r.pid,
        started: r.started,
        state: r.state.as_str(),
    });
    Plan {
        cmd,
        args: args.to_vec(),
        program: std::env::args_os().next().map_or("tuiui".into(), |a| a.to_string_lossy().into_owned()),
        instance: socket_dir().display().to_string(),
        names_instance: !cmd.starts_with("service"),
        server: false,
        run,
        daemon: (None, None),
        caller,
        sessions: list.as_ref().map(|_| sessions.collect()).map_err(Clone::clone),
    }
}

/// Ask before `look`'s plan is carried out. Returns the plan once it is
/// confirmed, by the code or by a person in this terminal, and logged; `None`
/// when there is nothing to end. Otherwise the process ends here, with nothing done.
fn ask_stop(taken: &stopask::Taken, look: impl Fn() -> std::io::Result<Option<Plan>>) -> std::io::Result<Option<Plan>> {
    use std::io::IsTerminal;
    let Some(plan) = look()? else { return Ok(None) };
    let refuse = |plan: &Plan, given: Option<&str>| -> ! {
        if taken.json {
            let _ = print_lines(&[plan.refusal_json(given)]);
        } else {
            let _ = writeln!(std::io::stderr(), "{}", plan.refusal(given));
        }
        std::process::exit(stopask::EXIT_ASK);
    };
    let person = plan.caller == Caller::Outside && !taken.json && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let how = match &taken.confirm {
        Some(c) if *c == plan.code() => "its code",
        Some(c) => refuse(&plan, Some(c)),
        None if !person => refuse(&plan, None),
        None => {
            let _ = write!(std::io::stderr(), "{}", plan.question());
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
                let _ = writeln!(std::io::stderr(), "tuiui {}: nothing was stopped", plan.cmd);
                std::process::exit(stopask::EXIT_ASK);
            }
            // The answer was for the list on screen, however long ago that was.
            match look()? {
                None => return Ok(None),
                Some(now) if now.code() != plan.code() => refuse(&now, Some(&plan.code())),
                Some(_) => "a person in a terminal",
            }
        }
    };
    let parent = tuiui::procs::proc(std::process::id()).map_or(0, |p| p.ppid);
    let from = match plan.caller {
        Caller::App(id) => format!(" in app {id}"),
        Caller::OtherApp => " in another tuiui app".into(),
        Caller::Outside => String::new(),
    };
    let name = tuiui::procs::argv(parent).first().map(|a| stopask::plain(a.rsplit('/').next().unwrap_or(a))).unwrap_or_default();
    // Written first: the stop can end this process too.
    tuiui::dbg_log(&plan.log_line(&format!("pid {} (parent {parent} {name}){from}", std::process::id()), how));
    Ok(Some(plan))
}

/// The list of the app server in `dir` for a question about all of it. `None`:
/// neither it nor a daemon runs. A list that cannot be had is never taken for an
/// empty one.
fn server_plan(cmd: &'static str, args: &[String], dir: &std::path::Path) -> Option<Plan> {
    let list = query_app_list_at(&dir.join("apphost.sock"));
    // `None`: nothing listens there.
    let behind = |path: std::path::PathBuf| -> Option<stopask::Run> {
        let pid = tuiui::peercred::peer_pid(&UnixStream::connect(path).ok()?).map(|p| p as u32);
        Some((pid, pid.and_then(tuiui::procs::proc).map(|p| p.started)))
    };
    let daemon = behind(dir.join("daemon-ctl.sock"));
    let mut plan = match &list {
        Ok(l) => stop_plan(cmd, args, Ok(l), |_| true),
        Err(e) if e.no_host() && daemon.is_none() => return None,
        Err(e) => {
            let why = if e.no_host() { "no app server answers here, but the desktop runs".into() } else { e.to_string() };
            let mut plan = stop_plan(cmd, args, Err(why), |_| true);
            plan.run = behind(dir.join("apphost.sock")).unwrap_or_default();
            plan
        }
    };
    plan.server = true;
    plan.instance = dir.display().to_string();
    plan.daemon = daemon.unwrap_or_default();
    Some(plan)
}

/// The question about the app server `of` a service. One that cannot be reached
/// is asked about all the same: its sessions are not known, not absent.
fn supervised_plan(cmd: &'static str, of: &tuiui::service::Supervised) -> Plan {
    let found = server_plan(cmd, &[], &of.dir).filter(|p| of.pid.is_none() || p.run.0 == of.pid);
    found.unwrap_or_else(|| {
        let mut plan = stop_plan(cmd, &[], Err("the app server of the service cannot be reached".into()), |_| true);
        plan.server = true;
        plan.instance = of.dir.display().to_string();
        plan.run = (of.pid, of.pid.and_then(tuiui::procs::proc).map(|p| p.started));
        plan
    })
}

/// `tuiui service [install|uninstall|status]`.
fn service(rest: &[String]) -> std::io::Result<()> {
    let taken = take_stop("service", rest);
    if taken.json {
        usage_exit(&clihelp::unexpected("service", "--json"));
    }
    let words: Vec<&str> = taken.rest.iter().map(String::as_str).collect();
    let (cmd, installs) = match words.as_slice() {
        [] | ["status"] if taken.confirm.is_none() => return tuiui::service::status(),
        ["install"] => ("service install", true),
        ["uninstall"] => ("service uninstall", false),
        _ => usage_exit(&clihelp::unexpected("service", words.first().unwrap_or(&"--confirm"))),
    };
    ask_stop(&taken, || Ok(tuiui::service::ends_app_server(installs).map(|of| supervised_plan(cmd, &of))))?;
    if installs {
        tuiui::service::install(end_daemon)
    } else {
        tuiui::service::uninstall(end_daemon)
    }
}

/// How long what was told to stop may take for it.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// Wait until the processes of `sessions` are gone, `limit` at most. Returns
/// those that are not, by name and pid.
fn wait_gone(sessions: &[Session], limit: Duration) -> Vec<String> {
    let there = |s: &&Session| match (s.pid, s.started) {
        (Some(pid), Some(started)) => tuiui::stopnote::Run { pid, started }.still_there(),
        // This system tells no start times: the app server has to say it.
        _ => match query_app_list() {
            Ok(l) => l.apps.iter().any(|a| a.app == s.id && a.alive),
            Err(e) => !e.no_host(),
        },
    };
    let end = Instant::now() + limit;
    loop {
        let left: Vec<String> =
            sessions.iter().filter(there).map(|s| format!("{} (pid {})", stopask::plain(&s.name), s.pid.map_or("?".into(), |p| p.to_string()))).collect();
        if left.is_empty() || Instant::now() >= end {
            return left;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Tell a running daemon to shut down, and stop the apphost. Done when both are gone.
fn kill(rest: &[String]) -> std::io::Result<()> {
    let taken = take_stop("kill", rest);
    no_words("kill", &taken.rest);
    let servers = ask_stop(&taken, || Ok(server_plan("kill", &[], &socket_dir())))?.map_or(Vec::new(), |p| p.servers());
    if !servers.is_empty() {
        tuiui::stopnote::write(&socket_dir(), &servers)?;
    }
    let reached = send_control(&tuiui::session::ClientMsg::Shutdown)?;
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
    let end = Instant::now() + STOP_WAIT;
    while servers.iter().any(|s| s.still_there()) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left: Vec<u32> = servers.iter().filter(|s| s.still_there()).map(|s| s.pid).collect();
    // One that the system does not let us name is in no note and in no list: it
    // refuses the stop, and only its socket shows that it runs.
    let answering = || -> Vec<&str> {
        let at = [("the desktop process", "daemon-ctl.sock"), ("the app server", "apphost.sock")];
        at.into_iter().filter(|(_, sock)| UnixStream::connect(socket_dir().join(sock)).is_ok()).map(|(who, _)| who).collect()
    };
    let mut answers = answering();
    while !answers.is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(200));
        answers = answering();
    }
    if !left.is_empty() || !answers.is_empty() {
        if taken.json {
            print_lines(&[serde_json::json!({ "stopped": false, "reason": "still running", "pids": left, "answering": answers }).to_string()])?;
        } else {
            let pids = left.iter().map(|p| format!("pid {p}"));
            let still: Vec<String> = pids.chain(answers.iter().map(|who| format!("{who} still answers"))).collect();
            eprintln!("tuiui kill: told to stop, but still running after {}s: {}", STOP_WAIT.as_secs(), still.join(", "));
        }
        std::process::exit(1);
    }
    // Last, because `put_line` exits here when nobody reads the output.
    if taken.json {
        return put_line("{\"stopped\":true}");
    }
    put_line(if reached { "tuiui: shutdown requested" } else { "tuiui: no daemon running" })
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

/// Why the apphost gave no app list. `Display` is the whole line to print.
enum ListError {
    /// Could not connect; usually no apphost is running (see `no_host`).
    Connect(std::io::Error),
    Io(std::io::Error),
    /// It answered, but not with a list (too old, busy).
    Refused(String),
    /// It closed the connection before the list.
    Closed(String),
}

impl ListError {
    /// Nothing is listening, so no app is running. Any other failure leaves
    /// that open.
    fn no_host(&self) -> bool {
        use std::io::ErrorKind::{ConnectionRefused, NotFound};
        matches!(self, ListError::Connect(e) if matches!(e.kind(), NotFound | ConnectionRefused))
    }

    /// It took the connection and dropped it: it was just ending.
    fn ended(&self) -> bool {
        use std::io::ErrorKind::{BrokenPipe, ConnectionReset, UnexpectedEof};
        match self {
            ListError::Closed(_) => true,
            ListError::Io(e) => matches!(e.kind(), BrokenPipe | ConnectionReset | UnexpectedEof),
            _ => false,
        }
    }
}

impl std::fmt::Display for ListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ListError::Connect(_) if tuiui::comeback::stays_off(&socket_dir()) => write!(f, "tuiui: {}", tuiui::comeback::STAYS_OFF),
            ListError::Connect(_) => f.write_str("tuiui: no apphost running (start it with `tuiui`)"),
            ListError::Io(e) => write!(f, "tuiui: {e}"),
            ListError::Refused(line) | ListError::Closed(line) => f.write_str(line),
        }
    }
}

/// A timeout on the apphost socket means it is busy, which has its own hint.
fn busy_or(e: std::io::Error) -> ListError {
    if timed_out(&e) {
        ListError::Refused(tuiui::pslist::BUSY_HINT.into())
    } else {
        ListError::Io(e)
    }
}

/// One app server's answer: its protocol, its process, and its apps.
struct AppList {
    proto: u32,
    server: tuiui::pswatch::Server,
    apps: Vec<tuiui::apphost::AppListEntry>,
}

/// [`query_app_list`] for a command that cannot go on without the list: an
/// error is printed and ends the process with exit 1.
fn fetch_app_list() -> std::io::Result<(u32, Vec<tuiui::apphost::AppListEntry>)> {
    query_app_list().map(|l| (l.proto, l.apps)).map_err(list_error)
}

/// Print why there is no list and exit 1; an I/O error is left to `main`.
fn list_error(e: ListError) -> std::io::Error {
    match e {
        ListError::Io(e) => e,
        e => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

/// The process that listens at the other end of `s`.
fn server_behind(s: &UnixStream) -> tuiui::pswatch::Server {
    let pid = tuiui::peercred::peer_pid(s).map(|p| p as u32);
    tuiui::pswatch::Server { pid, started: pid.and_then(tuiui::procs::proc).map(|p| p.started) }
}

/// The apps of this instance's app server.
fn query_app_list() -> Result<AppList, ListError> {
    query_app_list_at(&tuiui::protocol::apphost_socket_path())
}

/// Connect to the apphost, send one `ListApps` request, and return the
/// resulting row set.
///
/// Drains the `Roster` that the apphost sends on every connection (before it
/// will answer commands), inspects the apphost's declared protocol version,
/// and drains any non-AppList events that arrive between the request and
/// reply. Bounded to a small event count so a pre-v2 apphost (which silently
/// ignores `ListApps`) cannot hang the CLI indefinitely.
fn query_app_list_at(path: &std::path::Path) -> Result<AppList, ListError> {
    use tuiui::apphost::proto::{send, HostEvt, HostReq};
    // The on-wire variant that introduced ListApps. Kept inline (instead of
    // imported from `PROTO_VERSION`) so the CLI's behavior against a pre-v2
    // apphost is independent of the running binary's PROTO_VERSION (which
    // changes as the apphost grows new fields).
    const LIST_APPS_MIN_PROTO: u32 = 2;
    let s = UnixStream::connect(path).map_err(ListError::Connect)?;
    let server = server_behind(&s);
    // The apphost sends a Roster on every accepted connection before it
    // processes any commands. It is the first answer, so we can:
    //   1. Bail out cleanly against a pre-v2 apphost (one that doesn't
    //      understand ListApps and would otherwise hang the drain loop).
    //   2. Get an honest proto version to report.
    // A pre-v2 apphost that predates the `proto` field reports `0`.
    // Never hang: a pre-v3 apphost serves one frontend at a time and the
    // daemon stays connected for its whole life, so we'd queue forever.
    bound(&s);
    let mut w = s.try_clone().map_err(ListError::Io)?;
    let mut r = std::io::BufReader::new(Until { s, end: Instant::now() + 3 * IO_TIMEOUT });
    // v3+: no frame stream on this connection (an older apphost skips the
    // unknown request and we drain its frames below instead). Sent before the
    // Roster is read: until `Watch` arrives the apphost streams the whole screen
    // of every app. A peer that has closed already is told by the read below.
    let asked = send(&mut w, &HostReq::Watch { apps: vec![] }).and_then(|()| send(&mut w, &HostReq::ListApps));
    let first = match tuiui::apphost::proto::recv::<HostEvt, _>(&mut r) {
        Ok(evt) => evt,
        Err(e) => return Err(busy_or(e)),
    };
    let proto: u32 = match first {
        Some(HostEvt::Roster { proto, .. }) => proto,
        Some(_) => {
            // First event isn't a Roster? Unexpected but the apphost might
            // still be a newer version that just reorders. Continue with
            // the request and see what happens.
            0
        }
        None => return Err(ListError::Closed("tuiui: apphost closed before sending roster".into())),
    };
    if proto < LIST_APPS_MIN_PROTO && proto != 0 {
        // A peer that explicitly declared proto=1 doesn't speak ListApps.
        // (proto=0 means the field is missing, i.e. the apphost predates
        // the `proto` field — likely the very first apphost release; we
        // still attempt the request and let the bound save us.)
        return Err(ListError::Refused(format!(
            "tuiui: apphost speaks protocol v{proto}; 'ps' / 'kill-app' require v{LIST_APPS_MIN_PROTO}+ \
             (update the apphost binary to enable)"
        )));
    }
    asked.map_err(busy_or)?;
    // Bound the drain: a v3 apphost returns AppList within 1-2 non-AppList
    // events (Roster already consumed + a Frame or two). 64 is a generous
    // ceiling that still aborts in well under a second on a misbehaving peer.
    const MAX_DRAIN: usize = 64;
    for _ in 0..MAX_DRAIN {
        let evt: HostEvt = match tuiui::apphost::proto::recv(&mut r) {
            Ok(Some(e)) => e,
            Err(e) => return Err(busy_or(e)),
            Ok(None) => return Err(ListError::Closed("tuiui: apphost closed before replying".into())),
        };
        if let HostEvt::AppList { apps } = evt {
            return Ok(AppList { proto, server, apps });
        }
        // Drop any other event (Frame events for live apps, Gone for exited
        // ones) and keep reading until the AppList arrives.
    }
    Err(ListError::Refused(format!(
        "tuiui: apphost did not reply with an AppList after {MAX_DRAIN} events \
         (pre-v2 apphost? update the apphost binary to enable 'ps' / 'kill-app')"
    )))
}

/// `tuiui places [--json]`: list the places from the configured
/// `places_command` hook (off while unset).
fn places(args: &[String]) -> std::io::Result<()> {
    if let Some(a) = args.iter().find(|a| *a != "--json") {
        usage_exit(&clihelp::unexpected("places", a));
    }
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
    if let Some(a) = args.iter().find(|a| *a != "--json" && *a != "--watch") {
        usage_exit(&clihelp::unexpected("ps", a));
    }
    let json = args.iter().any(|a| a == "--json");
    if args.iter().any(|a| a == "--watch") {
        if !json || args.len() != 2 {
            eprintln!("usage: tuiui ps [--json] | tuiui ps --watch --json");
            std::process::exit(2);
        }
        return ps_watch();
    }
    let (proto, apps) = fetch_app_list()?;
    if json {
        let doc = tuiui::pslist::PsList {
            proto,
            instance: socket_dir(),
            seats_closed: tuiui::atstart::reason(&socket_dir()),
            apps: ps_rows(&apps, &tuiui::pslist::Probe::new()),
        };
        return put_line(&serde_json::to_string(&doc).map_err(std::io::Error::other)?);
    }
    if apps.is_empty() {
        return put_line("(no apps running)");
    }
    put_line(&format!(
        "{:>5}  {:>7}  {:<32}  {:>10}  {:>7}  STATE",
        "APPID", "PID", "CMD", "COLSxROWS", "AGE"
    ))?;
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
        put_line(&format!(
            "{:>5}  {:>7}  {:<32}  {:>4}x{:<4}  {:>7}  {}",
            a.app,
            pid,
            cmdline,
            a.cols,
            a.rows,
            format_age(a.age_secs),
            state,
        ))?;
    }
    Ok(())
}

fn ps_rows(apps: &[tuiui::apphost::AppListEntry], probe: &tuiui::pslist::Probe) -> Vec<tuiui::pslist::PsRow> {
    tuiui::pslist::rows(apps, |a| probe.look(a))
}

/// `tuiui ps --watch --json`: print the list, then every change, until the
/// app server ends (exit 5) or the reader closes the pipe. See
/// `tuiui::pswatch` for the lines.
///
/// It asks the app server once a second on a fresh connection, so it works
/// with every app server that answers `ps`, and a reader that stops reading
/// blocks nothing but this process.
fn ps_watch() -> std::io::Result<()> {
    use tuiui::pswatch::{Event, Watch};
    const EVERY: Duration = Duration::from_secs(1);
    /// The whole process table is read again at least this often.
    const SCAN_EVERY: Duration = Duration::from_secs(3);
    const PING_EVERY: Duration = Duration::from_secs(20);
    /// How long a running app server may fail to answer.
    const PATIENCE: Duration = Duration::from_secs(15);

    let put = |e: &Event| put_line(&serde_json::to_string(e).map_err(std::io::Error::other)?);
    let mut list = query_app_list().map_err(list_error)?;
    // `ps --watch` watches live apps: an app that exited and is only kept in
    // the apphost's recent list (for the static `ps`) is not a row here, or a
    // stopped app would reappear as an "app" instead of a "gone".
    list.apps.retain(|a| a.alive);
    let server = list.server;
    let dir = socket_dir();
    put(&Event::Hello { proto: list.proto, mode: "poll", instance: &dir, server })?;

    let mut watch = Watch::default();
    let mut ready = false;
    let mut last_line = Instant::now();
    let mut probe = tuiui::pslist::Probe::new();
    let mut scanned = Instant::now();
    let mut sign: Option<Vec<_>> = None;
    loop {
        let mut rows = ps_rows(&list.apps, &probe);
        // What is in front in each terminal, and the tool found there: cheap
        // to read, so the full scan is made only when one of them changed.
        let now_sign: Vec<_> = rows
            .iter()
            .map(|r| {
                let of = |pid: Option<u32>| pid.and_then(tuiui::procs::proc).map(|p| (p.pid, p.started, p.front, p.stopped, p.zombie));
                (r.id, of(r.pid), of(r.tool_pid))
            })
            .collect();
        if sign.as_ref().is_some_and(|s| *s != now_sign) || scanned.elapsed() >= SCAN_EVERY {
            probe = tuiui::pslist::Probe::new();
            scanned = Instant::now();
            rows = ps_rows(&list.apps, &probe);
        }
        sign = Some(now_sign);

        let seats = watch.seats(tuiui::atstart::reason(&dir));
        for e in seats.into_iter().chain(watch.step(rows, Instant::now())) {
            put(&e)?;
            last_line = Instant::now();
        }
        if !std::mem::replace(&mut ready, true) {
            put(&Event::Ready)?;
        }
        if last_line.elapsed() >= PING_EVERY {
            put(&Event::Ping)?;
            last_line = Instant::now();
        }

        // From here, not from the last answer: a reader that paused has held up
        // the lines above, which says nothing about the app server.
        let asked = Instant::now();
        list = loop {
            std::thread::sleep(EVERY);
            let runs = || server.pid.and_then(tuiui::procs::proc).is_some_and(|p| Some(p.started) == server.started && !p.zombie);
            match query_app_list() {
                Ok(l) if l.server == server => {
                    let mut l = l;
                    l.apps.retain(|a| a.alive);
                    break l;
                }
                // Another app server answers: the apps of ours are gone.
                Ok(_) => {}
                // It is only slow, or its socket is being put back.
                Err(_) if runs() && asked.elapsed() < PATIENCE => continue,
                Err(_) if runs() => {
                    eprintln!("tuiui: the app server runs, but gave no answer for {} seconds", PATIENCE.as_secs());
                    std::process::exit(1);
                }
                Err(_) => {}
            }
            put(&Event::ServerGone)?;
            std::process::exit(5);
        };
    }
}

/// A bounded request/reply connection to the apphost for the read-only
/// scripting commands (`text`, `capture`). One overall deadline covers every
/// read: frames for other apps must not keep extending it.
struct HostConn {
    r: std::io::BufReader<UnixStream>,
    deadline: std::time::Instant,
    next_req: u64,
    /// The app server's protocol version, from its roster.
    proto: u32,
}

fn host_busy() -> ! {
    eprintln!("{}", tuiui::pslist::BUSY_HINT);
    std::process::exit(1);
}

fn timed_out(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

impl HostConn {
    /// Connect, read the Roster for the protocol, refuse an apphost older
    /// than `min_proto` (naming `cmd`), and subscribe to no frames.
    fn open(cmd: &str, min_proto: u32) -> std::io::Result<HostConn> {
        Self::open_with(IO_TIMEOUT, min_proto, |proto| {
            format!(
                "tuiui: apphost speaks protocol v{proto}; '{cmd}' requires v{min_proto}+ \
                 (restart the app server to update it; this closes its apps)"
            )
        })
    }

    /// `open` with an explicit overall `timeout` and the message to print
    /// (exit 1) for an apphost older than `min_proto`. The read timeout is
    /// armed before the first read, so a peer that accepts and never sends
    /// the Roster cannot hang the command. Only NotFound / ConnectionRefused
    /// mean "no apphost running"; any other connect error is reported as is,
    /// and a missing or non-Roster first event is a connection error.
    fn open_with(
        timeout: Duration,
        min_proto: u32,
        too_old: impl FnOnce(u32) -> String,
    ) -> std::io::Result<HostConn> {
        use tuiui::apphost::proto::{recv, send, HostEvt, HostReq};
        let s = match UnixStream::connect(tuiui::protocol::apphost_socket_path()) {
            Ok(s) => s,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => {
                eprintln!("tuiui: no apphost running (start it with `tuiui`)");
                std::process::exit(1);
            }
            Err(e) => return Err(e),
        };
        let _ = s.set_write_timeout(Some(IO_TIMEOUT));
        let mut c = HostConn {
            r: std::io::BufReader::new(s.try_clone()?),
            deadline: std::time::Instant::now() + timeout,
            next_req: 1,
            proto: 0,
        };
        c.arm();
        let proto = match recv::<HostEvt, _>(&mut c.r) {
            Ok(Some(HostEvt::Roster { proto, .. })) => proto,
            Ok(Some(_)) => return Err(std::io::Error::other("apphost did not send a roster first")),
            Ok(None) => return Err(std::io::Error::other("apphost closed the connection before its roster")),
            Err(e) if timed_out(&e) => host_busy(),
            Err(e) => return Err(e),
        };
        c.proto = proto;
        // An older apphost would skip the request and never answer.
        if proto < min_proto {
            eprintln!("{}", too_old(proto));
            std::process::exit(1);
        }
        send(&mut c.r.get_mut(), &HostReq::Watch { apps: vec![] })?;
        Ok(c)
    }

    /// Re-arm the socket read timeout to what is left of the deadline.
    fn arm(&self) {
        let left = self.deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || self.r.get_ref().set_read_timeout(Some(left)).is_err() {
            host_busy();
        }
    }

    /// Send `req`, then read events until `pick` accepts one.
    fn ask<T>(
        &mut self,
        req: tuiui::apphost::proto::HostReq,
        mut pick: impl FnMut(tuiui::apphost::proto::HostEvt) -> Option<T>,
    ) -> std::io::Result<T> {
        use tuiui::apphost::proto::{recv, send, HostEvt};
        send(&mut self.r.get_mut(), &req)?;
        loop {
            self.arm();
            match recv::<HostEvt, _>(&mut self.r) {
                Ok(Some(evt)) => {
                    if let Some(v) = pick(evt) {
                        return Ok(v);
                    }
                }
                Ok(None) => {
                    eprintln!("tuiui: apphost closed before replying");
                    std::process::exit(1);
                }
                Err(e) if timed_out(&e) => host_busy(),
                Err(e) => return Err(e),
            }
        }
    }

    /// `(lines, total)`: `total` is the number of lines the app retains
    /// (0 = no such app).
    fn read_text(&mut self, app: u64, from: u32, count: u32) -> std::io::Result<(Vec<String>, u32)> {
        use tuiui::apphost::proto::{HostEvt, HostReq};
        let req_id = self.next_req;
        self.next_req += 1;
        self.ask(HostReq::ReadText { req_id, app, from, count }, |e| match e {
            HostEvt::Text { req_id: r, lines, total, .. } if r == req_id => Some((lines, total)),
            _ => None,
        })
    }

    fn list_apps(&mut self) -> std::io::Result<Vec<tuiui::apphost::AppListEntry>> {
        use tuiui::apphost::proto::{HostEvt, HostReq};
        self.ask(HostReq::ListApps, |e| match e {
            HostEvt::AppList { apps } => Some(apps),
            _ => None,
        })
    }

    /// Replace the program in `app`'s pane; `Ok(Err(msg))` is the apphost's
    /// `SpawnFailed` text (unknown app, bad command). Frames and replies for
    /// other requests are ignored while waiting for our `req_id`.
    fn respawn(&mut self, target: u64, a: &tuiui::restartargs::RestartArgs) -> std::io::Result<Result<Option<u32>, String>> {
        use tuiui::apphost::proto::{HostEvt, HostReq};
        let req_id = self.next_req;
        self.next_req += 1;
        let req = HostReq::Respawn {
            req_id,
            app: target,
            cmd: a.cmd.clone(),
            args: a.args.clone(),
            cwd: a.cwd.clone(),
        };
        self.ask(req, |e| match e {
            HostEvt::Respawned { req_id: r, app, pid } if r == req_id && app == target => Some(Ok(pid)),
            HostEvt::SpawnFailed { req_id: r, error } if r == req_id => Some(Err(error)),
            _ => None,
        })
    }

    /// Restrict this connection's frames to `app` (the open default is none).
    fn watch(&mut self, app: u64) -> std::io::Result<()> {
        use tuiui::apphost::proto::{send, HostReq};
        send(&mut self.r.get_mut(), &HostReq::Watch { apps: vec![app] })
    }

    /// Whether `app` has bracketed paste (DECSET 2004) on, from its first
    /// frame after `watch`. Waits up to `wait`; no frame in time means false
    /// (send raw). Any read error also means false: the caller only writes.
    fn bracketed_paste(&mut self, app: u64, wait: Duration) -> bool {
        use tuiui::apphost::proto::{recv, HostEvt};
        let until = std::time::Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() || self.r.get_ref().set_read_timeout(Some(left)).is_err() {
                return false;
            }
            match recv::<HostEvt, _>(&mut self.r) {
                Ok(Some(HostEvt::Frame { app: a, bracketed_paste, .. })) if a == app => return bracketed_paste,
                Ok(Some(_)) => {}
                _ => return false,
            }
        }
    }

    /// Write `bytes` to `app`'s PTY and return what became of it. An app server
    /// older than [`INPUT_REPLY_PROTO`](tuiui::apphost::proto::INPUT_REPLY_PROTO)
    /// does not say (it waits until the app reads), so a `ListApps` round trip
    /// proves only that the input was applied before we exit: requests of one
    /// connection are handled in order.
    fn input(&mut self, app: u64, bytes: Vec<u8>) -> std::io::Result<InputOutcome> {
        use tuiui::apphost::proto::{send, HostEvt, HostReq, INPUT_REPLY_PROTO};
        if self.proto < INPUT_REPLY_PROTO {
            send(&mut self.r.get_mut(), &HostReq::Input { app, bytes, req_id: 0 })?;
            self.list_apps()?;
            return Ok(InputOutcome::Queued);
        }
        let req_id = self.next_req;
        self.next_req += 1;
        self.ask(HostReq::Input { app, bytes, req_id }, |e| match e {
            HostEvt::InputDone { req_id: r, outcome, .. } if r == req_id => Some(outcome),
            _ => None,
        })
    }
}

/// Resolve an app target (id or name, see `tuiui::target`) against the
/// apphost's roster, or print the error and exit (1 no match, 2 ambiguous).
fn resolve_or_exit(target: &str, apps: &[tuiui::apphost::AppListEntry]) -> u64 {
    tuiui::target::resolve_app(target, &tuiui::pslist::app_targets(apps)).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(e.exit_code());
    })
}

/// Protocol that introduced `ReadText` (`text`, `capture`).
const READ_TEXT_MIN_PROTO: u32 = 4;

/// Print lines, stopping quietly on a closed pipe (e.g. `| head`).
fn print_lines(lines: &[String]) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    for l in lines {
        match writeln!(out, "{l}") {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Print one line to stdout. A closed pipe (EPIPE, e.g. `| head -c0`) is a
/// clean exit (exit 0): the error is not surfaced and there is no panic
/// message. Every CLI subcommand that prints goes through this: `version`,
/// `ps`, `start`. (`text` and `capture` use `print_lines`, which stops on
/// BrokenPipe and returns Ok, so they also exit 0 without a panic; Rust
/// ignores SIGPIPE, so EPIPE arrives as an error, not a signal.) Chose a per-call-site helper over resetting
/// SIGPIPE at the top of `main` so `--daemon` and `--apphost` keep their
/// default signal behaviour and only the client-facing output paths change.
fn put_line(line: &str) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    match writeln!(out, "{line}") {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
            // The reader closed the pipe; stop quietly, no panic message.
            std::process::exit(0);
        }
        Err(e) => Err(e),
    }
}

/// `tuiui text <app> [--from N] [--count N]`: print lines of an app's
/// scrollback (0 = oldest retained line). Needs an apphost speaking proto 4+.
fn text(args: &[String]) -> std::io::Result<()> {
    let usage = || -> ! {
        eprintln!("usage: tuiui text <app> [--from N] [--count N]");
        std::process::exit(2);
    };
    let mut target: Option<String> = None;
    let (mut from, mut count) = (0u32, tuiui::apphost::proto::MAX_READ_LINES);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--from" => from = it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| usage()),
            "--count" => count = it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| usage()),
            v => {
                if target.is_some() || v.starts_with('-') {
                    usage(); // one app target only
                }
                target = Some(v.to_string());
            }
        }
    }
    let Some(target) = target else { usage() };
    let mut c = HostConn::open("text", READ_TEXT_MIN_PROTO)?;
    let app = resolve_or_exit(&target, &c.list_apps()?);
    let (lines, total) = c.read_text(app, from, count)?;
    if total == 0 {
        eprintln!("tuiui text: no app {app} (see `tuiui ps`)");
        std::process::exit(1);
    }
    print_lines(&lines)
}

/// `tuiui capture <app> [--lines N] [--json]`: the last N lines of an app's
/// screen (default: its current rows), trailing blank lines trimmed, like
/// `tmux capture-pane -p`.
fn capture(args: &[String]) -> std::io::Result<()> {
    use tuiui::apphost::proto::MAX_READ_LINES;
    let usage = || -> ! {
        eprintln!("usage: tuiui capture <app> [--lines N] [--json]");
        std::process::exit(2);
    };
    let mut target: Option<String> = None;
    let (mut lines_opt, mut json) = (None::<u32>, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => json = true,
            "--lines" => lines_opt = Some(it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| usage())),
            v => {
                if target.is_some() || v.starts_with('-') {
                    usage();
                }
                target = Some(v.to_string());
            }
        }
    }
    let Some(target) = target else { usage() };
    let mut c = HostConn::open("capture", READ_TEXT_MIN_PROTO)?;
    let apps = c.list_apps()?;
    let app = resolve_or_exit(&target, &apps);
    let no_app = || -> ! {
        eprintln!("tuiui: no app {app} (see `tuiui ps`)");
        std::process::exit(1);
    };
    // The app's rows give the default N, and tell a missing app apart.
    let Some(entry) = apps.into_iter().find(|a| a.app == app) else { no_app() };
    let n = lines_opt.unwrap_or(entry.rows.max(1) as u32) as usize;
    // The grid ends with the screen's rows, often blank below the cursor:
    // read `n` plus a screen's worth, trim the blanks, then keep the last n.
    let want = (n as u32).saturating_add(entry.rows.max(0) as u32);
    // A listed app with no retained text yet (just launched) is not an error:
    // it prints nothing and exits 0, so scripts can poll a fresh app.
    let (_, total) = c.read_text(app, 0, 0)?;
    let lines = if total == 0 && !entry.alive {
        no_app()
    } else if total == 0 {
        Vec::new()
    } else {
        let (from, count) = tuiui::capture::tail_window(total, want, MAX_READ_LINES);
        let (lines, _) = c.read_text(app, from, count)?;
        tuiui::capture::keep_last(tuiui::capture::trim_trailing_blank(lines), n)
    };
    if json {
        let doc = serde_json::json!({ "app": app, "lines": lines });
        // Same broken-pipe-tolerant writer as the plain output.
        return print_lines(&[serde_json::to_string(&doc).map_err(std::io::Error::other)?]);
    }
    print_lines(&lines)
}

/// `tuiui restart <app> [--cwd DIR] [--json] [-- <cmd> [args...]]`: replace the
/// program in an app's pane, keeping its window, id, label and dock entry.
/// Needs an apphost speaking proto 7+. Five seconds overall.
fn restart(args: &[String]) -> std::io::Result<()> {
    use tuiui::restartargs as ra;
    let taken = take_stop("restart", args);
    let parsed = ra::parse(&taken.rest).unwrap_or_else(|e| usage_exit(&e));
    let parsed = ra::RestartArgs { json: taken.json, ..parsed };
    let mut c = HostConn::open_with(Duration::from_secs(5), ra::MIN_PROTO, ra::too_old_message)?;
    let apps = c.list_apps()?;
    let app = resolve_or_exit(&parsed.app, &apps);
    let mut ask = apps.iter().any(|a| a.app == app && a.alive);
    while ask {
        let plan = ask_stop(&taken, || one_app_plan("restart", &taken.rest, app))?;
        // Somebody may have taken a while to answer. What runs behind the new
        // connection must be what was confirmed, or it asks again.
        c = HostConn::open_with(Duration::from_secs(5), ra::MIN_PROTO, ra::too_old_message)?;
        let now = AppList { proto: c.proto, server: server_behind(c.r.get_ref()), apps: c.list_apps()? };
        let now = stop_plan("restart", &taken.rest, Ok(&now), |a| a == app);
        ask = match plan {
            Some(p) => p.code() != now.code(),
            None => now.sessions.is_ok_and(|s| !s.is_empty()),
        };
    }
    match c.respawn(app, &parsed)? {
        Ok(pid) => {
            let line = if parsed.json { ra::json_line(app, pid) } else { ra::plain_line(app, pid) };
            print_lines(&[line])
        }
        Err(error) => {
            eprintln!("tuiui restart: {error}");
            std::process::exit(1);
        }
    }
}

/// How long `send` waits for an app's first frame to learn whether it enabled
/// bracketed paste. The first frame normally arrives at once, so this costs
/// nothing in the usual case; a slow host can take longer than 300 ms, and
/// timing out sends multi-line text without paste markers, so wait as long as
/// any other CLI socket read.
const PASTE_PROBE: Duration = IO_TIMEOUT;

/// Pause between the text and the Enter of `tuiui send --enter`. Apps that
/// treat a burst of raw input as a paste take a `\r` in the same read as a new
/// line; sending it a moment later delivers it as its own Enter keypress and
/// submits the text.
const ENTER_PAUSE: Duration = Duration::from_millis(100);

/// `tuiui send <app> [--enter] [--keys] [--json] [--] <text...>`: write input to
/// an app's PTY with `HostReq::Input`. Multi-line or long text is wrapped in
/// bracketed-paste markers only if the app's latest frame says it enabled
/// DECSET 2004; otherwise it is sent raw. Prints nothing on success (`--json`: `{"app":ID,"bytes":N}`).
fn send_input(args: &[String]) -> std::io::Result<()> {
    use tuiui::{sendargs, sendkeys};
    let parsed = sendargs::parse(args).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(2);
    });
    let usage_err = |e: String| -> ! {
        eprintln!("tuiui send: {e}");
        std::process::exit(2);
    };
    // Refuse bad or oversized input before connecting or probing, so a usage
    // error is instant and never depends on the apphost.
    let keys_bytes = if parsed.keys {
        Some(sendkeys::encode_keys(&parsed.text).unwrap_or_else(|e| usage_err(e)))
    } else {
        if parsed.text.len() > tuiui::paste::MAX_PASTE_BYTES {
            usage_err(format!(
                "text is {} bytes; the limit is {}",
                parsed.text.len(),
                tuiui::paste::MAX_PASTE_BYTES
            ));
        }
        None
    };
    // min_proto 0: `Input` predates every protocol version. Reads and writes
    // are still bounded by IO_TIMEOUT.
    let mut c = HostConn::open("send", 0)?;
    let apps = c.list_apps()?;
    let app = resolve_or_exit(&parsed.app, &apps);
    match apps.into_iter().find(|a| a.app == app) {
        None => {
            eprintln!("tuiui: no app {app} (see `tuiui ps`)");
            std::process::exit(1);
        }
        Some(a) if !a.alive => {
            eprintln!("tuiui: app {app} has exited");
            std::process::exit(1);
        }
        Some(_) => {}
    }
    let bytes = if let Some(k) = keys_bytes {
        k
    } else {
        let bracketed = if sendkeys::wants_paste(&parsed.text) {
            c.watch(app)?;
            c.bracketed_paste(app, PASTE_PROBE)
        } else {
            false
        };
        sendkeys::encode_text(&parsed.text, bracketed).unwrap_or_else(|e| usage_err(e))
    };
    let n = bytes.len() + usize::from(parsed.enter);
    let check = |outcome: InputOutcome, unsent: &str| {
        let why = match outcome {
            InputOutcome::Queued => return,
            InputOutcome::Gone => "has exited",
            InputOutcome::Full | InputOutcome::EnterHeld => "is not reading its input and its queue is full",
        };
        eprintln!("tuiui: app {app} {why}; {unsent}");
        std::process::exit(1);
    };
    let text = !bytes.is_empty();
    // An empty input still makes the round trip that proves the app server answers.
    if text || !parsed.enter {
        check(c.input(app, bytes)?, "nothing was sent");
    }
    if parsed.enter {
        if text {
            std::thread::sleep(ENTER_PAUSE);
        }
        let unsent = if text { "the text was queued, Enter was not" } else { "nothing was sent" };
        check(c.input(app, vec![b'\r'])?, unsent);
    }
    tuiui::dbg_log(&format!("send: app {app}, {n} bytes"));
    if parsed.json {
        print_lines(&[sendargs::json_line(app, n)])?;
    }
    Ok(())
}

/// The plan of `tuiui seat stop`: the running apps that `pick` finds.
fn seats_plan(args: &[String], pick: impl Fn(&[tuiui::apphost::AppListEntry]) -> Vec<u64>) -> std::io::Result<Option<Plan>> {
    let list = match query_app_list() {
        Ok(l) => l,
        Err(e) if e.no_host() || e.ended() => return Ok(None),
        Err(e) => return Err(std::io::Error::other(e.to_string())),
    };
    let ids = pick(&list.apps);
    let plan = stop_plan("seat stop", args, Ok(&list), |a| ids.contains(&a));
    Ok(Some(plan).filter(|p| p.sessions.as_ref().is_ok_and(|s| !s.is_empty())))
}

/// The plan of a command that ends app `id`; `None` when it runs no more.
fn one_app_plan(cmd: &'static str, args: &[String], id: u64) -> std::io::Result<Option<Plan>> {
    let list = query_app_list().map_err(list_error)?;
    let plan = stop_plan(cmd, args, Ok(&list), |a| a == id);
    Ok(Some(plan).filter(|p| p.sessions.as_ref().is_ok_and(|s| !s.is_empty())))
}

/// `tuiui kill-app <app|all>`: send `HostReq::Kill` for one (or all dead)
/// hosted apps. `<id>` may be the apphost's numeric AppId. `all` is a safe
/// cleanup target: it kills only apps in the `dead` state (already exited);
/// live apps need an explicit id. Errors clearly when the apphost isn't
/// running.
fn kill_app(args: &[String]) -> std::io::Result<()> {
    use tuiui::apphost::proto::{send, HostReq};
    let taken = take_stop("kill-app", args);
    let target = match taken.rest.as_slice() {
        [t] if !t.starts_with('-') => t.as_str(),
        [] => usage_exit(clihelp::find("kill-app").map_or("", |c| c.usage)),
        [t, more @ ..] => usage_exit(&clihelp::unexpected("kill-app", more.first().unwrap_or(t))),
    };
    let (_, apps) = fetch_app_list()?;
    let mut confirmed: Vec<Session> = Vec::new();
    let to_kill: Vec<u64> = if target == "all" {
        // `all` is a safe-by-default cleanup: it only reaps apps that have
        // already exited (the apphost still holds the bookkeeping entry until
        // `HostReq::Kill` removes it). Killing a live app needs its id, so a
        // user can't blow away their session with a single typo.
        apps.iter().filter(|a| !a.alive).map(|a| a.app).collect()
    } else {
        let id = resolve_or_exit(target, &apps);
        if !apps.iter().any(|a| a.app == id) {
            let known: Vec<String> = apps.iter().map(|a| a.app.to_string()).collect();
            eprintln!(
                "tuiui kill-app: no such app (have: {})",
                if known.is_empty() { "(none)".into() } else { known.join(", ") }
            );
            std::process::exit(1);
        }
        let look = || one_app_plan("kill-app", &taken.rest, id);
        let mut plan = ask_stop(&taken, look)?;
        // A deliberate stop must not be restarted: disable the seat this app
        // stands for (by its launch name) BEFORE the kill, so the daemon does not
        // bring it back (tsk-cednkh). If that disable cannot be done, refuse the
        // kill and exit non-zero: killing an enabled seat means it is restarted,
        // so reporting "sent kill" would be claiming a success we did not get.
        // `all` is cleanup of dead apps only, so it disables nothing.
        let names: Vec<String> = tuiui::pslist::app_targets(&apps)
            .iter()
            .filter(|a| a.id == id)
            .map(|a| a.launch_name.clone())
            .collect();
        if !names.is_empty() {
            match tuiui::seats::Store::open() {
                Ok(store) => {
                    if let Err(e) = store.disable(&tuiui::seats::Scope::current(), &names) {
                        eprintln!("tuiui kill-app: could not disable the seat: {e}; refusing the kill so the seat is not restarted unexpectedly");
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("tuiui kill-app: could not open the seats store: {e}; refusing the kill");
                    std::process::exit(1);
                }
            }
        }
        // That can take a while, and by now the app may be another process,
        // which nobody has confirmed.
        while look()?.map(|p| p.code()) != plan.as_ref().map(Plan::code) {
            eprintln!("tuiui kill-app: another process runs there now. A saved seat of that name is switched off already; `tuiui seat start NAME` switches it on again.");
            plan = ask_stop(&taken, look)?;
        }
        confirmed.extend(plan.and_then(|p| p.sessions.ok()).unwrap_or_default());
        vec![id]
    };
    if to_kill.is_empty() && !taken.json {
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
        bound(&s);
        send(&mut s, &HostReq::Kill { app: *id })?;
    }
    let left = wait_gone(&confirmed, STOP_WAIT);
    if !left.is_empty() {
        if taken.json {
            println!("{}", serde_json::json!({ "stopped": false, "reason": "still running", "apps": to_kill }));
        } else {
            eprintln!("tuiui kill-app: told to stop, but still running after {}s: {}", STOP_WAIT.as_secs(), left.join(", "));
        }
        std::process::exit(1);
    }
    if taken.json {
        println!("{}", serde_json::json!({ "stopped": true, "apps": to_kill }));
    } else if to_kill.len() == 1 {
        println!("tuiui kill-app: sent kill to app {}", to_kill[0]);
    } else {
        println!("tuiui kill-app: sent kill to {} app(s)", to_kill.len());
    }
    Ok(())
}

/// `tuiui wait <app> --for STATE[,STATE...]|change [--after MS] [--timeout SECS] [--json]`:
/// poll the app's agent state until a requested state is reached, print it,
/// and exit 0. Exit 3 on timeout (default 600 s), exit 4 when the app exits
/// (unless `exited` was asked for), exit 1 for no such app or no apphost,
/// exit 2 on a usage error. Every poll opens a fresh short-lived apphost
/// connection; none is held open past the 3 s I/O bound.
fn wait_cmd(args: &[String]) -> std::io::Result<()> {
    let spec = match parse_wait_args(args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("tuiui wait: {e}");
            std::process::exit(2);
        }
    };
    let (_, apps) = fetch_app_list()?;
    let app = resolve_or_exit(&spec.app, &apps);
    let states = spec.states;
    let change = spec.change;
    let after = spec.after;
    let deadline = Instant::now() + Duration::from_secs(spec.timeout);
    let mut previous: Option<State> = None;
    loop {
        // Fresh connection every round: never hold one open past the I/O bound.
        let (_, apps) = fetch_app_list()?;
        // None: the app left the roster. A listed dead app is handled by wait_step.
        let seen = apps.iter().find(|a| a.app == app).map(|entry| {
            let (state, since, _) = tuiui::pslist::Probe::new().look(entry).state(entry.alive);
            (entry.alive, state, since)
        });
        match tuiui::agentstate::wait_step(&states, change, after, &mut previous, seen) {
            WaitStep::Reached(state, since) => return print_wait_result(app, state, since, spec.json),
            WaitStep::Exited4 => std::process::exit(4),
            WaitStep::Pending => {}
        }
        if Instant::now() >= deadline {
            std::process::exit(3);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Print the reached state: plain text, or `{"app":N,"state":..,"state_since":N}` with --json.
fn print_wait_result(app: u64, state: State, state_since: u64, json: bool) -> std::io::Result<()> {
    if json {
        put_line(
            &serde_json::to_string(&serde_json::json!({ "app": app, "state": state.as_str(), "state_since": state_since }))
                .map_err(std::io::Error::other)?,
        )
    } else {
        put_line(state.as_str())
    }
}

/// The parsed `tuiui wait` arguments: pure, so they can be tested without a
/// socket.
#[derive(Debug)]
struct WaitSpec {
    app: String,
    states: Vec<State>,
    change: bool,
    after: Option<u64>,
    timeout: u64,
    json: bool,
}

const DEFAULT_TIMEOUT_SECS: u64 = 600;

fn parse_wait_args(args: &[String]) -> Result<WaitSpec, String> {
    let mut app: Option<String> = None;
    let mut states: Option<Vec<State>> = None;
    let mut change = false;
    let mut after: Option<u64> = None;
    let mut timeout: Option<u64> = None;
    let mut json = false;
    let mut seen_for = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--for" => {
                if std::mem::replace(&mut seen_for, true) {
                    return Err("--for given twice (combine states as --for idle,blocked)".into());
                }
                let value = args.get(i + 1).ok_or("--for wants idle, blocked, working, paused, exited or change")?;
                i += 1;
                if value == "change" {
                    change = true;
                } else {
                    let mut list = Vec::new();
                    for part in value.split(',') {
                        match part {
                            "idle" => list.push(State::Idle),
                            "blocked" => list.push(State::Blocked),
                            "working" => list.push(State::Working),
                            "exited" => list.push(State::Exited),
                            "paused" => list.push(State::Paused),
                            bad => return Err(format!("bad state {bad:?} (want idle, blocked, working, paused, exited, change)")),
                        }
                    }
                    if list.is_empty() {
                        return Err("--for wants idle, blocked, working, paused, exited or change".into());
                    }
                    states = Some(list);
                }
            }
            "--after" => after = Some(parse_wait_u64(args, &mut i, "--after")?),
            "--timeout" => timeout = Some(parse_wait_u64(args, &mut i, "--timeout")?),
            "--json" => json = true,
            v if v.starts_with('-') => return Err(format!("unknown option {v:?}")),
            v if app.is_none() => app = Some(v.to_string()),
            v => return Err(format!("unexpected argument {v:?}")),
        }
        i += 1;
    }
    let app = app.ok_or("usage: tuiui wait <app> --for STATE[,STATE...]|change [--after MS] [--timeout SECS] [--json]")?;
    let states = states.unwrap_or_default();
    if states.is_empty() && !change {
        return Err("usage: tuiui wait <app> --for STATE[,STATE...]|change [--after MS] [--timeout SECS] [--json]".into());
    }
    Ok(WaitSpec {
        app,
        states,
        change,
        after,
        timeout: timeout.unwrap_or(DEFAULT_TIMEOUT_SECS),
        json,
    })
}

fn parse_wait_u64(args: &[String], i: &mut usize, flag: &str) -> Result<u64, String> {
    let value = args.get(*i + 1).ok_or_else(|| format!("{flag} wants a number"))?;
    *i += 1;
    value.parse::<u64>().map_err(|_| format!("{flag} wants a number, got {value:?}"))
}

#[cfg(test)]
mod until_tests {
    use super::{timed_out, Duration, Instant, UnixStream, Until};
    use std::io::{Read, Write};

    #[test]
    fn a_peer_that_trickles_runs_into_the_deadline() {
        let (s, mut peer) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            while peer.write_all(b" ").is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let start = Instant::now();
        let mut r = Until { s, end: start + Duration::from_millis(300) };
        let e = r.read_to_end(&mut Vec::new()).unwrap_err();
        assert!(timed_out(&e), "{e}");
        assert!(start.elapsed() >= Duration::from_millis(300));
    }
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
mod wait_args_tests {
    use super::{parse_wait_args, DEFAULT_TIMEOUT_SECS, State};

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn rejects_unknown_options_and_repeated_for() {
        let e = parse_wait_args(&v(&["--bogus", "--for", "idle"])).unwrap_err();
        assert!(e.contains("unknown option"), "{e}");
        let e = parse_wait_args(&v(&["3", "--for", "idle", "--for", "change"])).unwrap_err();
        assert!(e.contains("twice"), "{e}");
    }

    #[test]
    fn parses_state_lists() {
        let s = parse_wait_args(&["3".into(), "--for".into(), "idle,blocked".into()]).unwrap();
        assert_eq!(s.app, "3");
        assert_eq!(s.states, vec![State::Idle, State::Blocked]);
        assert!(!s.change);
        assert_eq!(s.after, None);
        assert_eq!(s.timeout, DEFAULT_TIMEOUT_SECS);
        assert!(!s.json);
    }

    #[test]
    fn change_is_a_mode_not_a_state() {
        let s = parse_wait_args(&["foo".into(), "--for".into(), "change".into()]).unwrap();
        assert!(s.change);
        assert!(s.states.is_empty());
        assert_eq!(s.timeout, DEFAULT_TIMEOUT_SECS);
    }

    #[test]
    fn after_and_timeout() {
        let s = parse_wait_args(&[
            "1".into(),
            "--for".into(),
            "idle".into(),
            "--after".into(),
            "1000".into(),
            "--timeout".into(),
            "3".into(),
            "--json".into(),
        ])
        .unwrap();
        assert_eq!(s.after, Some(1000));
        assert_eq!(s.timeout, 3);
        assert!(s.json);
    }

    #[test]
    fn bad_state_is_usage_error() {
        let e = parse_wait_args(&["1".into(), "--for".into(), "weird".into()]).unwrap_err();
        assert!(e.contains("bad state"));
        // `change` cannot be mixed with states.
        let e = parse_wait_args(&["1".into(), "--for".into(), "change,idle".into()]).unwrap_err();
        assert!(e.contains("bad state"));
    }

    #[test]
    fn missing_app_or_for_is_usage_error() {
        assert!(parse_wait_args(&["--for".into(), "idle".into()]).is_err());
        assert!(parse_wait_args(&["1".into()]).is_err());
        assert!(parse_wait_args(&[]).is_err());
        assert!(parse_wait_args(&["1".into(), "--for".into(), "".into()]).is_err());
    }

    #[test]
    fn numeric_app_is_taken_as_is() {
        let s = parse_wait_args(&["99999".into(), "--for".into(), "exited".into()]).unwrap();
        assert_eq!(s.app, "99999");
        assert_eq!(s.states, vec![State::Exited]);
    }
}
