pub mod geometry;
pub mod autoanswer;
pub mod scrollkeys;
pub mod cell;
pub mod theme;
pub mod buffer;
pub mod compositor;
pub mod terminal;
pub mod paste;
pub mod sendargs;
pub mod sendkeys;
pub mod ptyhost;
pub mod apphost;
pub mod window;
pub mod wm;
pub mod chrome;
pub mod catalog;
pub mod installs;
pub mod installrun;
pub mod store;
pub mod settings;
pub mod activity;
pub mod launcher;
pub mod powermenu;
pub mod confirmclose;
pub mod launchqueue;
pub mod launchwarn;
pub mod input;
pub mod inputnotice;
pub mod session;
pub mod config;
pub mod system;
pub mod poller;
pub mod tray;
pub mod dirpicker;
pub mod help;
pub mod imagestore;
pub mod thumbnail;
pub mod icons;
pub mod kitty;
pub mod kittygfx;
pub mod imageview;
pub mod openwith;
pub mod fileops;
pub mod filemanager;
pub mod desktop;
pub mod mosh;
pub mod mouse;
pub mod gpm;
pub mod badge;
pub mod peercred;
pub mod rebind;
pub mod open_mode;
pub mod reexec;
pub mod service;
pub mod toolchain;
pub mod systems;
pub mod terminfo;
pub mod calendar;
pub mod logsview;
pub mod agentstate;
pub mod assistant;
pub mod claude;
pub mod codetool;
pub mod procs;
pub mod viewer;
pub mod pslist;
pub mod pswatch;
pub mod target;
pub mod capture;
pub mod launchargs;
pub mod clihelp;
pub mod stopask;
pub mod restartargs;
pub mod seats;
pub mod seatwatch;
pub mod places;
pub mod usershell;

/// The crate version (from Cargo.toml).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The git commit this binary was built from (stamped by `build.rs`).
pub const GIT_SHA: &str = env!("TUIUI_GIT_SHA");
/// Upstream repository the in-app updater checks/installs from.
pub const REPO_URL: &str = "https://github.com/jaylfc/tuiui";

/// Max size of `~/tuiui-debug.log` before it's reset, so a long-running session
/// can't grow it without bound.
const DBG_LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// First line of a log started by 0.3.3 or newer.
const DBG_LOG_HEADER: &str = "=== tuiui debug log ===";

/// Whether a version before 0.3.3 wrote to this log: it logged typed text (also
/// a password) and launch arguments. Its lines start `<ms> `, ours `<ms>: `, so
/// each one is told apart, also one added after the log was emptied (a rollback,
/// or an old daemon still running for another instance). Lines of an old app
/// server do not count: it holds no such text, and may run on for weeks.
fn log_is_from_older_version(log: &[u8]) -> bool {
    let old_line = |l: &[u8]| {
        let digits = l.iter().take_while(|b| b.is_ascii_digit()).count();
        digits > 0 && l[digits..].starts_with(b" ") && !l[digits..].starts_with(b" apphost: ")
    };
    !log.is_empty() && (!log.starts_with(DBG_LOG_HEADER.as_bytes()) || log.split(|b| *b == b'\n').any(old_line))
}

/// Make an existing log readable for its owner only, and empty it if an older
/// version wrote to it.
fn secure_old_log(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else { return };
    if !meta.is_file() {
        return;
    }
    if meta.permissions().mode() & 0o077 != 0 {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    if std::fs::read(path).is_ok_and(|log| log_is_from_older_version(&log)) {
        let _ = std::fs::OpenOptions::new().write(true).truncate(true).open(path);
    }
}

/// Append a timestamped line to `~/tuiui-debug.log`. Always on — events are
/// low-frequency and the in-app Logs viewer (launcher → tuiui → Logs) reads
/// this file, so there must be something to show without re-running with an
/// env var. The log is capped at [`DBG_LOG_MAX_BYTES`]: once exceeded it's
/// reset (keeping the most recent activity), so it never grows out of hand.
///
/// People paste this file into bug reports. Never log typed text, launch
/// arguments or an environment; a `ClientMsg` goes in as its `log_form`.
pub fn dbg_log(msg: &str) {
    let Some(home) = dirs::home_dir() else { return };
    let path = home.join("tuiui-debug.log");
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // Reset the log if it has grown past the cap (events are low-frequency, so the
    // per-call stat is negligible).
    if std::fs::metadata(&path).map(|m| m.len() > DBG_LOG_MAX_BYTES).unwrap_or(false) {
        if let Ok(mut f) = std::fs::OpenOptions::new().write(true).truncate(true).open(&path) {
            let _ = writeln!(f, "{DBG_LOG_HEADER}");
            let _ = writeln!(f, "=== log reset (exceeded {DBG_LOG_MAX_BYTES} bytes) ===");
        }
    }
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&path) {
        if f.metadata().is_ok_and(|m| m.len() == 0) {
            let _ = writeln!(f, "{DBG_LOG_HEADER}");
        }
        let _ = writeln!(f, "{ms}: {msg}");
    }
}

