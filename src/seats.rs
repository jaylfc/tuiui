//! Saved seats: `tuiui launch` commands kept in `seats.toml` beside
//! `config.toml`, so `tuiui start` can bring them back. This module holds the
//! file, its locks and the checks on what may be saved; the commands are in
//! `cli_seat.rs`.

use crate::autoanswer::AnswerSpec;
use crate::launchargs::{self, LaunchArgs};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const ADD_USAGE: &str = "usage: tuiui seat add <name> [--cwd DIR] [--max] [--answer 'TEXT=KEYS'] [--answer-timeout SECS] -- <command> [args...]";

/// One saved `tuiui launch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seat {
    /// The launch name: the app's address, and what tells a seat is running.
    pub name: String,
    /// Absolute directory the command runs in.
    pub cwd: String,
    /// Open the window maximized.
    #[serde(default)]
    pub max: bool,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// `--answer` rules as they were typed (`TEXT=KEYS`), given at every start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<String>,
    /// `--answer-timeout` in seconds; absent means the default of `tuiui launch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_timeout: Option<u64>,
    /// Whether `tuiui start` brings it up; `seat stop` clears it.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Socket directory of the instance the seat belongs to. The file is shared
    /// by all instances, the seats are not. `seat add` always records it, because
    /// the default directory depends on the environment; absent (a file written
    /// by hand) means the default instance, whichever that is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
}

fn yes() -> bool {
    true
}

/// The instance this process works with, as seats record it.
#[derive(Debug, Clone)]
pub struct Scope {
    dir: PathBuf,
    default: bool,
}

impl Scope {
    /// The instance selected on the command line, or the default one.
    pub fn current() -> Scope {
        Scope { dir: crate::protocol::socket_dir(), default: crate::protocol::is_default_instance() }
    }

    /// Whether `seat` belongs to this instance. Directories are compared, not
    /// strings, so a trailing slash makes no difference.
    pub fn owns(&self, seat: &Seat) -> bool {
        match &seat.instance {
            None => self.default,
            Some(dir) => Path::new(dir) == self.dir,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether this is the default instance.
    pub fn is_default(&self) -> bool {
        self.default
    }
}

/// The whole file. Seats of every instance are kept in the order they were added.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seats {
    #[serde(default, rename = "seat", skip_serializing_if = "Vec::is_empty")]
    pub seats: Vec<Seat>,
}

impl Seats {
    /// Parse and check the text of a seats file.
    pub fn parse(text: &str) -> Result<Seats, String> {
        let all: Seats = toml::from_str(text).map_err(|e| {
            // Not the error's own Display: it quotes the line, which may hold
            // something private.
            let line = e.span().map(|s| text.as_bytes()[..s.start.min(text.len())].iter().filter(|b| **b == b'\n').count() + 1);
            // A value of the wrong type is quoted in the message too.
            let msg = match e.message().rsplit_once(", expected ") {
                Some((got, want)) if got.starts_with("invalid ") => format!("wrong value, expected {want}"),
                _ => e.message().to_string(),
            };
            match line {
                Some(n) => format!("line {n}: {msg}"),
                None => msg,
            }
        })?;
        for (i, s) in all.seats.iter().enumerate() {
            check_name(&s.name)?;
            if s.command.trim().is_empty() {
                return Err(format!("seat {}: the command is empty", s.name));
            }
            if !Path::new(&s.cwd).is_absolute() {
                return Err(format!("seat {}: cwd must be an absolute path", s.name));
            }
            s.answer_specs()?;
            if s.answer_timeout.is_some_and(|t| !(1..=600).contains(&t)) {
                return Err(format!("seat {}: answer_timeout must be between 1 and 600 seconds", s.name));
            }
            let same = |o: &&Seat| o.name == s.name && o.instance.as_ref().map(Path::new) == s.instance.as_ref().map(Path::new);
            if all.seats[..i].iter().any(|o| same(&o)) {
                return Err(format!("seat {} is there twice", s.name));
            }
        }
        Ok(all)
    }

    pub fn find(&self, scope: &Scope, name: &str) -> Option<&Seat> {
        self.seats.iter().find(|s| scope.owns(s) && s.name == name)
    }
}

/// A seat name must work as an app target and on a command line.
fn check_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("a seat name must not be empty".into());
    }
    if crate::target::reads_as_id(name) {
        return Err(format!("seat name {name}: a number is always read as an app id"));
    }
    if name.starts_with('-') || name.chars().any(char::is_control) {
        return Err(format!("seat name {name:?}: must not start with - or hold control characters"));
    }
    Ok(())
}

