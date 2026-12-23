//! The connection of the machine switcher: mosh when both machines have it and
//! it gets through, else ssh.
//!
//! mosh keeps a session through a change of network and a closed lid, and
//! answers a key at once on a slow line. It is a program of its own that the
//! person has installed; tuiui only starts it. All of this runs in the client,
//! which owns the real terminal at that moment (see `run_switch` in `main`).
//!
//! In order: one shared ssh connection, so that a password is asked for once;
//! one look at the other machine over it; a trial of mosh in a hidden terminal,
//! because mosh does not give up when its packets do not arrive; then the
//! session itself.

use crate::systems::{attach_command, attach_script, sh_quote, SwitchSpec};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The first version that passes on 24-bit colour and the clipboard.
const OLDEST: Version = Version(1, 4);
/// How long the trial may take. It needs about half a second when it works.
const TRIAL: Duration = Duration::from_secs(4);
/// How long the look at the other machine may take.
const LOOK: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub struct Version(u32, u32);

impl Version {
    /// From `mosh 1.4.0 [build ...]` or `mosh-server (mosh 1.4.0) [build ...]`.
    fn parse(said: &str) -> Option<Version> {
        said.split("mosh ").skip(1).find_map(|rest| {
            let mut n = rest.split(|c: char| !c.is_ascii_digit());
            Some(Version(n.next()?.parse().ok()?, n.next()?.parse().ok()?))
        })
    }
}

/// Why a connection goes over ssh. The text is what the person reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Why {
    NotHere,
    OldHere,
    NoUtf8,
    NoAnswer,
    NotThere,
    OldThere,
    DidNotStart,
    NotReached,
}

impl Why {
    pub fn text(self) -> &'static str {
        match self {
            Why::NotHere => "mosh is not installed on this machine, using ssh",
            Why::OldHere => "mosh on this machine is older than 1.4, using ssh",
            Why::NoUtf8 => "mosh needs a terminal with UTF-8, using ssh",
            Why::NoAnswer => "could not see whether mosh is installed there, using ssh",
            Why::NotThere => "mosh is not installed there, using ssh",
            Why::OldThere => "mosh there is older than 1.4, using ssh",
            Why::DidNotStart => "mosh did not start, using ssh",
            Why::NotReached => "mosh could not reach it, using ssh",
        }
    }
}

/// The programs to start; a test names its own.
pub struct Programs {
    pub ssh: String,
    pub mosh: String,
}

impl Default for Programs {
    fn default() -> Self {
        Programs { ssh: "ssh".into(), mosh: "mosh".into() }
    }
}

/// Whether mosh can run on this machine.
fn here(p: &Programs) -> Result<(), Why> {
    let said = crate::system::run_capped(&p.mosh, &["--version"], 5).ok_or(Why::NotHere)?;
    match Version::parse(&said) {
        Some(v) if v >= OLDEST => {}
        _ => return Err(Why::OldHere),
    }
    let var = |k| std::env::var(k).ok();
    if is_utf8(var("LC_ALL"), var("LC_CTYPE"), var("LANG")) { Ok(()) } else { Err(Why::NoUtf8) }
}

/// The first of the three that is set decides, as in the C library.
fn is_utf8(all: Option<String>, ctype: Option<String>, lang: Option<String>) -> bool {
    let set = [all, ctype, lang].into_iter().flatten().find(|v| !v.is_empty());
    set.is_some_and(|v| {
        let v = v.to_ascii_lowercase();
        v.contains("utf-8") || v.contains("utf8")
    })
}

/// What is run there to find mosh. A login that is not interactive often lacks
/// the folders of Homebrew. The marks keep a talkative startup file out of it.
const LOOK_SCRIPT: &str = "echo @@tuiui; \
PATH=\"$PATH:/opt/homebrew/bin:/usr/local/bin:/home/linuxbrew/.linuxbrew/bin:$HOME/.local/bin\"; \
m=$(command -v mosh-server) && echo \"mosh=$m\" && \"$m\" --version 2>&1 | head -n 1; echo @@end";

/// The path of mosh-server there, from what [`LOOK_SCRIPT`] printed.
fn there(said: &str) -> Result<String, Why> {
    let said = said.split("@@tuiui").nth(1).and_then(|s| s.split_once("@@end")).ok_or(Why::NoAnswer)?.0;
    let path = said.lines().find_map(|l| l.trim_end().strip_prefix("mosh=")).ok_or(Why::NotThere)?;
    if !path.starts_with('/') {
        return Err(Why::NotThere);
    }
    match Version::parse(said.split_once(path).map_or("", |(_, rest)| rest)) {
        Some(v) if v >= OLDEST => Ok(path.to_string()),
        _ => Err(Why::OldThere),
    }
}