/// Whether the file at `path` holds the running program. `/proc/self/exe` opens
/// even when that file has been deleted.
#[cfg(target_os = "linux")]
pub fn same_as_running(path: &std::path::Path) -> bool {
    let len = |p: &std::path::Path| std::fs::metadata(p).ok().map(|m| m.len());
    let running = std::path::Path::new("/proc/self/exe");
    len(path) == len(running)
        && matches!((std::fs::read(path), std::fs::read(running)), (Ok(a), Ok(b)) if a == b)
}

/// No way to read the running program here: a changed identity is another file.
#[cfg(not(target_os = "linux"))]
pub fn same_as_running(_path: &std::path::Path) -> bool {
    false
}

/// The path to start a daemon or app server from. On Linux a process whose file
/// was replaced reads its own path as `<path> (deleted)`: take `<path>` when it
/// holds the same program, else run it through `/proc/self/exe`.
pub fn own_exe() -> std::io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    #[cfg(target_os = "linux")]
    if !exe.exists() {
        use std::os::unix::ffi::OsStrExt;
        let was = exe.as_os_str().as_bytes().strip_suffix(b" (deleted)");
        let was = was.map(|b| std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b)));
        return Ok(was.filter(|p| same_as_running(p)).unwrap_or_else(|| "/proc/self/exe".into()));
    }
    Ok(exe)
}

/// Append a session-start banner to `~/tuiui-debug.log` (running version, git
/// sha, and binary path). Called once at daemon startup.
///
/// Deliberately APPENDS rather than truncates: when an in-app update reloads
/// the daemon, the previous session's trace (the `update:` steps, the reload)
/// must survive alongside the new banner so the *whole* update is visible in
/// one log — truncating here is what made update failures invisible (the new
/// daemon wiped the evidence). `dbg_log`'s size cap keeps the file bounded.
/// The one exception is a log with lines of a version before 0.3.3.
pub fn dbg_init() {
    if let Some(home) = dirs::home_dir() {
        secure_old_log(&home.join("tuiui-debug.log"));
    }
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "?".into());
    dbg_log(&format!("=== tuiui session start (v{VERSION}, git {GIT_SHA}, exe {exe}) ==="));
}
pub mod protocol;
pub mod daemon;
pub mod client;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_with_lines_of_an_older_version_is_recognised() {
        let with = |line: &str| log_is_from_older_version(format!("{DBG_LOG_HEADER}\n1797964362421: ours\n{line}\n").as_bytes());
        assert!(!log_is_from_older_version(b""));
        assert!(log_is_from_older_version(b"1797964362421: no header\n"));
        for ours in [
            "1797964362421: === tuiui session start (v0.3.3, git x, exe y) ===",
            "1797964362421: apply PowerFormChar",
            r#"1797964362421: apply Launch { name: "Key([ Char('", cwd: Some("/a, command: \"/b") }"#,
            "update: install -> /home/u/.local/bin",
            "1797964362421 apphost: frontend detached; apps stay alive",
        ] {
            assert!(!with(ours), "{ours}");
        }
        for old in [
            "1797964362421 === tuiui session start (v0.3.2, git x, exe y) ===",
            "1797964362421 apply PowerFormChar('x')",
            "1797964362421 ctl: queued Key([115, 51])",
            r#"1797964362421 apply Launch { name: "a", command: "b", args: ["--token=x"], cwd: None }"#,
            r#"1797964362421 launch --place p: ssh ["--token=x"]"#,
            r#"1797964362421 places: running ["list", "--token=x"]"#,
            r#"1797964362421 autoanswer: expired "a question""#,
            "1797964362421 proto: skipping unparseable line (invalid type)",
        ] {
            assert!(with(old), "{old}");
        }
    }
}