/// Where the seats are kept.
pub struct Store {
    path: PathBuf,
}

/// How long a command waits for another one that is changing seats. A launch
/// happens under that lock and can take several seconds on a busy host.
const EDIT_WAIT: Duration = Duration::from_secs(30);

impl Store {
    /// `seats.toml` beside `config.toml`.
    pub fn open() -> Result<Store, String> {
        let config = crate::config::Config::path().ok_or("no config directory")?;
        Ok(Store { path: config.with_file_name("seats.toml") })
    }

    /// The seats file's stat for the seat watch's freshness cache (tsk-cednkh
    /// round-2 item 6): when it was last modified, its length and its inode, or
    /// `None` when the file is missing or cannot be statted. The watch re-reads
    /// only when this changes, so a healthy run costs one `stat` instead of a
    /// read, and a clock that jumps backwards or forwards cannot make it serve
    /// a stale list (the old one-second time cache could). `Store::save`
    /// replaces the file with a rename, so every save changes the inode.
    pub fn stat(&self) -> Option<(std::time::SystemTime, u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(&self.path).ok()?;
        let mtime = meta.modified().ok()?;
        Some((mtime, meta.len(), meta.ino()))
    }

    /// Every error names the file. A missing file holds no seats.
    pub fn load(&self) -> Result<Seats, String> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => Seats::parse(&text).map_err(|e| format!("{}: {e}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Seats::default()),
            Err(e) => Err(format!("{}: {e}", self.path.display())),
        }
    }

    /// Hold this while changing the file or starting a seat, so two commands
    /// cannot undo each other's change or start one seat twice. It is its own
    /// file: `seats.toml` is replaced on every save.
    pub fn lock(&self) -> Result<File, String> {
        let path = self.path.with_extension("lock");
        let fail = |e: std::io::Error| format!("{}: {e}", path.display());
        let file = self.lock_file()?;
        let deadline = Instant::now() + EDIT_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::Error(e)) => return Err(fail(e)),
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() >= deadline => {
                    return Err(format!("timed out after {}s waiting for another tuiui to finish with the seats", EDIT_WAIT.as_secs()));
                }
                Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(25)),
            }
        }
    }

    /// [`Store::lock`] without waiting: `None` while another tuiui holds it.
    pub fn try_lock(&self) -> Result<Option<File>, String> {
        let file = self.lock_file()?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(format!("{}: {e}", self.path.with_extension("lock").display())),
        }
    }

    fn lock_file(&self) -> Result<File, String> {
        let path = self.path.with_extension("lock");
        let fail = |e: std::io::Error| format!("{}: {e}", path.display());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(fail)?;
        }
        OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&path).map_err(fail)
    }

    /// Replace the file in one step, readable by this user only. Call with
    /// [`Store::lock`] held.
    pub fn save(&self, seats: &Seats) -> Result<(), String> {
        self.write(seats).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    /// Set the seats with these names to `enabled = false`, under the edit lock,
    /// saved before the caller kills anything. A deliberate stop must not be
    /// restarted, so every kill path disables its seat first (tsk-cednkh). A name
    /// with no saved seat changes nothing. Returns the names that were disabled.
    pub fn disable(&self, scope: &Scope, names: &[String]) -> Result<Vec<String>, String> {
        let _lock = self.lock()?;
        let mut all = self.load()?;
        let mut changed = false;
        let mut done = Vec::new();
        for s in all.seats.iter_mut().filter(|s| scope.owns(s) && names.contains(&s.name)) {
            if std::mem::replace(&mut s.enabled, false) {
                changed = true;
                done.push(s.name.clone());
            }
        }
        if changed {
            self.save(&all)?;
        }
        Ok(done)
    }

    fn write(&self, seats: &Seats) -> std::io::Result<()> {
        replace_file(&self.path, &toml::to_string_pretty(seats).map_err(std::io::Error::other)?)
    }
}

