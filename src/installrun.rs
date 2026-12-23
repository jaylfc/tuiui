//! Installs an app of [`crate::installs`] with nobody watching: no terminal, no
//! questions, no way to root. Used by `tuiui store install`, which another program may
//! call from far away, so what may run is fixed here and in `installs.json`.
//!
//! The vendor's installer runs
//! - in a session of its own without a terminal, its input closed, so it cannot
//!   ask, and all of it can be ended together;
//! - with a short list of environment variables ([`KEEP_ENV`]), because the
//!   caller's may hold secrets;
//! - without a way to more rights: on Linux the kernel refuses them
//!   (`no_new_privs`); everywhere a `sudo` that only fails comes first on
//!   `$PATH`.

use crate::installs::{first_in, Install, Source};
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

/// How long an install may take.
pub const LIMIT: Duration = Duration::from_secs(15 * 60);

/// An event at least this often, so a caller that went away is noticed also
/// while the installer says nothing.
pub const ALIVE_EVERY: Duration = Duration::from_secs(5);

/// The variables an installer gets, if they are set. `PATH` is made anew.
const KEEP_ENV: &[&str] = &[
    "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR",
    "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME",
    "http_proxy", "https_proxy", "all_proxy", "no_proxy",
    "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
    "SSL_CERT_FILE", "SSL_CERT_DIR", "CURL_CA_BUNDLE", "NODE_EXTRA_CA_CERTS",
    "NPM_CONFIG_PREFIX", "npm_config_prefix",
];

/// Longest line passed on, in characters; a longer one is cut into pieces. It
/// keeps one event below what a pipe takes at once.
const LINE: usize = 500;

/// Lines passed on per install. The rest is read and dropped.
const LINES: usize = 5000;

/// One program to run, with its arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

/// Why an install did not finish.
#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    /// It took longer than the limit.
    Timeout,
    /// The one who asked is gone.
    Gone,
    /// A step could not start or failed: plain words.
    Failed(String),
}

/// What happens on the way.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Output(String),
    Alive,
}

/// A private folder, removed again: the downloaded script and the `sudo` that
/// fails.
pub struct Work(PathBuf);

