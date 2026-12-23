//! The connection of the machine switcher, with stand-ins for ssh and mosh, and
//! once with the real ones (`TUIUI_TEST_MOSH=1`, needs sshd and mosh).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Once;
use std::time::{Duration, Instant};
use tuiui::mosh::{connect, AtTerminal, Person, Programs};
use tuiui::systems::{attach_script, RemoteSystem, SwitchSpec};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("tuiui-mosh-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        Dir(d.canonicalize().unwrap())
    }
    fn path(&self, name: &str) -> String {
        self.0.join(name).display().to_string()
    }
    fn script(&self, name: &str, text: &str) -> String {
        let p = self.0.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        // Written by another process: a file this one has open for writing
        // cannot be started while a test beside it forks ("text file busy").
        let mut c = Command::new("sh").args(["-c", "cat > \"$0\" && chmod 755 \"$0\""]).arg(&p).stdin(Stdio::piped()).spawn().unwrap();
        std::io::Write::write_all(&mut c.stdin.take().unwrap(), format!("#!/bin/sh\n{text}").as_bytes()).unwrap();
        assert!(c.wait().unwrap().success());
        p.display().to_string()
    }
    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A UTF-8 terminal, and a sudo that refuses before the real one on the PATH:
/// if the code under test ever forgets [`Programs::sh`], nothing is installed.
fn setting() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("LC_ALL", if cfg!(target_os = "macos") { "en_US.UTF-8" } else { "C.UTF-8" });
        let bin = Dir(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("no-sudo-{}", std::process::id())));
        bin.script("sudo", "echo 'no sudo in a test' >&2; exit 1\n");
        let path = format!("{}:{}", bin.0.display(), std::env::var("PATH").unwrap());
        std::env::set_var("PATH", path);
        // Needed until the last test ends.
        std::mem::forget(bin);
    });
}

fn spec(ssh_only: bool) -> SwitchSpec {
    let system = RemoteSystem { name: "box".into(), host: "me@box".into(), port: Some(2222), theme: Some("nord".into()), ssh_only };
    SwitchSpec::connect(&system)
}

fn wait(secs: u64, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    done()
}

const FOUND: &str = "mosh=/usr/bin/mosh-server\nmosh-server (mosh 1.4.0) [build x]";

/// How the questions name the machine of [`spec`], and this one.
const BOX: &str = "Install mosh on box (me@box:2222)?";
const HERE: &str = "Install mosh on this machine?";