/// Write `text` to `path` in one step, mode `0600`: whatever goes wrong, the
/// file is the old one or the new one.
pub fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    // A symlinked file (a dotfiles folder) stays a symlink.
    let target = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && std::fs::symlink_metadata(path).is_err() => path.to_path_buf(),
        Err(e) => return Err(e),
    };
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let tmp = target.with_file_name(format!(".{name}.{}", std::process::id()));
    // Left by a crashed process that had our pid.
    let _ = std::fs::remove_file(&tmp);
    let done = (|| {
        let mut f = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &target)
    })();
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// Parse the arguments after `seat add` into a seat for `scope`. Every error is
/// a usage error (exit 2). Takes the flags of `tuiui launch` that make sense for
/// something started later; without `--cwd` the seat keeps `cur_dir`.
pub fn parse_add(args: &[String], cur_dir: &Path, scope: &Scope) -> Result<Seat, String> {
    let Some((name, rest)) = args.split_first() else {
        return Err(ADD_USAGE.into());
    };
    if name.starts_with('-') {
        return Err(format!("the seat name comes first\n{ADD_USAGE}"));
    }
    check_name(name)?;
    let named: Vec<String> = ["--name", name].into_iter().map(String::from).chain(rest.iter().cloned()).collect();
    let la = launchargs::parse_launch_args(&named, cur_dir).map_err(|e| e.replace(launchargs::USAGE, ADD_USAGE))?;
    let flags = &rest[..rest.len() - la.args.len() - 1];
    // Only flags a seat stores are let through, so a new `tuiui launch` flag is
    // refused here instead of being dropped without a word.
    let (mut answers, mut answer_timeout) = (Vec::new(), None);
    let mut words = flags.iter();
    while let Some(flag) = words.next() {
        match flag.as_str() {
            "--max" => {}
            "--cwd" => {
                words.next();
            }
            "--answer" => answers.extend(words.next().cloned()),
            "--answer-timeout" => {
                words.next();
                answer_timeout = Some(la.answer_timeout);
            }
            "--" => break,
            _ => return Err(format!("a seat takes only --cwd, --max, --answer and --answer-timeout\n{ADD_USAGE}")),
        }
    }
    if let Some(what) = credential(std::iter::once(&la.command).chain(&la.args)) {
        return Err(format!(
            "{what} looks like a credential, and seats are kept in a plain file; \
             let the command read it from its own login or from a file"
        ));
    }
    if la.command.trim().is_empty() {
        return Err(format!("the command is empty\n{ADD_USAGE}"));
    }
    // `.` and the like mean nothing to the daemon that launches it later.
    let cwd = std::path::absolute(la.cwd.as_deref().unwrap_or(cur_dir)).map_err(|e| format!("--cwd: {e}"))?;
    let utf8 = |p: PathBuf| p.into_os_string().into_string().map_err(|d| format!("directory {d:?} is not valid UTF-8"));
    let cwd = utf8(cwd)?;
    Ok(Seat {
        name: name.clone(),
        cwd,
        max: la.maximized,
        command: la.command,
        args: la.args,
        answers,
        answer_timeout,
        enabled: true,
        instance: Some(utf8(scope.dir.clone())?),
    })
}

impl Seat {
    /// Seconds an answer rule of this seat waits for its text.
    pub fn answer_secs(&self) -> u64 {
        crate::autoanswer::timeout_secs(self.answer_timeout.unwrap_or(0))
    }

    /// The rules in `answers`. The error does not quote the rule: the file may
    /// hold something private.
    fn answer_specs(&self) -> Result<Vec<AnswerSpec>, String> {
        let parse = |(i, raw): (usize, &String)| {
            launchargs::parse_answer(raw)
                .map_err(|_| format!("seat {}: answer {} must be TEXT=KEYS, with key names like Enter or Down", self.name, i + 1))
        };
        self.answers.iter().enumerate().map(parse).collect()
    }

    /// The launch this seat stands for.
    pub fn launch_args(&self) -> Result<LaunchArgs, String> {
        Ok(LaunchArgs {
            place: None,
            cwd: Some(PathBuf::from(&self.cwd)),
            name: Some(self.name.clone()),
            json: false,
            maximized: self.max,
            answers: self.answer_specs()?,
            answer_timeout: self.answer_secs(),
            command: self.command.clone(),
            args: self.args.clone(),
        })
    }
}

/// The first flag or variable in `words` that looks like it carries a
/// credential, for an error message. Never returns any part of a value. Looks
/// inside quoted shell text too, because `sh -c "TOKEN=x tool"` is one argument.
fn credential<'a>(words: impl Iterator<Item = &'a String>) -> Option<String> {
    words.flat_map(|w| w.split_whitespace()).find_map(credential_word)
}

