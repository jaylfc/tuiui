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
pub mod atstart;
pub mod comeback;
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
pub mod systemsprov;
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
pub mod stopnote;
pub mod restartargs;
pub mod seats;
pub mod seatwatch;
pub mod places;
pub mod usershell;
pub mod tmux;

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
pub(crate) const DBG_LOG_HEADER: &str = "=== tuiui debug log ===";

/// Whether a version before 0.3.3 wrote to this log: it logged typed text (also
/// a password) and launch arguments. Its lines start `<ms> `, ours `<ms>: `, so
/// each one is told apart, also one added after the log was emptied (a rollback,
/// or an old daemon still running for another instance). Lines of an old app
/// server do not count: it holds no such text, and may run on for weeks.
fn log_is_from_older_version(mut log: impl std::io::BufRead) -> std::io::Result<bool> {
    let old_line = |l: &[u8]| {
        let digits = l.iter().take_while(|b| b.is_ascii_digit()).count();
        digits > 0 && l[digits..].starts_with(b" ") && !l[digits..].starts_with(b" apphost: ")
    };
    let mut line = Vec::new();
    let mut first = true;
    while log.read_until(b'\n', &mut line)? > 0 {
        if old_line(&line) || first && !line.starts_with(DBG_LOG_HEADER.as_bytes()) {
            return Ok(true);
        }
        first = false;
        line.clear();
    }
    Ok(false)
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
    let from_older = |f| log_is_from_older_version(std::io::BufReader::new(f));
    if std::fs::File::open(path).and_then(from_older).unwrap_or(false) {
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
    if let Some(home) = dirs::home_dir() {
        append_log(&home.join("tuiui-debug.log"), msg);
    }
}

/// Add `msg` to the log at `path` as one line. Several processes write to the
/// same log, so the line goes out in a single write, or it mixes with theirs. A
/// line break in it is escaped: what follows could look like a line of an older
/// version, and then the next start empties the log.
fn append_log(path: &std::path::Path, msg: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path) else { return };
    let mut len = f.metadata().map_or(1, |m| m.len());
    let mut text = String::new();
    // Events are low-frequency, so looking at the size each time costs nothing.
    let reset = len > DBG_LOG_MAX_BYTES && f.set_len(0).is_ok();
    if reset {
        len = 0;
    }
    if len == 0 {
        text += &format!("{DBG_LOG_HEADER}\n");
    }
    if reset {
        text += &format!("=== log reset (exceeded {DBG_LOG_MAX_BYTES} bytes) ===\n");
    }
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    text += &format!("{ms}: {}\n", msg.replace('\n', "\\n").replace('\r', "\\r"));
    let _ = f.write_all(text.as_bytes());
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
        let old_log = |log: &str| log_is_from_older_version(log.as_bytes()).unwrap();
        let with = |line: &str| old_log(&format!("{DBG_LOG_HEADER}\n1797964362421: ours\n{line}\n"));
        assert!(!old_log(""));
        assert!(old_log("1797964362421: no header\n"));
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

    /// A log of its own, gone at the end.
    struct Log(std::path::PathBuf);

    impl Log {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!("tuiui-log-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_file(&path);
            Log(path)
        }

        fn read(&self) -> String {
            std::fs::read_to_string(&self.0).unwrap()
        }
    }

    impl Drop for Log {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn a_line_break_in_a_message_does_not_empty_the_log_at_the_next_start() {
        let log = Log::new("break");
        append_log(&log.0, "launch notes\n123 item\r\n456 item");
        let before = log.read();
        assert_eq!(before.lines().count(), 2, "the header and one line: {before}");
        assert!(before.ends_with(": launch notes\\n123 item\\r\\n456 item\n"), "{before}");
        secure_old_log(&log.0);
        assert_eq!(log.read(), before);
        // One old line is still enough.
        std::fs::write(&log.0, format!("{before}1797964362421 apply PowerFormChar('x')\n")).unwrap();
        secure_old_log(&log.0);
        assert_eq!(log.read(), "");
    }

    /// Each one opens the file for itself, as the daemon and the app server do.
    #[test]
    fn lines_of_several_writers_do_not_mix() {
        let log = Log::new("mix");
        std::thread::scope(|s| {
            for w in 0..4 {
                let path = &log.0;
                s.spawn(move || (0..500).for_each(|i| append_log(path, &format!("writer {w} line {i} end"))));
            }
        });
        let text = log.read();
        let (header, lines): (Vec<&str>, Vec<&str>) = text.lines().partition(|l| *l == DBG_LOG_HEADER);
        assert!(!header.is_empty() && text.starts_with(DBG_LOG_HEADER));
        assert_eq!(lines.len(), 2000);
        for l in lines {
            let (ms, msg) = l.split_once(": ").unwrap_or(("", ""));
            let whole = msg.starts_with("writer ") && msg.ends_with(" end") && msg.matches("writer").count() == 1;
            assert!(whole && !ms.is_empty() && ms.bytes().all(|b| b.is_ascii_digit()), "{l:?}");
        }
    }

    #[test]
    fn a_log_that_grew_too_large_starts_again_with_its_header() {
        let log = Log::new("full");
        std::fs::write(&log.0, vec![b'x'; DBG_LOG_MAX_BYTES as usize + 1]).unwrap();
        append_log(&log.0, "after");
        let text = log.read();
        assert!(text.starts_with(&format!("{DBG_LOG_HEADER}\n=== log reset ")) && text.ends_with(": after\n"), "{text}");
        assert_eq!(text.lines().count(), 3);
    }
}