impl Work {
    pub fn new() -> std::io::Result<Work> {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        // Whole, also if `$TMPDIR` is not: the installer runs in another folder.
        let mut name = std::path::absolute(std::env::temp_dir())?.join("tuiui-install-XXXXXX").as_os_str().as_bytes().to_vec();
        name.push(0);
        // SAFETY: `name` ends in a zero byte and outlives the call, which only
        // replaces the six X in it.
        if unsafe { libc::mkdtemp(name.as_mut_ptr().cast()) }.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        name.pop();
        let work = Work(PathBuf::from(OsString::from_vec(name)));
        std::fs::create_dir(work.bin())?;
        let sudo = work.bin().join("sudo");
        std::fs::write(&sudo, "#!/bin/sh\necho 'sudo: tuiui installs without root rights' >&2\nexit 1\n")?;
        std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755))?;
        Ok(work)
    }
    fn bin(&self) -> PathBuf {
        self.0.join("bin")
    }
    fn script(&self) -> PathBuf {
        self.0.join("install.sh")
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Whether this process may write to `path`, or could create it.
fn writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Some(there) = path.ancestors().find(|p| p.exists()) else { return false };
    let Ok(c) = std::ffi::CString::new(there.as_os_str().as_bytes()) else { return false };
    // SAFETY: `c` is a valid C string for the call.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

/// Major and minor of `v22.19.0`.
fn node_version(s: &str) -> Option<[u32; 2]> {
    let mut n = s.trim().trim_start_matches('v').split('.').map(|p| p.parse().ok());
    Some([n.next()??, n.next()??])
}

/// Whether we run with root's rights. The installer would have them too, and the
/// protections above would mean nothing.
pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Why `app` cannot be installed here, or `None`.
pub fn why_not(app: &Install, dirs: &[PathBuf]) -> Option<String> {
    if !crate::catalog::runs_on_current_os(&app.name) {
        return Some(format!("not available for {}", crate::catalog::current_os()));
    }
    let missing = |p: &str| first_in(dirs, p).is_none();
    match &app.source {
        Source::Script { .. } => ["curl", "bash"].into_iter().find(|p| missing(p)).map(|p| format!("needs {p}")),
        Source::Npm { .. } => {
            if missing("npm") || missing("node") {
                return Some("needs Node.js with npm".into());
            }
            let [major, minor] = app.node?;
            let node = first_in(dirs, "node")?;
            let have = crate::system::run_capped(node.to_str()?, &["--version"], 5).and_then(|v| node_version(&v));
            match have {
                Some(v) if v >= [major, minor] => None,
                Some([a, b]) => Some(format!("needs Node.js {major}.{minor} or newer, this is {a}.{b}")),
                None => Some(format!("needs Node.js {major}.{minor} or newer")),
            }
        }
    }
}

/// The steps that install `app`. A script is downloaded whole before it runs:
/// piped into a shell, a broken download would run as far as it got.
pub fn steps(app: &Install, dirs: &[PathBuf], home: &Path, work: &Work) -> Result<Vec<Step>, String> {
    let program = |p: &str| first_in(dirs, p).ok_or(format!("needs {p}"));
    let words = |w: &[&str]| w.iter().map(OsString::from).collect::<Vec<_>>();
    match &app.source {
        Source::Script { script, args } => {
            let mut get = words(&["-fsSL", "--proto", "=https", "--tlsv1.2", "--retry", "2", "-o"]);
            get.push(work.script().into());
            get.extend(words(&["--", script]));
            let mut run = vec![work.script().into_os_string()];
            run.extend(args.iter().map(OsString::from));
            Ok(vec![Step { program: program("curl")?, args: get }, Step { program: program("bash")?, args: run }])
        }
        Source::Npm { npm, args } => {
            let exe = program("npm")?;
            let mut run = words(&["install", "-g", "--no-fund", "--no-audit"]);
            let prefix = exe.to_str().and_then(|e| crate::system::run_capped(e, &["prefix", "-g"], 15));
            if !prefix.is_some_and(|p| usable_prefix(Path::new(p.trim()), dirs)) {
                run.push("--prefix".into());
                run.push(home.join(".local").into());
            }
            run.extend(args.iter().map(OsString::from));
            run.extend(words(&["--", npm]));
            Ok(vec![Step { program: exe, args: run }])
        }
    }
}

/// npm's own folder is used if we may write to it and find programs in it. A
/// Node.js of the system has one that only root may change; `~/.local` does it
/// then, which tuiui always searches.
fn usable_prefix(prefix: &Path, dirs: &[PathBuf]) -> bool {
    prefix.is_absolute()
        && dirs.contains(&prefix.join("bin"))
        && writable(&prefix.join("bin"))
        && writable(&prefix.join("lib/node_modules"))
}

/// The steps in words, to show what runs.
pub fn describe(steps: &[Step]) -> String {
    let one = |s: &Step| {
        let name = s.program.file_name().unwrap_or(s.program.as_os_str()).to_string_lossy().into_owned();
        std::iter::once(name).chain(s.args.iter().map(|a| a.to_string_lossy().into_owned())).collect::<Vec<_>>().join(" ")
    };
    steps.iter().map(one).collect::<Vec<_>>().join(" && ")
}

/// Run `steps` one after the other. `tell` gets what happens; if it answers
/// `false`, the install is ended with everything it
/// started (but not what gave itself a session of its own).
pub fn run(
    steps: &[Step],
    dirs: &[PathBuf],
    work: &Work,
    limit: Duration,
    alive_every: Duration,
    tell: &mut dyn FnMut(Event) -> bool,
) -> Result<(), Stopped> {
    let end = Instant::now() + limit;
    let mut lines = 0;
    let path = std::env::join_paths(std::iter::once(work.bin()).chain(dirs.iter().cloned()))
        .map_err(|e| Stopped::Failed(e.to_string()))?;
    for step in steps {
        let name = step.program.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let failed = |e: std::io::Error| Stopped::Failed(format!("{name}: {e}"));
        let (output, input) = std::io::pipe().map_err(failed)?;
        let mut cmd = Command::new(&step.program);
        cmd.args(&step.args)
            .env_clear()
            .envs(KEEP_ENV.iter().filter_map(|k| std::env::var_os(k).map(|v| (k, v))))
            .env("PATH", &path)
            .env("TERM", "dumb")
            .env("NO_COLOR", "1")
            .current_dir(std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into()))
            .stdin(Stdio::null())
            .stdout(input.try_clone().map_err(failed)?)
            .stderr(input);
        // SAFETY: only async-signal-safe system calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                {
                    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                }
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(failed)?;
        // Our copies of the writing end go, so that the output can end.
        drop(cmd);
        let mut child = Group { child, ended: false };
        let (tx, rx) = std::sync::mpsc::sync_channel(64);
        std::thread::spawn(move || read_lines(output, &tx));
        watch(&mut child, &rx, end, alive_every, &mut lines, tell)?;
        let status = child.finish().map_err(failed)?;
        if !status.success() {
            return Err(Stopped::Failed(match status.code() {
                Some(c) => format!("{name} ended with code {c}"),
                None => format!("{name} was ended by a signal"),
            }));
        }
    }
    Ok(())
}