fn credential_word(word: &str) -> Option<String> {
    let lower = word.to_ascii_lowercase();
    for header in ["authorization:", "x-api-key:"] {
        if lower.contains(header) {
            return Some(header.trim_end_matches(':').to_string());
        }
    }
    let word = word.trim_start_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_'));
    let (left, value) = match word.split_once('=') {
        Some((l, v)) => (l, Some(v)),
        None => (word, None),
    };
    if word.starts_with('-') {
        let flag = left.trim_end_matches(['"', '\'']);
        if secret_flag(flag) {
            return Some(flag.to_string());
        }
        // `--env=API_KEY=x`: name the flag, the rest may be a value.
        return value.filter(|v| v.split_once('=').is_some_and(|(k, _)| secret_key(k))).map(|_| flag.to_string());
    }
    value?;
    // Only the name right before the `=`: a URL can hold more than that.
    let key = left.rsplit(|c: char| !c.is_alphanumeric() && c != '_' && c != '-').next().unwrap_or(left);
    secret_key(key).then(|| key.to_string())
}

/// `--api-key`, `--authToken`, `--db_password`, but not `--token-file`,
/// `--max-tokens` or `--sort-key`.
fn secret_flag(flag: &str) -> bool {
    const ENDS: [&str; 10] = [
        "TOKEN", "SECRET", "PASSWORD", "PASSWD", "PASSPHRASE", "APIKEY", "ACCESSKEY", "SECRETKEY", "PRIVATEKEY", "AUTHKEY",
    ];
    let flat: String = flag.chars().filter(|c| !matches!(c, '-' | '_')).collect::<String>().to_ascii_uppercase();
    ENDS.iter().any(|e| flat.ends_with(e))
}