/// One ssh connection that everything else goes over. Its socket is in a folder
/// that only this person can open; both are gone at the end, also after an
/// error. ssh closes it by itself after a minute without use, for the case that
/// this process is killed.
struct Shared<'a> {
    dir: PathBuf,
    spec: &'a SwitchSpec,
    ssh: &'a str,
}

/// What came of opening it.
enum Opened<'a> {
    Shared(Shared<'a>),
    /// ssh itself failed and has said why.
    Failed(ExitStatus),
    /// Only the sharing does not work here.
    NotShared,
}

impl<'a> Shared<'a> {
    fn open(spec: &'a SwitchSpec, ssh: &'a str) -> io::Result<Opened<'a>> {
        let Ok(dir) = private_dir() else { return Ok(Opened::NotShared) };
        let shared = Shared { dir, spec, ssh };
        // ssh gives up a connection whose socket it cannot make, so try first.
        if UnixListener::bind(shared.socket()).is_err() {
            return Ok(Opened::NotShared);
        }
        std::fs::remove_file(shared.socket())?;
        let status = shared
            .command(&["-o", "ControlMaster=yes", "-o", "ControlPersist=60"])
            .arg(&spec.host)
            .arg("true")
            .status()?;
        // 255 is ssh's own failure, no code a signal.
        if matches!(status.code(), Some(255) | None) {
            return Ok(Opened::Failed(status));
        }
        Ok(if shared.socket().exists() { Opened::Shared(shared) } else { Opened::NotShared })
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("s")
    }

    /// `ssh` with the socket, the port and `more`; the host comes after it.
    fn command(&self, more: &[&str]) -> Command {
        let mut c = Command::new(self.ssh);
        c.args(self.args(more));
        c
    }

    fn args(&self, more: &[&str]) -> Vec<String> {
        let mut a = vec!["-S".to_string(), self.socket().display().to_string()];
        a.extend(more.iter().map(|s| s.to_string()));
        if let Some(p) = self.spec.port {
            a.extend(["-p".into(), p.to_string()]);
        }
        a
    }

    /// Without the connection these fail at once, they never ask for anything.
    const OVER_IT: [&'static str; 4] = ["-o", "ControlMaster=no", "-o", "BatchMode=yes"];

    /// What `script` prints there.
    fn ask(&self, script: &str) -> Option<String> {
        let mut args = self.args(&Self::OVER_IT);
        args.extend([self.spec.host.clone(), format!("sh -c {}", sh_quote(script))]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        crate::system::run_capped(self.ssh, &args, LOOK.as_secs())
    }

    /// mosh over this connection, running `command` there.
    fn mosh(&self, server: &str, truecolor: bool, command: &[&str]) -> Vec<String> {
        let ssh: Vec<String> = std::iter::once(self.ssh.to_string()).chain(self.args(&Self::OVER_IT)).map(|a| sh_quote(&a)).collect();
        // What the terminal here can do must not be read from the names of
        // another one that a startup file there has set: mosh passes on
        // colours and the clipboard, but no pictures.
        let color = if truecolor { "COLORTERM=truecolor " } else { "" };
        let mut a = vec![
            format!("--ssh={}", ssh.join(" ")),
            format!(
                "--server=env -u TERM_PROGRAM -u TUIUI_ORIG_TERM -u TUIUI_GRAPHICS {color}\
MOSH_SERVER_NETWORK_TMOUT=604800 MOSH_SERVER_SIGNAL_TMOUT=60 {}",
                sh_quote(server)
            ),
            // The address the other machine sees itself under: the way mosh
            // finds it otherwise does not run over a shared connection.
            "--experimental-remote-ip=remote".into(),
            "--".into(),
            self.spec.host.clone(),
        ];
        a.extend(command.iter().map(|s| s.to_string()));
        a
    }
}

impl Drop for Shared<'_> {
    fn drop(&mut self) {
        if self.socket().exists() {
            let _ = self
                .command(&["-O", "exit"])
                .arg(&self.spec.host)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = std::fs::remove_file(self.socket());
        }
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// A new folder that only this person can open. The path of a socket may have
/// about 100 bytes and ssh adds some, so a long `TMPDIR` is not used.
fn private_dir() -> io::Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let bases = runtime.into_iter().chain([std::env::temp_dir(), PathBuf::from("/tmp")]);
    let mut last = io::Error::other("no folder for the connection");
    for base in bases.filter(|b| b.is_absolute() && b.as_os_str().len() <= 50) {
        for n in 0..20u32 {
            let t = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.subsec_nanos());
            let dir = base.join(format!("tuiui-{:x}-{:x}", std::process::id(), t.wrapping_add(n)));
            // Fails if anything has that name already, a link too.
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(dir),
                Err(e) => last = e,
            }
        }
    }
    Err(last)
}