/// Pass the output on until the step has ended.
fn watch(
    child: &mut Group,
    rx: &Receiver<String>,
    end: Instant,
    alive_every: Duration,
    lines: &mut usize,
    tell: &mut dyn FnMut(Event) -> bool,
) -> Result<(), Stopped> {
    let mut told = Instant::now();
    // Set when the step is over: what it wrote last still comes, but a program
    // it left behind may hold the pipe open for ever.
    let mut last: Option<Instant> = None;
    loop {
        let now = Instant::now();
        if last.is_some_and(|l| now >= l) {
            return Ok(());
        }
        if now >= end {
            return Err(Stopped::Timeout);
        }
        if last.is_none() && child.has_ended() {
            last = Some(now + Duration::from_secs(1));
        }
        let event = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(text) => {
                *lines += 1;
                match (*lines).cmp(&LINES) {
                    std::cmp::Ordering::Less => Some(Event::Output(text)),
                    std::cmp::Ordering::Equal => Some(Event::Output("(more output is not shown)".into())),
                    std::cmp::Ordering::Greater => None,
                }
            }
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                if last.is_some() {
                    return Ok(());
                }
                // It closed its output but runs on.
                std::thread::sleep(Duration::from_millis(50));
                None
            }
        };
        let event = event.or_else(|| (told.elapsed() >= alive_every).then_some(Event::Alive));
        if let Some(event) = event {
            told = Instant::now();
            if !tell(event) {
                return Err(Stopped::Gone);
            }
        }
    }
}

/// A child that leads a process group. Dropped, it ends the whole group.
struct Group {
    child: std::process::Child,
    ended: bool,
}

impl Group {
    fn signal(&self, sig: i32) {
        // SAFETY: the child is not collected yet (`finish` does that last), so
        // its pid still names its group and nobody else's.
        unsafe { libc::killpg(self.child.id() as libc::pid_t, sig) };
    }

    /// Whether the child ended; it is not collected.
    fn has_ended(&self) -> bool {
        // SAFETY: a zeroed siginfo_t is valid, and waitid only writes to it.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            libc::waitid(libc::P_PID, self.child.id() as libc::id_t, &mut info, flags) != 0 || info.si_pid() != 0
        }
    }

    /// End what the step left behind, then collect it.
    fn finish(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.signal(libc::SIGKILL);
        self.ended = true;
        self.child.wait()
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        // A moment to clean up, then for good.
        self.signal(libc::SIGTERM);
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end && !self.has_ended() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.finish();
    }
}