fn secret_key(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD"].iter().any(|w| key.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn scope(dir: &str, default: bool) -> Scope {
        Scope { dir: dir.into(), default }
    }

    #[test]
    fn credentials_are_named_without_their_value() {
        for (word, what) in [
            ("--api-key", "--api-key"),
            ("--apiKey=hunter2", "--apiKey"),
            ("--github_token", "--github_token"),
            ("-password=hunter2", "-password"),
            ("--env=API_KEY=hunter2", "--env"),
            ("OPENAI_API_KEY=hunter2", "OPENAI_API_KEY"),
            ("'db_password=hunter2'", "db_password"),
            ("https://u:hunter2@example.com/?token=hunter2", "token"),
            ("Authorization:", "authorization"),
            ("'X-Api-Key:hunter2'", "x-api-key"),
        ] {
            assert_eq!(credential_word(word).as_deref(), Some(what), "{word}");
        }
        assert_eq!(credential(v(&["sh", "-c", "cd x; TOKEN=hunter2 y"]).iter()).as_deref(), Some("TOKEN"));
    }

    #[test]
    fn near_misses_are_allowed() {
        for word in [
            "--max-tokens", "--token-file=/x", "--password-stdin", "--secret-dir", "--api-key-env=NAME", "--sort-key=name",
            "--keyboard", "token", "monkey", "TERM=xterm", "--x=a=b", "a==", "",
        ] {
            assert_eq!(credential_word(word), None, "{word}");
        }
    }

    #[test]
    fn add_takes_only_the_flags_a_seat_can_keep() {
        let s = scope("/run/t", true);
        let add = |a: &[&str]| parse_add(&v(a), Path::new("/"), &s);
        let seat = add(&["one", "--max", "--", "tool", "--name", "x", "--json"]).unwrap();
        assert_eq!((seat.cwd.as_str(), seat.max, seat.command.as_str()), ("/", true, "tool"));
        assert_eq!(seat.args, v(&["--name", "x", "--json"]));
        assert_eq!(seat.instance.as_deref(), Some("/run/t"));
        for bad in [
            &["one", "--json", "tool"][..],
            &["one", "--place", "p", "tool"],
            &["one", "--name", "two", "tool"],
            &["one", "--name", "one", "tool"],
            &["--max", "one", "tool"],
            &["one", "--answer", "Yes", "tool"],
            &["one", "--answer", "Yes=Wobble", "tool"],
            &["one", "--answer-timeout", "0", "tool"],
            &["one", "--", ""],
        ] {
            assert!(add(bad).is_err(), "{bad:?}");
        }
        // The usage line is the seat's, not the launch command's.
        assert_eq!(add(&["one"]).unwrap_err(), ADD_USAGE);
        assert_eq!(add(&[]).unwrap_err(), ADD_USAGE);
    }

    #[test]
    fn answers_are_kept_as_typed() {
        let s = scope("/run/t", true);
        let add = |a: &[&str]| parse_add(&v(a), Path::new("/"), &s).unwrap();
        // A value that looks like a flag, text that looks like a credential, and
        // the program's own flag of the same name.
        let seat = add(&[
            "one", "--answer", "--max=Enter", "--cwd", "/", "--answer", "Press any key=Down Enter", "--answer-timeout", "5",
            "tool", "--answer", "x",
        ]);
        assert_eq!(seat.answers, v(&["--max=Enter", "Press any key=Down Enter"]));
        assert_eq!((seat.max, seat.answer_timeout), (false, Some(5)));
        assert_eq!(seat.args, v(&["--answer", "x"]));
        let la = seat.launch_args().unwrap();
        assert_eq!((la.answers[1].text.as_str(), la.answers[1].keys.as_slice()), ("Press any key", &b"\x1b[B\r"[..]));
        assert_eq!(la.answer_timeout, 5);

        // Through the file and back.
        let all = Seats { seats: vec![seat] };
        assert_eq!(Seats::parse(&toml::to_string_pretty(&all).unwrap()).unwrap(), all);

        // A seat without rules writes neither field.
        let plain = add(&["one", "tool"]);
        assert_eq!(plain.launch_args().unwrap().answer_timeout, 60);
        assert!(!toml::to_string_pretty(&Seats { seats: vec![plain] }).unwrap().contains("answer"));
    }

    #[test]
    fn a_bad_file_is_refused_without_quoting_it() {
        let seat = "[[seat]]\nname = \"one\"\ncwd = \"/\"\ncommand = \"true\"\n";
        assert!(Seats::parse(seat).unwrap().seats[0].enabled);
        assert!(Seats::parse("").unwrap().seats.is_empty());
        let twice = format!("{seat}{seat}");
        assert!(Seats::parse(&twice).unwrap_err().contains("twice"));
        assert!(Seats::parse(&format!("{twice}instance = \"/run/x\"\n")).is_ok());
        for (from, to) in [("\"one\"", "\"7\""), ("\"/\"", "\"w\""), ("\"true\"", "\" \"")] {
            assert!(Seats::parse(&seat.replace(from, to)).is_err(), "{to}");
        }
        for rule in ["hunter2", "=hunter2", "Yes=hunter2"] {
            let e = Seats::parse(&format!("{seat}answers = [\"Yes=Enter\", \"{rule}\"]\n")).unwrap_err();
            assert!(e.contains("seat one: answer 2") && !e.contains("hunter2"), "{e}");
        }
        for secs in [0, 601] {
            assert!(Seats::parse(&format!("{seat}answer_timeout = {secs}\n")).unwrap_err().contains("seat one: answer_timeout"));
        }
        let e = Seats::parse(&format!("{seat}args = [\"hunter2\" \"x\"]\n")).unwrap_err();
        assert!(e.starts_with("line 5: ") && !e.contains("hunter2"), "{e}");
        let e = Seats::parse(&format!("{seat}args = \"hunter2\"\n")).unwrap_err();
        assert!(e.starts_with("line 5: ") && e.contains("expected") && !e.contains("hunter2"), "{e}");
    }

    #[test]
    fn seats_belong_to_their_own_instance() {
        let mut seat = parse_add(&v(&["one", "true"]), Path::new("/"), &scope("/run/a", false)).unwrap();
        assert_eq!(seat.instance.as_deref(), Some("/run/a"));
        assert!(scope("/run/a/", false).owns(&seat));
        assert!(!scope("/run/b", false).owns(&seat));
        assert!(!scope("/run/t", true).owns(&seat));
        seat.instance = None;
        assert!(scope("/run/t", true).owns(&seat));
        assert!(!scope("/run/a", false).owns(&seat));
    }

    /// The default directory follows `XDG_RUNTIME_DIR`, so a login shell and a
    /// boot script can have different ones. A seat must not run in both.
    #[test]
    fn a_default_seat_stays_in_the_directory_it_was_added_in() {
        let seat = parse_add(&v(&["one", "true"]), Path::new("/"), &scope("/run/t", true)).unwrap();
        assert!(scope("/run/t", true).owns(&seat));
        assert!(scope("/run/t", false).owns(&seat));
        assert!(!scope("/tmp/t", true).owns(&seat));
    }
}
