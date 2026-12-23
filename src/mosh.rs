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
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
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
        said.split("mosh ").skip(1).find_map(Version::of)
    }

    /// From what starts with the number: `1.4.0-1+b2`, also after an epoch.
    fn of(number: &str) -> Option<Version> {
        let number = number.split_once(':').filter(|(e, _)| e.chars().all(|c| c.is_ascii_digit())).map_or(number, |(_, n)| n);
        let mut n = number.split(|c: char| !c.is_ascii_digit());
        Some(Version(n.next()?.parse().ok()?, n.next()?.parse().ok()?))
    }
}

/// Why a connection goes over ssh. The text is what the person reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Why {
    NotHere,
    OldOfferHere,
    NoAnswerHere,
    OldHere,
    NoUtf8,
    NoAnswer,
    NotThere,
    OldOfferThere,
    OldThere,
    DidNotStart,
    NotReached,
}

impl Why {
    pub fn text(self) -> &'static str {
        match self {
            Why::NotHere => "mosh is not installed on this machine, using ssh",
            Why::OldOfferHere => "mosh is not installed on this machine and the version its packages have is older than 1.4, using ssh",
            Why::NoAnswerHere => "mosh on this machine did not answer, using ssh",
            Why::OldHere => "mosh on this machine is older than 1.4, using ssh",
            Why::NoUtf8 => "mosh needs a terminal with UTF-8, using ssh",
            Why::NoAnswer => "could not see whether mosh is installed there, using ssh",
            Why::NotThere => "mosh is not installed there, using ssh",
            Why::OldOfferThere => "mosh is not installed there and the version its packages have is older than 1.4, using ssh",
            Why::OldThere => "mosh there is older than 1.4, using ssh",
            Why::DidNotStart => "mosh did not start, using ssh",
            Why::NotReached => "mosh could not reach it, using ssh",
        }
    }
}

/// The programs to start and the file with the machines on which mosh is not
/// wanted; a test names its own.
pub struct Programs {
    pub ssh: String,
    pub mosh: String,
    /// The shell that looks for a way to install mosh on this machine, and that
    /// does it. A test must never name a real one: it could reach the real sudo.
    pub sh: String,
    pub not_wanted: Option<PathBuf>,
}

/// The person at the terminal.
pub trait Person {
    fn tell(&mut self, line: &str);
    /// `None` if there was no answer, for example because the input ended.
    fn agrees(&mut self, question: &str) -> Option<bool>;
    /// mosh works to the machine of `spec`, and its session starts now.
    fn uses_mosh(&mut self, _spec: &SwitchSpec) {}
}

/// The person in front of the terminal of this process.
pub struct AtTerminal {
    /// See [`Person::uses_mosh`].
    pub uses_mosh: fn(&SwitchSpec),
}

impl Person for AtTerminal {
    fn tell(&mut self, line: &str) {
        println!("tuiui: {line}");
        crate::dbg_log(&format!("switch: {line}"));
    }

    /// Only a clear answer counts: a stray Enter neither installs anything nor
    /// is kept as a no, and what was typed before the question is no answer.
    fn agrees(&mut self, question: &str) -> Option<bool> {
        loop {
            // SAFETY: plain system call on our own standard input.
            unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
            print!("tuiui: {question} [y/n] ");
            let _ = io::Write::flush(&mut io::stdout());
            let mut line = String::new();
            if io::stdin().read_line(&mut line).ok()? == 0 {
                println!();
                return None;
            }
            match line.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => return Some(true),
                "n" | "no" => return Some(false),
                _ => {}
            }
        }
    }

    fn uses_mosh(&mut self, spec: &SwitchSpec) {
        (self.uses_mosh)(spec)
    }
}

/// `text` as it can be shown: a name must not be able to change the lines
/// around it, or the order in which they are read.
pub fn plain(text: &str) -> String {
    let changes = |c: char| c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    text.chars().filter(|c| !changes(*c)).collect()
}

impl Default for Programs {
    fn default() -> Self {
        Programs { ssh: "ssh".into(), mosh: "mosh".into(), sh: "sh".into(), not_wanted: crate::systems::no_mosh_path() }
    }
}