/// To the log, and with `TUIUI_DEBUG` to the terminal too. Neither the password
/// nor the key of a mosh session is ever in one of these lines.
fn log(line: &str) {
    crate::dbg_log(&format!("switch: {line}"));
    if std::env::var_os("TUIUI_DEBUG").is_some() {
        eprintln!("tuiui: {line}");
    }
}

/// A command as it is typed in a shell.
fn shown(program: &str, args: &[String]) -> String {
    std::iter::once(program).chain(args.iter().map(String::as_str)).map(sh_quote).collect::<Vec<_>>().join(" ")
}

/// Run mosh once with `true` in a terminal nobody sees. It ends by itself only
/// if its packets get through; without them it waits for ever.
fn trial(mosh: &str, args: &[String]) -> Result<(), Why> {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    let pty = native_pty_system().openpty(PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 }).map_err(|_| Why::DidNotStart)?;
    let mut cmd = CommandBuilder::new(mosh);
    cmd.args(args);
    if let Ok(dir) = std::env::current_dir() {
        cmd.cwd(dir);
    }
    let mut child = pty.slave.spawn_command(cmd).map_err(|_| Why::DidNotStart)?;
    drop(pty.slave);
    // Somebody has to read what it draws, or it stops at a full buffer.
    let (tell, drawn) = std::sync::mpsc::channel();
    if let Ok(mut out) = pty.master.try_clone_reader() {
        std::thread::spawn(move || {
            let mut start = Vec::new();
            let _ = io::Read::read_to_end(&mut io::Read::take(&mut out, 2000), &mut start);
            let _ = tell.send(start);
            let _ = io::copy(&mut out, &mut io::sink());
        });
    }
    let end = Instant::now() + TRIAL;
    loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => return Ok(()),
            Ok(Some(s)) => {
                // The end of the pty ends the reader; not waited for longer.
                let start = drawn.recv_timeout(Duration::from_millis(500)).unwrap_or_default();
                log(&format!("the trial of mosh ended with {}: {:?}", s.exit_code(), String::from_utf8_lossy(&start)));
                return Err(Why::DidNotStart);
            }
            Err(_) => return Err(Why::DidNotStart),
            Ok(None) if Instant::now() >= end => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    // It leads a group of its own, with the ssh it started in it.
    if let Some(pid) = child.process_id() {
        // SAFETY: plain system call. The child is not waited for yet, so its
        // number cannot belong to anybody else.
        unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
    }
    let _ = child.wait();
    Err(Why::NotReached)
}

/// Whether mosh works to that machine: the path of mosh-server there.
fn choose(shared: &Shared, mosh: &str) -> Result<String, Why> {
    let said = shared.ask(LOOK_SCRIPT);
    log(&format!("looked for mosh there: {said:?}"));
    let server = there(&said.ok_or(Why::NoAnswer)?)?;
    let args = shared.mosh(&server, false, &["true"]);
    log(&format!("trial: {}", shown(mosh, &args)));
    let start = Instant::now();
    trial(mosh, &args)?;
    log(&format!("the trial got through in {} ms", start.elapsed().as_millis()));
    Ok(server)
}

/// Connect to the machine of `spec` and stay until the session there ends.
/// `say` gets the lines for the person.
pub fn connect(spec: &SwitchSpec, p: &Programs, truecolor: bool, say: &mut dyn FnMut(&str)) -> io::Result<ExitStatus> {
    let plain = || Command::new("sh").arg("-c").arg(attach_script(spec, &p.ssh)).status();
    if spec.ssh_only || !crate::systems::is_target(&spec.host) {
        return plain();
    }
    if let Err(why) = here(p) {
        say(why.text());
        return plain();
    }
    let shared = match Shared::open(spec, &p.ssh)? {
        Opened::Shared(s) => s,
        Opened::Failed(status) => return Ok(status),
        Opened::NotShared => {
            say("could not set up mosh, using ssh");
            return plain();
        }
    };
    match choose(&shared, &p.mosh) {
        Ok(server) => {
            say("using mosh. It does not show pictures; for those, set `ssh_only = true` for this machine in systems.toml");
            let run = attach_command(spec, true);
            let args = shared.mosh(&server, truecolor, &["sh", "-c", &run]);
            log(&format!("runs {}", shown(&p.mosh, &args)));
            Command::new(&p.mosh).args(args).status()
        }
        Err(why) => {
            say(why.text());
            shared.command(&["-t", "-o", "ControlMaster=no"]).arg(&spec.host).arg(attach_command(spec, false)).status()
        }
    }
}