/// Read `from` to its end and send it line by line. A carriage return ends a
/// line too: progress bars write one over and over.
fn read_lines(mut from: impl Read, to: &SyncSender<String>) {
    let mut line = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = match from.read(&mut buf) {
            Ok(n) if n > 0 => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            _ => break,
        };
        for &b in &buf[..n] {
            if b == b'\n' || b == b'\r' || line.len() >= 64 * 1024 {
                if !send(&line, to) {
                    return;
                }
                line.clear();
            }
            if b != b'\n' && b != b'\r' {
                line.push(b);
            }
        }
    }
    send(&line, to);
}

fn send(line: &[u8], to: &SyncSender<String>) -> bool {
    let text: Vec<char> = plain(&String::from_utf8_lossy(line)).chars().collect();
    text.chunks(LINE).all(|c| to.send(c.iter().collect()).is_ok())
}

/// `s` without escape sequences and other characters that steer a terminal or
/// turn the direction of text.
pub fn plain(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                Some(' '..='/') => drop(chars.next()),
                _ => {}
            },
            '\t' => out.push(' '),
            c if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') => {}
            c => out.push(c),
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<Step> {
        vec![Step { program: "/bin/sh".into(), args: vec!["-c".into(), script.into()] }]
    }

    fn go(steps: &[Step], limit: u64, tell: &mut dyn FnMut(Event) -> bool) -> Result<(), Stopped> {
        let dirs = [PathBuf::from("/usr/bin"), PathBuf::from("/bin")];
        let work = Work::new().unwrap();
        run(steps, &dirs, &work, Duration::from_secs(limit), Duration::from_millis(200), tell)
    }

    /// The result and the lines of a script.
    fn lines(script: &str) -> (Result<(), Stopped>, Vec<String>) {
        let mut out = Vec::new();
        let r = go(&sh(script), 20, &mut |e| {
            if let Event::Output(t) = e {
                out.push(t);
            }
            true
        });
        (r, out)
    }

    /// Wait until no process has `pid` any more.
    fn gone(pid: i32) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            // SAFETY: signal 0 only asks.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn output_comes_line_by_line_and_plain() {
        let (r, out) = lines(r"printf 'a\033[31mb\033[0m\r50%%\r'; echo err >&2; printf 'no end'");
        assert_eq!(r, Ok(()));
        assert_eq!(out, ["ab", "50%", "err", "no end"]);
    }

    #[test]
    fn it_cannot_ask() {
        let (r, out) = lines("read x; echo \"in $?\"; (: </dev/tty) 2>/dev/null || echo no terminal");
        assert_eq!(r, Ok(()));
        assert_eq!(out, ["in 1", "no terminal"]);
    }

    #[test]
    fn it_gets_no_more_rights() {
        let (r, out) = lines("sudo true || echo refused; grep NoNewPrivs /proc/self/status 2>/dev/null; true");
        assert_eq!(r, Ok(()));
        assert_eq!(out[..2], ["sudo: tuiui installs without root rights", "refused"]);
        if cfg!(target_os = "linux") {
            assert_eq!(out[2], "NoNewPrivs: 1");
        }
    }

    #[test]
    fn it_gets_only_the_listed_variables() {
        let (r, out) = lines("env");
        assert_eq!(r, Ok(()));
        // The test runner sets this one for us.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        for l in &out {
            let k = l.split('=').next().unwrap();
            // The shell sets the last three itself.
            assert!(KEEP_ENV.contains(&k) || ["PATH", "TERM", "NO_COLOR", "PWD", "SHLVL", "_"].contains(&k), "{l}");
        }
    }

    #[test]
    fn a_failure_says_which_program_and_ends_the_rest() {
        let mut steps = sh("exit 3");
        steps.extend(sh("echo never"));
        let mut out = 0;
        let r = go(&steps, 20, &mut |e| {
            out += (e != Event::Alive) as usize;
            true
        });
        assert_eq!(r, Err(Stopped::Failed("sh ended with code 3".into())));
        assert_eq!(out, 0);
    }

    /// Too late: the installer and what it started are ended.
    #[test]
    fn the_limit_ends_all_of_it() {
        let mut pid = 0;
        let r = go(&sh("sleep 100 & echo $!; wait"), 1, &mut |e| {
            if let Event::Output(t) = e {
                pid = t.parse().unwrap();
            }
            true
        });
        assert_eq!(r, Err(Stopped::Timeout));
        assert!(pid > 0 && gone(pid));
    }

    /// The caller goes away while the installer says nothing.
    #[test]
    fn a_caller_that_left_ends_a_silent_install() {
        let mut pid = 0;
        let start = Instant::now();
        let r = go(&sh("echo $$; exec sleep 100"), 50, &mut |e| match e {
            Event::Output(t) => {
                pid = t.parse().unwrap();
                true
            }
            Event::Alive => false,
        });
        assert_eq!(r, Err(Stopped::Gone));
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(pid > 0 && gone(pid));
    }

    /// A program left behind holds the output open: no waiting for it, and it
    /// does not stay.
    #[test]
    fn a_program_left_behind_does_not_hold_the_install() {
        let start = Instant::now();
        let (r, out) = lines("sleep 100 & echo $!");
        assert_eq!(r, Ok(()));
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(gone(out[0].parse().unwrap()));
    }

    #[test]
    fn long_lines_are_cut_and_endless_output_ends() {
        let (r, out) = lines("head -c 1200 /dev/zero | tr '\\0' x; echo; yes | head -n 20000");
        assert_eq!(r, Ok(()));
        assert_eq!(out[..3].iter().map(String::len).collect::<Vec<_>>(), [500, 500, 200]);
        assert_eq!(out.len(), LINES);
        assert_eq!(out[LINES - 1], "(more output is not shown)");
    }

    /// The steps of a script: downloaded over https only, then run with the
    /// entry's arguments, each one a word of its own.
    #[test]
    fn a_script_is_fetched_whole_then_run() {
        let dirs = crate::installs::search_dirs();
        let work = Work::new().unwrap();
        let app = crate::installs::by_id("hermes").unwrap();
        let s = steps(app, &dirs, Path::new("/home/x"), &work).unwrap();
        assert_eq!(s.len(), 2);
        assert!(describe(&s[..1]).starts_with("curl -fsSL --proto =https "));
        assert!(describe(&s[..1]).ends_with(" -- https://hermes-agent.nousresearch.com/install.sh"));
        assert_eq!(s[1].args[0], work.script());
        assert_eq!(s[1].args[1], "--non-interactive");
    }

    #[test]
    fn npm_goes_to_the_home_folder_unless_its_own_is_ours() {
        let dirs = [PathBuf::from("/usr/bin"), std::env::temp_dir().join("bin")];
        assert!(usable_prefix(&std::env::temp_dir(), &dirs));
        assert!(!usable_prefix(Path::new("/proc"), &dirs), "not searched, not writable");
        assert!(!usable_prefix(&std::env::temp_dir().join("x"), &dirs), "not searched");
        assert!(!usable_prefix(Path::new(""), &dirs));
    }

    #[test]
    fn node_versions_compare() {
        assert_eq!(node_version("v22.19.0\n"), Some([22, 19]));
        assert!(node_version("v9.11.2").unwrap() < [22, 19]);
        assert_eq!(node_version("unknown"), None);
    }

    #[test]
    fn the_work_folder_is_private_and_goes_away() {
        let work = Work::new().unwrap();
        let dir = work.0.clone();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        drop(work);
        assert!(!dir.exists());
    }
}