/// Where Homebrew puts programs. A tuiui that was not started from a login
/// shell often lacks these on its PATH, also right after an installation.
const BREW: [&str; 3] = ["/opt/homebrew/bin", "/usr/local/bin", "/home/linuxbrew/.linuxbrew/bin"];

/// `name` if it is on `path` or a path itself, else the whole path of it in the
/// first of `dirs` that has it. `None` if it is nowhere.
fn find(name: &str, path: Option<std::ffi::OsString>, dirs: &[&str]) -> Option<String> {
    let is_file = |f: &str| std::path::Path::new(f).is_file();
    if name.contains('/') {
        return is_file(name).then(|| name.to_string());
    }
    if path.is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file())) {
        return Some(name.to_string());
    }
    dirs.iter().map(|d| format!("{d}/{name}")).find(|f| is_file(f))
}

/// Whether mosh can run on this machine, and how it is called.
fn here(p: &Programs, utf8: bool) -> Result<String, Why> {
    // First: without it an installation would not help.
    if !utf8 {
        return Err(Why::NoUtf8);
    }
    let mosh = find(&p.mosh, std::env::var_os("PATH"), &BREW).ok_or(Why::NotHere)?;
    // It is there, so whatever went wrong, installing it is not the answer.
    let said = crate::system::run_capped(&mosh, &["--version"], 5).ok_or(Why::NoAnswerHere)?;
    match Version::parse(&said) {
        Some(v) if v >= OLDEST => Ok(mosh),
        _ => Err(Why::OldHere),
    }
}

/// The first of the three that is set decides, as in the C library.
fn is_utf8(all: Option<String>, ctype: Option<String>, lang: Option<String>) -> bool {
    let set = [all, ctype, lang].into_iter().flatten().find(|v| !v.is_empty());
    set.is_some_and(|v| {
        let v = v.to_ascii_lowercase();
        v.contains("utf-8") || v.contains("utf8")
    })
}

/// What is run there to find mosh, or else what could install it. A login that
/// is not interactive often lacks the folders of Homebrew. The marks keep a
/// talkative startup file out of it. `offers` is the version that the first
/// package manager would install, if it knows without asking the network.
const LOOK_SCRIPT: &str = "echo @@tuiui; \
PATH=\"$PATH:/opt/homebrew/bin:/usr/local/bin:/home/linuxbrew/.linuxbrew/bin:$HOME/.local/bin\"; \
m=$(command -v mosh-server) && echo \"mosh=$m\" && \"$m\" --version 2>&1 | head -n 1; \
echo \"user=$(id -u)\"; command -v sudo >/dev/null && echo sudo=yes; \
for p in brew apt-get dnf pacman; do m=$(command -v $p) && echo \"$p=$m\"; done; \
export LC_ALL=C; v=; \
if command -v apt-get >/dev/null; then v=$(apt-cache policy mosh 2>/dev/null | sed -n 's/^ *Candidate: *//p'); \
elif command -v dnf >/dev/null; then v=$(timeout 4 dnf -q -C info mosh 2>/dev/null | sed -n 's/^Version *: *//p' | tail -n 1); \
elif command -v pacman >/dev/null; then v=$(pacman -Si mosh 2>/dev/null | sed -n 's/^Version *: *//p' | head -n 1); fi; \
echo \"offers=$v\"; \
(. /etc/os-release && echo \"os=$ID $VERSION_ID\") 2>/dev/null; echo @@end";

/// Systems whose own packages have a mosh older than [`OLDEST`] before this
/// version. Looked at only if the package manager does not know what it offers,
/// for example because its lists were never fetched.
const OLD_BEFORE: [(&str, u32, u32); 3] = [("ubuntu", 24, 4), ("debian", 12, 0), ("raspbian", 12, 0)];

/// Why there is no command that installs mosh.
#[derive(Clone, Copy, Debug, PartialEq)]
enum NoWay {
    /// None that tuiui knows.
    Unknown,
    /// It would install a mosh that tuiui does not use.
    TooOld,
}