/// Where a machine keeps which mosh-server its desktop was last opened through.
const SERVER_FILE: &str = "$HOME/.cache/tuiui/mosh-server";

/// Run there before tuiui, in a shell. A mosh client that died, with its
/// machine or its battery, leaves its session there, and tuiui serves one
/// client at a time. The signal ends mosh-server only if nothing came from its
/// client for 60 seconds. The number alone may belong to another program by
/// now, so the time it started is compared too. Leaves `$old` at 1 if the
/// session goes on.
pub(crate) fn end_dead_session() -> String {
    format!(
        "old=0; if [ -s \"{SERVER_FILE}\" ]; then read -r p t < \"{SERVER_FILE}\"; \
if [ -n \"$t\" ] && [ \"$(echo $(LC_ALL=C ps -o lstart= -p \"$p\" 2>/dev/null))\" = \"$t\" ]; then \
kill -USR1 \"$p\" 2>/dev/null; old=1; \
for i in 1 2 3 4 5 6 7 8 9 10; do sleep 0.2; kill -0 \"$p\" 2>/dev/null || {{ old=0; break; }}; done; \
[ $old = 0 ] || echo \"tuiui: a mosh connection to this desktop is still open. If its machine is gone, it ends a minute after the last sign of it.\"; \
fi; fi; "
    )
}

/// Run there in a session of mosh: note its server for [`end_dead_session`].
pub(crate) fn note_session() -> String {
    format!(
        "if [ $old = 0 ]; then mkdir -p \"$HOME/.cache/tuiui\" && \
echo \"$PPID\" $(LC_ALL=C ps -o lstart= -p \"$PPID\") > \"{SERVER_FILE}\"; fi; "
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_from_both_programs() {
        assert_eq!(Version::parse("mosh 1.4.0 [build mosh 1.4.0]"), Some(Version(1, 4)));
        assert_eq!(Version::parse("mosh-server (mosh 1.3.2) [build mosh 1.3.2]"), Some(Version(1, 3)));
        assert_eq!(Version::parse("nothing"), None);
        assert!(Version(1, 10) > OLDEST && Version(2, 0) > OLDEST && Version(1, 3) < OLDEST);
    }

    #[test]
    fn the_answer_of_the_other_machine_is_read_between_the_marks() {
        let ok = "Welcome! mosh=no\n@@tuiui\nmosh=/opt/homebrew/bin/mosh-server\nmosh-server (mosh 1.4.0) [build x]\n@@end\n";
        assert_eq!(there(ok), Ok("/opt/homebrew/bin/mosh-server".into()));
        assert_eq!(there("@@tuiui\n@@end\n"), Err(Why::NotThere));
        assert_eq!(there("@@tuiui\nmosh=/usr/bin/mosh-server\nmosh-server (mosh 1.3.2)\n@@end"), Err(Why::OldThere));
        assert_eq!(there("@@tuiui\nmosh=/usr/bin/mosh-server\n@@end"), Err(Why::OldThere), "no version");
        assert_eq!(there("This account is not available."), Err(Why::NoAnswer));
        assert_eq!(there("@@tuiui\nmosh=/usr/bin/mosh-server"), Err(Why::NoAnswer), "cut off");
    }

    #[test]
    fn the_first_language_setting_decides() {
        let s = |v: &str| Some(v.to_string());
        assert!(is_utf8(None, None, s("en_US.UTF-8")) && is_utf8(None, s("C.utf8"), None));
        assert!(!is_utf8(s("C"), None, s("en_US.UTF-8")) && !is_utf8(None, None, None));
        assert!(is_utf8(s(""), None, s("en_US.UTF-8")), "an empty one counts as not set");
    }

    #[test]
    fn the_folder_is_private_and_short() {
        use std::os::unix::fs::PermissionsExt;
        let (a, b) = (private_dir().unwrap(), private_dir().unwrap());
        for d in [&a, &b] {
            assert_eq!(std::fs::metadata(d).unwrap().permissions().mode() & 0o777, 0o700);
            assert!(d.as_os_str().len() < 80, "{}", d.display());
            std::fs::remove_dir(d).unwrap();
        }
        assert_ne!(a, b);
    }
}