/// Somebody who reads the lines and gives the answers in turn, then none. Each
/// answer is for one question; to any other they say nothing.
#[derive(Default)]
struct Somebody {
    read: Vec<String>,
    answers: Vec<(&'static str, bool)>,
    asked: Vec<String>,
    used: Vec<String>,
    /// Where the ssh that keeps the connection in use notes its number.
    held: Option<PathBuf>,
}

fn runs(note: &Path) -> bool {
    let pid = fs::read_to_string(note).unwrap_or_default();
    !pid.trim().is_empty() && Command::new("kill").args(["-0", pid.trim()]).stderr(Stdio::null()).status().unwrap().success()
}

impl Person for Somebody {
    fn tell(&mut self, line: &str) {
        self.read.push(line.into());
    }
    fn agrees(&mut self, question: &str) -> Option<bool> {
        self.asked.push(question.into());
        if let Some(held) = &self.held {
            assert!(wait(10, || runs(held)), "the connection is in use while the person thinks");
        }
        let (to, answer) = *self.answers.first()?;
        (to == question).then(|| {
            self.answers.remove(0);
            answer
        })
    }
    fn uses_mosh(&mut self, spec: &SwitchSpec) {
        self.used.push(spec.host.clone());
    }
}

/// The shell of this machine as [`Programs::sh`]: the look finds `lines`, and an
/// installation is a line in the log and `installs`. Nothing else ever runs, so
/// no test can install anything here.
fn this_machine(d: &Dir, lines: &str, installs: &str) -> String {
    let log = d.path("log");
    d.script("sh", &format!("case \"$2\" in *@@tuiui*) printf '%s\\n' @@tuiui '{lines}' @@end;; *) echo \"here $2\" >> {log}; {installs};; esac\n"))
}

/// Connect with an ssh that opens a shared connection as `open` says and
/// answers the look with `there`, and a mosh of `version` whose trial does
/// `trial`. Returns what the person read and what was started, in order.
fn run(d: &Dir, spec: &SwitchSpec, open: &str, there: &str, version: Option<&str>, trial: &str) -> (Vec<String>, Vec<String>, Option<i32>) {
    setting();
    let log = d.path("log");
    // `-S <socket>` comes first on every line that shares.
    let ssh = d.script(
        "ssh",
        &format!(
            "case \"$*\" in\n\
*ControlMaster=yes*) echo open >> {log}; ls -ld \"$(dirname \"$2\")\" > {log}.dir; echo \"$2\" > {log}.socket; {open};;\n\
*'-O exit'*) echo close >> {log}; rm -f \"$2\";;\n\
*'cat > /dev/null'*) exec cat > /dev/null;;\n\
*@@tuiui*) echo look >> {log}; printf '%s\\n' 'Welcome!' @@tuiui '{there}' @@end;;\n\
*) echo \"ssh $*\" | tr '\\n' ' ' >> {log}; echo >> {log}; exit 7;;\n\
esac\n"
        ),
    );
    let mosh = match version {
        Some(v) => d.script(
            "mosh",
            &format!(
                "[ \"$1\" = --version ] && {{ echo 'mosh {v} [build mosh {v}]'; exit 0; }}\n\
for last; do :; done\n\
[ \"$last\" = true ] && {{ echo trial >> {log}; {trial}; }}\n\
echo \"mosh $*\" | tr '\\n' ' ' >> {log}; echo >> {log}\n"
            ),
        ),
        None => d.path("no-mosh"),
    };
    let mut person = Somebody::default();
    let programs = Programs { ssh, mosh, sh: this_machine(d, "", "true"), not_wanted: Some(d.0.join("conf/not-wanted")) };
    let status = connect(spec, &programs, true, &mut person).unwrap();
    let said = person.read;
    let started = d.read("log").lines().map(str::to_string).collect();
    let socket = d.read("log.socket");
    if !socket.is_empty() {
        assert!(d.read("log.dir").starts_with("drwx------"), "only this person may open the folder: {}", d.read("log.dir"));
        assert!(!Path::new(socket.trim()).parent().unwrap().exists(), "the folder is gone");
    }
    (said, started, status.code())
}

/// The stand-in of a connection that works makes a file where the socket goes.
const OPENS: &str = "touch \"$2\"";

#[test]
fn mosh_is_used_when_both_have_it_and_it_gets_through() {
    let d = Dir::new("both");
    let (said, started, code) = run(&d, &spec(false), OPENS, FOUND, Some("1.4.0"), "exit 0");
    assert!(said.len() == 1 && said[0].starts_with("using mosh") && said[0].contains("no pictures"), "{said:?}");
    assert_eq!(code, Some(0));
    assert_eq!(started.len(), 5, "{started:?}");
    assert_eq!([&started[0], &started[1], &started[2], &started[4]], ["open", "look", "trial", "close"]);
    let line = &started[3];
    for part in ["mosh --ssh='", "'-p' '2222'", "'BatchMode=yes'", "COLORTERM=truecolor", "'/usr/bin/mosh-server'", "--experimental-remote-ip=remote -- me@box sh -c ", "TUIUI_THEME='nord' tuiui"] {
        assert!(line.contains(part), "{part} in {line}");
    }
}

#[test]
fn otherwise_ssh_over_the_same_connection_and_the_reason() {
    let old = FOUND.replace("1.4.0", "1.3.2");
    for (name, there, trial, why, tried) in [
        ("missing", "", "exit 0", "mosh is not installed there, using ssh", false),
        ("old", old.as_str(), "exit 0", "mosh there is older than 1.4, using ssh", false),
        ("blocked", FOUND, "sleep 60", "mosh could not reach it, using ssh", true),
        ("broken", FOUND, "exit 10", "mosh did not start, using ssh", true),
    ] {
        let d = Dir::new(name);
        let t = Instant::now();
        let (said, started, code) = run(&d, &spec(false), OPENS, there, Some("1.4.0"), trial);
        assert!(t.elapsed() < Duration::from_secs(20), "{name}: it does not wait for ever");
        assert_eq!(said, [why], "{name}");
        assert_eq!(code, Some(7), "{name}: the code of ssh");
        let expect: &[&str] = if tried { &["open", "look", "trial"] } else { &["open", "look"] };
        assert_eq!(&started[..expect.len()], expect, "{name}");
        let line = &started[expect.len()];
        assert!(line.starts_with("ssh -S ") && line.contains(" -t ") && line.contains("-p 2222 me@box "), "{name}: {line}");
        assert_eq!(started.last().unwrap(), "close", "{name}");
    }
}

#[test]
fn without_mosh_here_or_with_ssh_only_there_is_one_plain_ssh() {
    for (name, spec, version, why) in [
        ("none", spec(false), None, Some("mosh is not installed on this machine, using ssh")),
        ("oldhere", spec(false), Some("1.3.2"), Some("mosh on this machine is older than 1.4, using ssh")),
        ("only", spec(true), Some("1.4.0"), None),
    ] {
        let d = Dir::new(name);
        let (said, started, code) = run(&d, &spec, OPENS, FOUND, version, "exit 0");
        assert_eq!(said, Vec::from_iter(why), "{name}");
        assert_eq!(started.len(), 1, "{name}: {started:?}");
        assert!(started[0].starts_with("ssh -t -p 2222 me@box "), "{name}: {}", started[0]);
        assert_eq!(code, Some(7));
    }
}

#[test]
fn a_connection_that_fails_is_not_tried_twice_and_one_that_cannot_be_shared_is() {
    let d = Dir::new("fails");
    let (said, started, code) = run(&d, &spec(false), "exit 255", FOUND, Some("1.4.0"), "exit 0");
    assert_eq!((said.len(), started.as_slice(), code), (0, &["open".to_string()][..], Some(255)));
    let d = Dir::new("unshared");
    let (said, started, _) = run(&d, &spec(false), "true", FOUND, Some("1.4.0"), "exit 0");
    assert_eq!(said, ["could not set up mosh, using ssh"]);
    assert!(started.len() == 2 && started[1].starts_with("ssh -t "), "{started:?}");
}

#[test]
fn an_older_file_and_an_older_server_mean_mosh_when_possible() {
    let s: RemoteSystem = toml::from_str("name = \"pi\"\nhost = \"pi@box\"").unwrap();
    assert!(!s.ssh_only);
    assert!(!toml::to_string(&s).unwrap().contains("ssh_only"), "an older tuiui reads the file as before");
    let s: RemoteSystem = toml::from_str("name = \"pi\"\nhost = \"pi@box\"\nssh_only = true").unwrap();
    assert!(SwitchSpec::connect(&s).ssh_only && toml::to_string(&s).unwrap().contains("ssh_only = true"));
    assert!(!serde_json::from_str::<SwitchSpec>(r#"{"name":"pi","host":"pi@box"}"#).unwrap().ssh_only);
}

/// What is run there before tuiui, with a stand-in for the session mosh left.
#[test]
fn a_session_left_behind_is_ended_and_another_program_is_not() {
    let d = Dir::new("left");
    d.script(".local/bin/tuiui", "echo desktop\n");
    // The words after `ssh -t host`, as the shell there gets them.
    let there = attach_script(&SwitchSpec { port: None, ..spec(true) }, "ssh");
    let attach = |d: &Dir| {
        let ssh = d.script("bin/ssh", "sh -c \"$3\"\n");
        let path = format!("{}:{}", Path::new(&ssh).parent().unwrap().display(), std::env::var("PATH").unwrap());
        let o = Command::new("sh").args(["-c", &there]).env("HOME", &d.0).env("PATH", path).stdin(Stdio::null()).output().unwrap();
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    assert_eq!(attach(&d), "desktop\n", "nothing was left");
    let started = |pid: u32| {
        let o = Command::new("ps").args(["-o", "lstart=", "-p", &pid.to_string()]).env("LC_ALL", "C").output().unwrap();
        String::from_utf8_lossy(&o.stdout).split_whitespace().collect::<Vec<_>>().join(" ")
    };
    fs::create_dir_all(d.0.join(".cache/tuiui")).unwrap();
    let note = d.0.join(".cache/tuiui/mosh-server");

    // Another program that has the number now: not touched.
    let mut other = Command::new("sleep").arg("60").spawn().unwrap();
    fs::write(&note, format!("{} Thu Jan 1 00:00:00 1970\n", other.id())).unwrap();
    assert_eq!(attach(&d), "desktop\n");
    assert!(other.try_wait().unwrap().is_none(), "it still runs");

    // The session itself: gone (waited for here, or it would stay a zombie).
    fs::write(&note, format!("{} {}\n", other.id(), started(other.id()))).unwrap();
    let gone = std::thread::spawn(move || other.wait().unwrap());
    assert_eq!(attach(&d), "desktop\n");
    assert!(!gone.join().unwrap().success(), "the signal ended it");

    // One whose client is there does not end, and that is said.
    let mut living = Command::new("sh").args(["-c", "trap '' USR1; echo; while :; do sleep 1; done"]).stdout(Stdio::piped()).spawn().unwrap();
    std::io::Read::read_exact(living.stdout.as_mut().unwrap(), &mut [0]).unwrap();
    fs::write(&note, format!("{} {}\n", living.id(), started(living.id()))).unwrap();
    let out = attach(&d);
    assert!(out.contains("still open") && out.contains("switch here again a minute later") && out.ends_with("desktop\n"), "{out}");
    assert!(living.try_wait().unwrap().is_none());
    living.kill().unwrap();
    living.wait().unwrap();
}

/// With `TUIUI_TEST_YES` the answer to the question about the machine it names.
struct Printed;

impl Person for Printed {
    fn tell(&mut self, line: &str) {
        println!("SAID {line}");
    }
    fn agrees(&mut self, question: &str) -> Option<bool> {
        println!("ASKED {question}");
        std::env::var("TUIUI_TEST_YES").is_ok_and(|q| q == question).then_some(true)
    }
}

/// mosh is here and not there, where apt-get can install it. Each case is one
/// person who switches as often as it has specs; `installs` is what the
/// installation there does. Returns the person and what ran.
fn offered(name: &str, specs: &[SwitchSpec], answers: &[(&'static str, bool)], offers: &str, installs: &str) -> (Somebody, Vec<String>) {
    setting();
    let d = Dir::new(name);
    let (log, there) = (d.path("log"), d.path("installed"));
    let ssh = d.script(
        "ssh",
        &format!(
            "case \"$*\" in\n\
*ControlMaster=yes*) touch \"$2\";;\n\
*'-O exit'*) rm -f \"$2\";;\n\
*'cat > /dev/null'*) echo $$ > {log}.held; exec cat > /dev/null;;\n\
*@@tuiui*) echo @@tuiui; [ -e {there} ] && printf '%s\\n' 'mosh=/usr/bin/mosh-server' 'mosh-server (mosh 1.4.0)'; \
printf '%s\\n' user=1000 sudo=yes apt-get=/usr/bin/apt-get 'offers={offers}' @@end;;\n\
*'install -y mosh'*) echo \"install $*\" >> {log}; {installs};;\n\
*) echo ssh >> {log};;\n\
esac\n"
        ),
    );
    let mosh = d.script("mosh", &format!("[ \"$1\" = --version ] && {{ echo 'mosh 1.4.0'; exit 0; }}\nfor last; do :; done\n[ \"$last\" = true ] || echo mosh >> {log}\n"));
    let programs = Programs { ssh, mosh, sh: this_machine(&d, "", "true"), not_wanted: Some(d.0.join("conf/not-wanted")) };
    let held = d.0.join("log.held");
    let mut person = Somebody { answers: answers.to_vec(), held: Some(held.clone()), ..Default::default() };
    for s in specs {
        connect(s, &programs, true, &mut person).unwrap();
        assert!(!runs(&held), "it is let go after the question");
    }
    let ran = d.read("log").replace(&there, "THERE").lines().map(str::to_string).collect();
    (person, ran)
}

#[test]
fn a_yes_installs_mosh_in_the_terminal_and_uses_it() {
    let (Somebody { read, asked, used, .. }, ran) = offered("yes", &[spec(false)], &[(BOX, true)], "1.4.0-1+b2", "touch \"$(dirname \"$0\")/installed\"");
    assert_eq!(asked, [BOX]);
    assert_eq!(used, ["me@box"]);
    assert!(read[1].ends_with("sudo apt-get update && sudo apt-get install -y mosh"), "the exact command is shown: {read:?}");
    assert!(read[2].starts_with("using mosh"), "{read:?}");
    assert!(ran.len() == 2 && ran[0].contains(" -t ") && ran[0].contains("sudo apt-get update && sudo apt-get install -y mosh") && ran[1] == "mosh", "{ran:?}");
}

#[test]
fn a_no_is_kept_until_the_person_asks_in_the_menu() {
    let menu = SwitchSpec { offer_mosh: true, ..spec(false) };
    let other = SwitchSpec { host: "me@other".into(), ..spec(false) };
    let (Somebody { read, asked, used, .. }, ran) = offered("no", &[spec(false), spec(false), menu, other], &[(BOX, false), (BOX, false)], "1.4.0", "true");
    assert_eq!(asked, [BOX, BOX, "Install mosh on box (me@other:2222)?"], "not the second time, but from the menu and for another machine");
    assert!(used.is_empty(), "so an ssh setting that was saved stays: {used:?}");
    assert_eq!(ran, ["ssh"; 4]);
    assert_eq!(read.iter().filter(|l| *l == "mosh is not installed there, using ssh").count(), 4, "{read:?}");
}

#[test]
fn without_an_answer_or_after_a_failure_it_is_ssh_and_nothing_is_kept() {
    let (Somebody { asked, .. }, ran) = offered("silent", &[spec(false), spec(false)], &[], "1.4.0", "true");
    assert_eq!((asked, ran), (vec![BOX.to_string(); 2], vec!["ssh".to_string(); 2]));
    let (Somebody { read, .. }, ran) = offered("failed", &[spec(false)], &[(BOX, true)], "1.4.0", "exit 100");
    assert_eq!(read[2..], ["mosh was not installed", "mosh is not installed there, using ssh"]);
    assert!(ran.len() == 2 && ran[1] == "ssh", "{ran:?}");
}

#[test]
fn a_no_for_this_machine_counts_wherever_the_person_goes() {
    setting();
    let d = Dir::new("here");
    let programs = Programs { ssh: d.script("ssh", "exit 0\n"), mosh: d.path("none"), sh: this_machine(&d, APT, "true"), not_wanted: Some(d.0.join("not-wanted")) };
    let mut person = Somebody { answers: vec![(HERE, false); 2], ..Default::default() };
    for host in ["me@one", "me@two"] {
        connect(&SwitchSpec { host: host.into(), ..spec(false) }, &programs, true, &mut person).unwrap();
    }
    assert_eq!(person.asked, [HERE], "asked, and only once");
    assert_eq!(d.read("not-wanted"), "this machine\n");
    assert_eq!(d.read("log"), "", "nothing was installed");
}

/// What the look finds on a machine with apt and a mosh that is new enough.
const APT: &str = "user=1000\nsudo=yes\napt-get=/usr/bin/apt-get\noffers=1.4.0-1";

#[test]
fn a_yes_for_this_machine_installs_it_here_and_uses_it() {
    setting();
    let d = Dir::new("yeshere");
    let mosh = d.path("mosh");
    // The installation brings a mosh.
    d.script("later", "[ \"$1\" = --version ] && echo 'mosh 1.4.0'; exit 0\n");
    let ssh = d.script("ssh", &format!("case \"$*\" in *ControlMaster=yes*) touch \"$2\";; *'-O exit'*) rm -f \"$2\";; *@@tuiui*) printf '%s\\n' @@tuiui '{FOUND}' @@end;; esac\n"));
    let sh = this_machine(&d, APT, &format!("mv {} {mosh}", d.path("later")));
    let mut person = Somebody { answers: vec![(HERE, true)], ..Default::default() };
    connect(&spec(false), &Programs { ssh, mosh, sh, not_wanted: None }, true, &mut person).unwrap();
    assert_eq!(person.asked, [HERE]);
    assert_eq!(d.read("log"), "here sudo apt-get update && sudo apt-get install -y mosh\n");
    assert!(person.read.last().unwrap().starts_with("using mosh"), "{:?}", person.read);
}

/// It is there, so no offer, whatever went wrong.
#[test]
fn a_mosh_here_that_fails_is_not_called_missing() {
    setting();
    for (name, text, mode) in [("exits", "exit 1\n", 0o755), ("hangs", "exec sleep 60\n", 0o755), ("cannot", "exit 0\n", 0o644)] {
        let d = Dir::new(name);
        let mosh = d.script("mosh", text);
        fs::set_permissions(&mosh, fs::Permissions::from_mode(mode)).unwrap();
        let programs = Programs { ssh: d.script("ssh", "exit 7\n"), mosh, sh: this_machine(&d, APT, "true"), not_wanted: None };
        let mut person = Somebody { answers: vec![(HERE, true)], ..Default::default() };
        let status = connect(&spec(false), &programs, true, &mut person).unwrap();
        assert_eq!(person.read, ["mosh on this machine did not answer, using ssh"], "{name}");
        assert!(person.asked.is_empty() && d.read("log").is_empty(), "{name}: {:?}", person.asked);
        assert_eq!(status.code(), Some(7), "{name}");
    }
}

#[test]
fn a_mosh_that_would_be_too_old_is_not_offered() {
    let menu = SwitchSpec { offer_mosh: true, ..spec(false) };
    let why = "mosh is not installed there and the version its packages have is older than 1.4, using ssh";
    let (Somebody { read, asked, .. }, ran) = offered("oldoffer", &[spec(false), menu], &[(BOX, true)], "1.3.2-2.1build2", "true");
    assert_eq!((read, asked.len()), (vec![why.to_string(); 2], 0));
    assert_eq!(ran, ["ssh"; 2]);

    let d = Dir::new("oldofferhere");
    let sh = this_machine(&d, &APT.replace("1.4.0", "1.3.2"), "true");
    let programs = Programs { ssh: d.script("ssh", "exit 7\n"), mosh: d.path("none"), sh, not_wanted: None };
    let mut person = Somebody { answers: vec![(HERE, true)], ..Default::default() };
    connect(&spec(false), &programs, true, &mut person).unwrap();
    assert_eq!(person.read, [why.replace("installed there", "installed on this machine")]);
    assert!(person.asked.is_empty() && d.read("log").is_empty());
}

#[test]
fn the_question_says_which_machine_whatever_it_is_called() {
    let odd = SwitchSpec { name: "this machine\u{1b}[2K\r".into(), ..spec(false) };
    let (Somebody { read, asked, .. }, _) = offered("odd", &[odd], &[], "1.4.0", "true");
    assert_eq!(asked, ["Install mosh on this machine[2K (me@box:2222)?"]);
    assert!(!read.iter().any(|l| l.contains(char::is_control)), "{read:?}");
}

/// Not a test: a process of its own for the two below, with what it prints.
#[test]
#[ignore]
fn a_trial_that_shows_a_key() {
    if std::env::var_os("TUIUI_DEBUG").is_none() {
        return;
    }
    let d = Dir::new("key");
    let (said, _, _) = run(&d, &spec(false), OPENS, FOUND, Some("1.4.0"), "echo 'bad MOSH CONNECT 60001 c2VjcmV0'; exit 10");
    println!("{said:?}");
}

#[test]
fn the_key_of_a_session_is_not_in_what_is_logged_about_a_trial() {
    let d = Dir::new("keylog");
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--ignored", "--exact", "a_trial_that_shows_a_key", "--nocapture"]);
    let o = c.env("TUIUI_DEBUG", "1").env("HOME", &d.0).output().unwrap();
    let text = format!("{}{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr), d.read("tuiui-debug.log"));
    assert!(o.status.success() && text.matches("bad MOSH CONNECT ...").count() == 2, "on the terminal and in the file: {text}");
    // The stand-in itself names the key only in its own file.
    assert!(!text.contains("c2VjcmV0"), "{text}");
}

/// Not a test: the process that [`only_an_answer_after_the_question_counts`]
/// runs in a terminal.
#[test]
#[ignore]
fn asks_in_a_terminal() {
    if std::env::var_os("TUIUI_TEST_ASK").is_none() {
        return;
    }
    println!("READY");
    let typed = std::env::var("TUIUI_TEST_ASK").unwrap();
    assert!(wait(20, || Path::new(&typed).exists()));
    println!("ANSWER {:?}", AtTerminal { uses_mosh: |_| {} }.agrees("Sure?"));
}

#[test]
fn only_an_answer_after_the_question_counts() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    let pty = native_pty_system().openpty(PtySize { rows: 24, cols: 100, pixel_width: 0, pixel_height: 0 }).unwrap();
    let mut c = CommandBuilder::new(std::env::current_exe().unwrap());
    c.args(["--ignored", "--exact", "asks_in_a_terminal", "--nocapture"]);
    let d = Dir::new("ask");
    c.env("TUIUI_TEST_ASK", d.path("typed"));
    c.env("HOME", std::env::temp_dir());
    let mut child = pty.slave.spawn_command(c).unwrap();
    drop(pty.slave);
    let mut out = pty.master.try_clone_reader().unwrap();
    let mut keys = pty.master.take_writer().unwrap();
    let (tell, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut some = [0; 4096];
        while let Ok(n @ 1..) = std::io::Read::read(&mut out, &mut some) {
            let _ = tell.send(String::from_utf8_lossy(&some[..n]).into_owned());
        }
    });
    let mut all = String::new();
    let mut until = |what: &str| {
        let end = Instant::now() + Duration::from_secs(20);
        while !all.contains(what) {
            match heard.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(s) => all.push_str(&s),
                Err(e) => panic!("no {what:?} ({e}): {all}"),
            }
        }
        all.clone()
    };
    until("READY");
    std::io::Write::write_all(&mut keys, b"y\n").unwrap();
    // The terminal shows it, so it waits there to be read.
    until("y\r\n");
    fs::write(d.path("typed"), "").unwrap();
    until("Sure? [y/n]");
    std::io::Write::write_all(&mut keys, b"n\n").unwrap();
    let all = until("ANSWER ");
    let all = if all.contains("ANSWER Some(") { all } else { until("ANSWER Some(") };
    assert!(!all.contains("Some(true)"), "typed before the question: {all}");
    child.wait().unwrap();
}

/// Not a test: the process that [`the_real_programs`] runs in a terminal.
#[test]
#[ignore]
fn connects_in_a_terminal() {
    let Ok(ssh) = std::env::var("TUIUI_TEST_SSH") else { return };
    let system = RemoteSystem { name: "box".into(), host: "box".into(), port: None, theme: Some("nord".into()), ssh_only: false };
    let status = connect(&SwitchSpec::connect(&system), &Programs { ssh, mosh: "mosh".into(), sh: std::env::var("TUIUI_TEST_SH").unwrap(), not_wanted: None }, true, &mut Printed).unwrap();
    println!("ENDED {:?}", status.code());
}

/// A real sshd and mosh on this machine, tuiui there is a stand-in.
#[test]
fn the_real_programs() {
    if std::env::var_os("TUIUI_TEST_MOSH").is_none() {
        eprintln!("skipped: set TUIUI_TEST_MOSH=1");
        return;
    }
    setting();
    let d = Dir::new("real");
    let p = |n: &str| d.path(n);
    for k in ["host", "me"] {
        assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f", &p(k)]).status().unwrap().success());
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    d.script(".local/bin/tuiui", "echo \"$(ps -o comm= -p $(ps -o ppid= -p $PPID)) $COLORTERM [$TERM_PROGRAM] $TUIUI_THEME\" > \"$HOME/there\"\n");
    let real = Command::new("sh").args(["-c", "command -v mosh-server"]).output().unwrap();
    let real = String::from_utf8(real.stdout).unwrap().trim().to_string();
    let path = std::env::var("PATH").unwrap();
    fs::write(
        d.0.join("sshd_config"),
        format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nPidFile none\nStrictModes no\nUsePAM no\n\
PasswordAuthentication no\nKbdInteractiveAuthentication no\nSetEnv HOME={} PATH={}:{path} TERM_PROGRAM=kitty\n",
            p("host"), p("me.pub"), d.0.display(), p("bin"),
        ),
    )
    .unwrap();
    fs::write(
        d.0.join("config"),
        format!(
            "Host box\n HostName 127.0.0.1\n Port {port}\n IdentityFile {}\n IdentitiesOnly yes\n IdentityAgent none\n\
 UserKnownHostsFile {}\n StrictHostKeyChecking accept-new\n LogLevel ERROR\n",
            p("me"), p("known"),
        ),
    )
    .unwrap();
    let sh = this_machine(&d, "", "true");
    let ssh = d.script("myssh", &format!("exec ssh -F {} \"$@\"\n", p("config")));
    let mut sshd = Command::new("/usr/sbin/sshd")
        .args(["-D", "-e", "-f", &p("sshd_config")])
        .stderr(fs::File::create(d.0.join("sshd.log")).unwrap())
        .spawn()
        .unwrap();
    let up = wait(10, || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());

    let go = |types: Option<(&str, &str)>| {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        let _ = fs::remove_file(d.0.join("there"));
        let pty = native_pty_system().openpty(PtySize { rows: 24, cols: 100, pixel_width: 0, pixel_height: 0 }).unwrap();
        let mut c = CommandBuilder::new(std::env::current_exe().unwrap());
        c.args(["--ignored", "--exact", "connects_in_a_terminal", "--nocapture"]);
        c.env("TUIUI_TEST_SSH", &ssh);
        c.env("TUIUI_TEST_SH", &sh);
        c.env("TERM", "xterm-256color");
        if types.is_some() {
            c.env("TUIUI_TEST_YES", "Install mosh on box (box:22)?");
        }
        let mut child = pty.slave.spawn_command(c).unwrap();
        drop(pty.slave);
        let mut out = pty.master.try_clone_reader().unwrap();
        let mut keys = pty.master.take_writer().unwrap();
        let types = types.map(|(at, what)| (at.to_string(), what.to_string()));
        let text = std::thread::spawn(move || {
            let (mut all, mut some, mut types) = (Vec::new(), [0; 4096], types);
            while let Ok(n @ 1..) = std::io::Read::read(&mut out, &mut some) {
                all.extend_from_slice(&some[..n]);
                if let Some((_, what)) = types.take_if(|(at, _)| String::from_utf8_lossy(&all).contains(at.as_str())) {
                    std::io::Write::write_all(&mut keys, what.as_bytes()).unwrap();
                }
            }
            String::from_utf8_lossy(&all).into_owned()
        });
        let ended = wait(30, || child.try_wait().unwrap().is_some());
        if !ended {
            child.kill().unwrap();
        }
        child.wait().unwrap();
        drop(pty.master);
        (ended, text.join().unwrap(), d.read("there"))
    };
    let logins = |d: &Dir| d.read("sshd.log").matches("Accepted publickey").count();
    let open = go(None);
    let after_open = logins(&d);
    let noted = d.read(".cache/tuiui/mosh-server");
    // A server that names a port nobody listens on: packets that never arrive.
    d.script("bin/mosh-server", &format!("[ \"$1\" = --version ] && exec {real} --version\n{real} \"$@\" | sed 's/^MOSH CONNECT [0-9]*/MOSH CONNECT 60999/'\n"));
    let lost = go(None);
    let after_lost = logins(&d);
    // A machine without mosh: everything but mosh is on its PATH, and sudo and
    // apt-get are stand-ins. This sudo wants a password at a terminal. Only on
    // Linux, where the look does not find mosh in a folder of its own accord.
    let install = cfg!(target_os = "linux").then(|| {
        fs::remove_file(d.0.join("bin/mosh-server")).unwrap();
        fs::create_dir(d.0.join("sys")).unwrap();
        for f in fs::read_dir("/usr/bin").unwrap().chain(fs::read_dir("/bin").unwrap()).flatten() {
            if !["mosh-server", "sudo", "apt-get"].iter().any(|n| f.file_name() == *n) {
                let _ = std::os::unix::fs::symlink(f.path(), d.0.join("sys").join(f.file_name()));
            }
        }
        d.script("bin/sudo", "if [ ! -e \"$HOME/asked\" ]; then\n[ -t 0 ] && [ -t 1 ] || exit 1\nstty -echo; printf 'password for sudo: '; read -r p; stty echo; echo\n[ \"$p\" = secret ] || exit 1\ntouch \"$HOME/asked\"\nfi\nexec \"$@\"\n");
        d.script("bin/apt-get", &format!("echo \"$*\" >> \"$HOME/apt\"\n[ \"$1\" = update ] || ln -s {real} \"$HOME/bin/mosh-server\"\n"));
        sshd.kill().unwrap();
        sshd.wait().unwrap();
        let conf = d.read("sshd_config").replace(&format!(":{path} "), &format!(":{} ", p("sys")));
        fs::write(d.0.join("sshd_config"), conf).unwrap();
        sshd = Command::new("/usr/sbin/sshd").args(["-D", "-e", "-f", &p("sshd_config")]).stderr(fs::File::create(d.0.join("sshd.log")).unwrap()).spawn().unwrap();
        assert!(wait(10, || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()));
        (go(Some(("password for sudo: ", "secret\n"))), logins(&d), d.read("apt"))
    });
    sshd.kill().unwrap();
    sshd.wait().unwrap();

    let log = d.read("sshd.log");
    assert!(up, "{log}");
    let (ended, text, there) = open;
    assert!(ended && text.contains("SAID using mosh") && text.contains("ENDED Some(0)"), "{text}\n{log}");
    assert!(there.contains("mosh-server truecolor [] nord"), "{there}");
    assert_eq!(after_open, 1, "one login, so one password at most\n{log}");
    assert!(noted.split_whitespace().count() == 6, "the session is noted: {noted}");
    let (ended, text, there) = lost;
    assert!(ended && text.contains("SAID mosh could not reach it, using ssh"), "{text}\n{log}");
    assert!(there.contains("nord") && !there.contains("mosh-server"), "{there}");
    assert_eq!(after_lost, 2, "still one login each\n{log}");
    if let Some(((ended, text, there), logins, apt)) = install {
        assert!(ended && text.contains("SAID This would install it there: sudo apt-get update && sudo apt-get install -y mosh"), "{text}\n{log}");
        assert_eq!(apt, "update\ninstall -y mosh\n", "{text}");
        assert_eq!(d.read("log"), "", "nothing was installed on this machine");
        assert!(text.contains("SAID using mosh") && there.contains("mosh-server"), "{text}\n{there}");
        assert!(!text.contains("secret"), "a password does not show: {text}");
        assert_eq!(logins, 1, "installing needs no second login\n{log}");
    }
}