/// The command that installs mosh on the machine that printed `said`, as the
/// person gets to see it and as it is run.
fn install_command(said: &str) -> Result<String, NoWay> {
    let said = said.split("@@tuiui").nth(1).and_then(|s| s.split_once("@@end")).ok_or(NoWay::Unknown)?.0;
    let value = |key: &str| said.lines().find_map(|l| l.trim_end().strip_prefix(key)?.strip_prefix('='));
    let root = value("user").ok_or(NoWay::Unknown)? == "0";
    let sudo = if root { Some("") } else { value("sudo").map(|_| "sudo ") };
    let own = sudo.and_then(|sudo| {
        if value("apt-get").is_some() {
            Some(format!("{sudo}apt-get update && {sudo}apt-get install -y mosh"))
        } else if value("dnf").is_some() {
            Some(format!("{sudo}dnf install -y mosh"))
        } else if value("pacman").is_some() {
            Some(format!("{sudo}pacman -S --needed --noconfirm mosh"))
        } else {
            None
        }
    });
    let too_old = match value("offers").and_then(Version::of) {
        Some(v) => v < OLDEST,
        None => value("os").and_then(|os| os.split_once(' ')).is_some_and(|(id, version)| {
            // Debian 12 is just that, without a second number.
            let v = Version::of(version).or_else(|| Some(Version(version.trim().parse().ok()?, 0)));
            v.is_some_and(|v| OLD_BEFORE.iter().any(|&(old, a, b)| old == id && v < Version(a, b)))
        }),
    };
    let (own, none) = match own {
        Some(_) if too_old => (None, NoWay::TooOld),
        own => (own, NoWay::Unknown),
    };
    // Homebrew needs no other rights, and refuses to run as root. The path is
    // what the other machine says: it must not be able to change the command,
    // or what the terminal shows of it.
    let harmless = |b: &&str| b.starts_with('/') && b.chars().all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c));
    own.or_else(|| value("brew").filter(harmless).filter(|_| !root).map(|brew| format!("{brew} install mosh"))).ok_or(none)
}

/// The line for the machine the person sits at in the file of
/// [`Programs::not_wanted`]. No host has a space in it.
const HERE: &str = "this machine";

/// The line there for the other machine.
fn entry(spec: &SwitchSpec) -> String {
    format!("{}:{}", spec.host, spec.port.unwrap_or(22))
}

fn is_unwanted(entry: &str, p: &Programs) -> bool {
    let kept = p.not_wanted.as_ref().and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
    kept.lines().any(|l| l == entry)
}

fn keep_unwanted(entry: &str, p: &Programs) -> io::Result<()> {
    let Some(path) = p.not_wanted.as_ref().filter(|_| !is_unwanted(entry, p)) else { return Ok(()) };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    io::Write::write_all(&mut f, format!("{entry}\n").as_bytes())
}

/// What came of an offer.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Offered {
    Installed,
    TooOld,
    Not,
}

/// Offer to run `command`, which installs mosh on `machine`, and run it with
/// `run` after a yes. After a no the question for `entry` is not asked again,
/// unless the person asks for it in the menu.
fn offer(spec: &SwitchSpec, p: &Programs, person: &mut dyn Person, (machine, entry): (&str, &str), over: Option<&Shared>, command: Result<String, NoWay>, run: impl FnOnce(&str) -> io::Result<ExitStatus>) -> Offered {
    if !spec.offer_mosh && is_unwanted(entry, p) {
        return Offered::Not;
    }
    let command = match command {
        Ok(command) => command,
        Err(NoWay::TooOld) => return Offered::TooOld,
        Err(NoWay::Unknown) => {
            if spec.offer_mosh {
                person.tell(&format!("tuiui does not know how to install mosh on {machine}; please use its package manager"));
            }
            return Offered::Not;
        }
    };
    person.tell(&format!("mosh is not installed on {machine}. With it, a session survives a closed lid and a change of network."));
    person.tell(&format!("This would install it there: {command}"));
    let _held = over.and_then(Shared::hold);
    match person.agrees(&format!("Install mosh on {machine}?")) {
        Some(true) => {}
        Some(false) => {
            log(&format!("mosh on {machine}: not wanted"));
            if let Err(e) = keep_unwanted(entry, p) {
                log(&format!("could not keep that: {e}"));
            }
            return Offered::Not;
        }
        None => return Offered::Not,
    }
    log(&format!("installs mosh on {machine}: {command}"));
    let ended = run(&command);
    log(&format!("that ended with {ended:?}"));
    if ended.is_ok_and(|s| s.success()) {
        return Offered::Installed;
    }
    person.tell("mosh was not installed");
    Offered::Not
}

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

    /// Keeps the connection in use while a person thinks about a question: ssh
    /// would close it after its minute without use, and ask for the password
    /// again. It ends with this process too, because its input does.
    fn hold(&self) -> Option<Held> {
        let quiet = self.command(&Self::OVER_IT).arg(&self.spec.host).arg("cat > /dev/null").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        quiet.ok().map(Held)
    }

    /// What `script` prints there.
    fn ask(&self, script: &str) -> Option<String> {
        let mut args = self.args(&Self::OVER_IT);
        args.extend([self.spec.host.clone(), format!("sh -c {}", sh_quote(script))]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        crate::system::run_capped_lossy(self.ssh, &args, LOOK.as_secs())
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

struct Held(std::process::Child);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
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

/// Whether nobody but `me` and root can put another folder in the place of one
/// that `me` makes in there. After `su` the folders in the environment can
/// still be those of the other person.
fn is_safe_base(owner: u32, mode: u32, me: u32) -> bool {
    let (open, sticky) = (mode & 0o022 != 0, mode & 0o1000 != 0);
    (owner == me || owner == 0) && (!open || sticky)
}

/// A new folder that only this person can open. The path of a socket may have
/// about 100 bytes and ssh adds some, so a long `TMPDIR` is not used.
fn private_dir() -> io::Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    private_dir_in(runtime.into_iter().chain([std::env::temp_dir(), PathBuf::from("/tmp")]))
}

/// One in the first of `bases` that will do.
fn private_dir_in(bases: impl IntoIterator<Item = PathBuf>) -> io::Result<PathBuf> {
    let mut last = io::Error::other("no folder for the connection");
    // SAFETY: plain system call that cannot fail.
    let me = unsafe { libc::geteuid() };
    let safe = |b: &PathBuf| std::fs::metadata(b).is_ok_and(|m| is_safe_base(m.uid(), m.mode(), me));
    for base in bases.into_iter().filter(|b| b.is_absolute() && b.as_os_str().len() <= 50 && safe(b)) {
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

/// What mosh printed, for the log. The line with the key of the session is not
/// for it: mosh prints that line when it cannot read it, and logs get shared.
fn without_key(printed: &str) -> String {
    let cut = |l: &str| l.split_once("MOSH CONNECT").map(|(before, _)| format!("{before}MOSH CONNECT ..."));
    printed.lines().map(|l| cut(l).unwrap_or_else(|| l.to_string())).collect::<Vec<_>>().join("\n")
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
                log(&format!("the trial of mosh ended with {}: {:?}", s.exit_code(), without_key(&String::from_utf8_lossy(&start))));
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

/// Whether mosh works to that machine: the path of mosh-server there. If it is
/// not installed there, `offer` gets what the look found.
fn choose(shared: &Shared, mosh: &str, offer: &mut dyn FnMut(&str) -> Offered) -> Result<String, Why> {
    let look = || {
        let said = shared.ask(LOOK_SCRIPT);
        log(&format!("looked for mosh there: {said:?}"));
        said.ok_or(Why::NoAnswer)
    };
    let said = look()?;
    let server = match there(&said) {
        Err(Why::NotThere) => match offer(&said) {
            Offered::Installed => there(&look()?)?,
            Offered::TooOld => return Err(Why::OldOfferThere),
            Offered::Not => return Err(Why::NotThere),
        },
        found => found?,
    };
    let args = shared.mosh(&server, false, &["true"]);
    log(&format!("trial: {}", shown(mosh, &args)));
    let start = Instant::now();
    trial(mosh, &args)?;
    log(&format!("the trial got through in {} ms", start.elapsed().as_millis()));
    Ok(server)
}

/// Connect to the machine of `spec` and stay until the session there ends.
pub fn connect(spec: &SwitchSpec, p: &Programs, truecolor: bool, person: &mut dyn Person) -> io::Result<ExitStatus> {
    let plain_ssh = || Command::new("sh").arg("-c").arg(attach_script(spec, &p.ssh)).status();
    if spec.ssh_only || !crate::systems::is_target(&spec.host) {
        return plain_ssh();
    }
    let var = |k| std::env::var(k).ok();
    let utf8 = is_utf8(var("LC_ALL"), var("LC_CTYPE"), var("LANG"));
    let mut on_this = here(p, utf8);
    if on_this == Err(Why::NotHere) {
        let said = crate::system::run_capped_lossy(&p.sh, &["-c", LOOK_SCRIPT], 10);
        let command = said.ok_or(NoWay::Unknown).and_then(|said| install_command(&said));
        match offer(spec, p, person, (HERE, HERE), None, command, |c| Command::new(&p.sh).arg("-c").arg(c).status()) {
            Offered::Installed => on_this = here(p, utf8),
            Offered::TooOld => on_this = Err(Why::OldOfferHere),
            Offered::Not => {}
        }
    }
    let mosh = match on_this {
        Ok(mosh) => mosh,
        Err(why) => {
            person.tell(why.text());
            return plain_ssh();
        }
    };
    let shared = match Shared::open(spec, &p.ssh)? {
        Opened::Shared(s) => s,
        Opened::Failed(status) => return Ok(status),
        Opened::NotShared => {
            person.tell("could not set up mosh, using ssh");
            return plain_ssh();
        }
    };
    // The name is free text: a machine can be called "this machine".
    let machine = plain(&format!("{} ({})", spec.name, entry(spec)));
    let mut install = |said: &str| {
        offer(spec, p, person, (&machine, &entry(spec)), Some(&shared), install_command(said), |c| {
            // In a terminal, so that sudo asks the person and nobody else.
            shared.command(&["-t", "-o", "ControlMaster=no"]).arg(&spec.host).arg(format!("sh -c {}", sh_quote(c))).status()
        })
    };
    match choose(&shared, &mosh, &mut install) {
        Ok(server) => {
            person.uses_mosh(spec);
            person.tell("using mosh. It shows no pictures; for those, choose ssh for this machine: Systems, then \u{2699}");
            let run = attach_command(spec, true);
            let args = shared.mosh(&server, truecolor, &["sh", "-c", &run]);
            log(&format!("runs {}", shown(&mosh, &args)));
            Command::new(&mosh).args(args).status()
        }
        Err(why) => {
            person.tell(why.text());
            shared.command(&["-t", "-o", "ControlMaster=no"]).arg(&spec.host).arg(attach_command(spec, false)).status()
        }
    }
}

/// Where a machine keeps which mosh-server its desktop was last opened through.
const SERVER_FILE: &str = "$HOME/.cache/tuiui/mosh-server";

/// Run there before tuiui, in a shell. A mosh client that died, with its
/// machine or its battery, leaves its session there, and tuiui serves one
/// client at a time. The signal ends mosh-server only if nothing came from its
/// client for 60 seconds, and a client that is there sends something every 3.
/// It looks at that only when the signal comes, so a session that is too young
/// now needs the next switch. The number alone may belong to another program by
/// now, so the time it started is compared too. Leaves `$old` at 1 if the
/// session goes on.
pub(crate) fn end_dead_session() -> String {
    format!(
        "old=0; if [ -s \"{SERVER_FILE}\" ]; then read -r p t < \"{SERVER_FILE}\"; \
if [ -n \"$t\" ] && [ \"$(echo $(LC_ALL=C ps -o lstart= -p \"$p\" 2>/dev/null))\" = \"$t\" ]; then \
kill -USR1 \"$p\" 2>/dev/null; old=1; \
for i in 1 2 3 4 5 6 7 8 9 10; do sleep 0.2; kill -0 \"$p\" 2>/dev/null || {{ old=0; break; }}; done; \
[ $old = 0 ] || echo \"tuiui: a mosh connection to this desktop is still open. If its machine is gone, switch here again a minute later: that ends it.\"; \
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

    /// Or an installation is offered that does not help.
    #[test]
    fn a_terminal_without_utf8_is_seen_before_a_missing_mosh() {
        let p = Programs { ssh: "/none/ssh".into(), mosh: "/none/mosh".into(), sh: "/none/sh".into(), not_wanted: None };
        assert_eq!(here(&p, false), Err(Why::NoUtf8));
        assert_eq!(here(&p, true), Err(Why::NotHere));
    }

    #[test]
    fn a_greeting_in_another_encoding_does_not_hide_the_answer() {
        let said = "printf 'Gr\\374\\337e\\n@@tuiui\\nmosh=/usr/bin/mosh-server\\nmosh-server (mosh 1.4.0) [build x]\\n@@end\\n'";
        assert_eq!(crate::system::run_capped("sh", &["-c", said], 10), None, "not UTF-8");
        let said = crate::system::run_capped_lossy("sh", &["-c", said], 10).unwrap();
        assert_eq!(there(&said).as_deref(), Ok("/usr/bin/mosh-server"));
    }

    #[test]
    fn a_mosh_that_is_not_on_the_path_is_found() {
        let dir = private_dir().unwrap();
        let d = dir.to_str().unwrap();
        std::fs::write(dir.join("mosh"), "").unwrap();
        let whole = format!("{d}/mosh");
        assert_eq!(find("mosh", Some("/nowhere".into()), &["/nowhere", d]).as_ref(), Some(&whole));
        assert_eq!(find("mosh", Some(d.into()), &[d]).as_deref(), Some("mosh"), "the one on the PATH comes first");
        assert_eq!(find("mosh", None, &["/nowhere"]), None);
        assert_eq!(find("/x/mosh", None, &[d]), None);
        assert_eq!(find(&whole, None, &[]).as_ref(), Some(&whole));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_key_of_a_session_is_not_in_the_log() {
        let said = without_key("hello\r\nBad MOSH CONNECT string: MOSH CONNECT 60001x c2VjcmV0\r\nbye MOSH CONNECT 1 c2VjcmV0");
        assert_eq!(said, "hello\nBad MOSH CONNECT ...\nbye MOSH CONNECT ...");
    }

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
    fn the_command_to_install_mosh_fits_the_machine() {
        const NOT: Result<String, NoWay> = Err(NoWay::Unknown);
        let on = |lines: &str| install_command(&format!("Welcome!\n@@tuiui\n{lines}\n@@end\n"));
        let apt = "sudo apt-get update && sudo apt-get install -y mosh";
        assert_eq!(on("user=1000\nsudo=yes\napt-get=/usr/bin/apt-get").as_deref(), Ok(apt));
        assert_eq!(on("user=0\nsudo=yes\napt-get=/usr/bin/apt-get").as_deref(), Ok("apt-get update && apt-get install -y mosh"));
        assert_eq!(on("user=1000\napt-get=/usr/bin/apt-get"), NOT, "neither root nor sudo");
        assert_eq!(on("user=501\nsudo=yes\nbrew=/opt/homebrew/bin/brew").as_deref(), Ok("/opt/homebrew/bin/brew install mosh"));
        assert_eq!(on("user=1000\nsudo=yes\nbrew=/x/brew\napt-get=/usr/bin/apt-get").as_deref(), Ok(apt), "the system's own first");
        assert_eq!(on("user=1000\nbrew=/x/brew\napt-get=/usr/bin/apt-get").as_deref(), Ok("/x/brew install mosh"), "no sudo");
        assert_eq!(on("user=501\nbrew=/x;$(id)/brew"), NOT);
        assert_eq!(on("user=501\nbrew=/x\u{1b}[2K/brew"), NOT, "nothing that changes what is shown");
        assert_eq!(on("user=0\nbrew=/x/brew\ndnf=/usr/bin/dnf").as_deref(), Ok("dnf install -y mosh"), "brew does not run as root");
        assert_eq!(on("user=1000\nsudo=yes\npacman=/usr/bin/pacman").as_deref(), Ok("sudo pacman -S --needed --noconfirm mosh"));
        assert_eq!(on("user=1000\nsudo=yes"), NOT);
        assert_eq!(install_command("user=0\napt-get=/usr/bin/apt-get"), NOT, "outside the marks");
    }

    #[test]
    fn a_package_that_is_too_old_is_not_offered() {
        let on = |lines: &str| install_command(&format!("@@tuiui\nuser=1000\nsudo=yes\n{lines}\n@@end\n"));
        const OLD: Result<String, NoWay> = Err(NoWay::TooOld);
        for offers in ["1.3.2-2.1build2", "1:1.3.2", "0.9", "1.3.2-1.el8"] {
            for manager in ["apt-get", "dnf", "pacman"] {
                assert_eq!(on(&format!("{manager}=/usr/bin/{manager}\noffers={offers}\nos=ubuntu 24.04")), OLD, "{manager} {offers}");
            }
        }
        for offers in ["1.4.0-1+b2", "2:1.4.0", "1.10.1", "2.0"] {
            assert!(on(&format!("apt-get=/usr/bin/apt-get\noffers={offers}\nos=ubuntu 22.04")).is_ok(), "the offer decides, not the system: {offers}");
        }
        // Lists that were never fetched: the system decides.
        for (os, old) in [("ubuntu 20.04", true), ("ubuntu 22.04", true), ("ubuntu 24.04", false), ("ubuntu 25.10", false), ("debian 11", true), ("debian 12", false), ("debian 13", false), ("raspbian 11", true), ("debian ", false), ("arch ", false)] {
            for offers in ["", "offers=\n", "offers=(none)\n"] {
                let got = on(&format!("apt-get=/usr/bin/apt-get\n{offers}os={os}"));
                assert_eq!(got == OLD, old, "{os:?} {offers:?} {got:?}");
                assert_eq!(got.is_ok(), !old, "{os:?} {offers:?} {got:?}");
            }
        }
        assert_eq!(on("brew=/x/brew\napt-get=/usr/bin/apt-get\noffers=1.3.2").as_deref(), Ok("/x/brew install mosh"), "Homebrew has a newer one");
    }

    #[test]
    fn a_name_cannot_change_the_lines_around_it() {
        assert_eq!(plain("b\u{1b}[2K\r\no\u{9b}x\u{202e} \u{e9}\u{4e2d}"), "b[2Kox \u{e9}\u{4e2d}");
    }

    #[test]
    fn a_folder_that_others_can_change_is_not_used() {
        use std::os::unix::fs::PermissionsExt;
        // Not the usual folder: the one of macOS is so long that one inside it is not used.
        let own = private_dir_in([PathBuf::from("/tmp")]).unwrap();
        let (open, closed) = (own.join("o"), own.join("c"));
        for (d, mode) in [(&open, 0o777), (&closed, 0o700)] {
            std::fs::create_dir(d).unwrap();
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let made = private_dir_in([open.clone(), closed.clone()]).unwrap();
        assert_eq!(made.parent(), Some(closed.as_path()));
        assert!(private_dir_in([open]).is_err());
        std::fs::remove_dir_all(own).unwrap();
    }

    #[test]
    fn the_look_prints_what_it_promises() {
        let said = crate::system::run_capped("sh", &["-c", LOOK_SCRIPT], 10).unwrap();
        assert!(said.contains("@@tuiui\n") && said.contains("\nuser=") && said.trim_end().ends_with("@@end"), "{said}");
        assert!(there(&said) != Err(Why::NoAnswer), "{said}");
        assert_eq!(said.matches("\noffers=").count(), 1, "{said}");
        assert_eq!(said.contains("\nos="), std::path::Path::new("/etc/os-release").exists(), "{said}");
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
        for (owner, mode, ok) in [(1000, 0o40700, true), (0, 0o41777, true), (0, 0o40755, true), (1001, 0o40700, false), (1001, 0o41777, false), (0, 0o40777, false), (1000, 0o40775, false)] {
            assert_eq!(is_safe_base(owner, mode, 1000), ok, "{owner} {mode:o}");
        }
        let (a, b) = (private_dir().unwrap(), private_dir().unwrap());
        for d in [&a, &b] {
            assert_eq!(std::fs::metadata(d).unwrap().permissions().mode() & 0o777, 0o700);
            assert!(d.as_os_str().len() < 80, "{}", d.display());
            std::fs::remove_dir(d).unwrap();
        }
        assert_ne!(a, b);
    }
}
