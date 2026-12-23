//! `--instance <socket-dir>` tagging: every spawned daemon and apphost carries
//! its instance's socket dir on argv so cleanup can never pkill a real seat.

mod common;

use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Command, Child, Stdio};
use std::time::{Duration, Instant};
use tuiui::apphost::proto::{send, HostEvt, HostReq};
use tuiui::protocol::server_argv;

/// A runtime dir private to one test instance (mode 0700, owned by us).
fn scratch(tag: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("instance-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("xdg")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(root.join("xdg"), std::fs::Permissions::from_mode(0o700)).unwrap();
    root.join("xdg")
}

/// A `tuiui` command run against `xdg` as `user`, with stdin closed and debug off.
fn tuiui(xdg: &Path, user: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
    c.env("XDG_RUNTIME_DIR", xdg)
        .env("HOME", std::env::temp_dir())
        .env("USER", user)
        .env_remove("TUIUI_DEBUG")
        .stdin(Stdio::null());
    c
}

fn test_user() -> String {
    format!("it{}", std::process::id())
}

/// Holds the apphost child and socket file this test spawned. Drop kills the
/// child and removes the socket by exact path, so a failed assert cannot leak
/// either.
struct AppHostChild {
    child: Child,
    sock: PathBuf,
}

impl Drop for AppHostChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.sock);
    }
}

#[test]
fn server_argv_carries_the_instance_dir() {
    let dir = scratch("argv");
    let argv = server_argv("--daemon", &dir);
    assert_eq!(
        argv.as_slice(),
        &["--daemon", "--instance", dir.to_str().unwrap()]
    );
    let argv = server_argv("--apphost", &dir);
    assert_eq!(
        argv.as_slice(),
        &["--apphost", "--instance", dir.to_str().unwrap()]
    );
}

/// A directory name that is not UTF-8 reaches the server byte for byte.
#[test]
fn server_argv_keeps_the_directory_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let raw = std::ffi::OsStr::from_bytes(b"/x/\xff");
    let argv = server_argv("--daemon", Path::new(raw));
    assert_eq!(argv[2], raw);
    assert_eq!(tuiui::protocol::parse_instance(Some(&argv[2])).unwrap(), Path::new(raw));
}

/// `tuiui --apphost --instance <dir>` still starts a serving apphost whose
/// socket lives in the instance's socket dir.
#[test]
fn apphost_starts_with_instance_tag() {
    let user = test_user();
    let xdg = scratch("apphost");
    let instance = xdg.join(format!("tuiui-{user}"));
    let sock = instance.join("apphost.sock");
    let _app = AppHostChild {
        child: tuiui(&xdg, &user)
            .args(["--apphost", "--instance", &instance.to_string_lossy()])
            .spawn()
            .expect("spawn apphost"),
        sock: sock.clone(),
    };
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut connected = false;
    while Instant::now() < deadline {
        if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
            connected = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(connected, "apphost never accepted connections on {sock:?}");
    // It speaks the apphost protocol: a connect yields a Roster before any reply.
    let mut s = std::os::unix::net::UnixStream::connect(&sock).expect("connect apphost");
    send(&mut s, &HostReq::Watch { apps: vec![] }).expect("send Watch");
    let mut r = BufReader::new(s.try_clone().expect("clone stream"));
    // The first event after Watch must be a Roster; surface recv errors so a
    // transport failure is diagnosable instead of masked as a miss.
    let mut first_err: Option<std::io::Error> = None;
    let roster = (0..64).any(|_| {
        match tuiui::apphost::proto::recv::<HostEvt, _>(&mut r) {
            Ok(Some(HostEvt::Roster { .. })) => true,
            Ok(_) => false,
            Err(e) => {
                first_err.get_or_insert(e);
                false
            }
        }
    });
    assert!(roster, "apphost did not send a Roster{}",
        first_err.map(|e| format!(" (first recv error: {e})")).unwrap_or_default());
}

/// One private root holding HOME, TMPDIR, XDG_RUNTIME_DIR and every instance
/// directory a test uses, so no command here can look anywhere shared. Drop
/// stops each instance by its own directory.
struct Root {
    dir: PathBuf,
}

impl Root {
    fn new(tag: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{tag}{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["home", "tmp", "xdg"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            std::fs::set_permissions(dir.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Root { dir }
    }

    /// Run `tuiui <args>` with every shared location pointing inside the root.
    fn run(&self, args: &[&str]) -> std::process::Output {
        self.command(args).output().expect("run tuiui")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        c.args(args)
            .env("HOME", self.dir.join("home"))
            .env("TMPDIR", self.dir.join("tmp"))
            .env("XDG_RUNTIME_DIR", self.dir.join("xdg"))
            .env("XDG_CONFIG_HOME", self.dir.join("home/.config"))
            .env("USER", "it")
            .stdin(Stdio::null());
        c
    }

    /// Run a command that should exit at once; one that serves instead is
    /// killed after 5 s, so a wrong answer fails the test and never hangs it.
    fn run_briefly(&self, mut c: Command) -> std::process::Output {
        let mut c = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while c.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = c.kill();
        c.wait_with_output().unwrap()
    }

    fn inst(&self, name: &str) -> String {
        self.dir.join(name).to_string_lossy().into_owned()
    }

    /// The pids of the apps `ps --json` lists, or `None` when no host answers.
    fn pids(&self, flag: &[&str]) -> Option<(PathBuf, Vec<u64>)> {
        let o = self.run(&[flag, &["ps", "--json"]].concat());
        if !o.status.success() {
            return None;
        }
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).ok()?;
        let pids = v["apps"].as_array()?.iter().filter_map(|a| a["pid"].as_u64()).collect();
        Some((PathBuf::from(v["instance"].as_str()?), pids))
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        for n in ["a", "b"] {
            let dir = self.inst(n);
            let _ = common::stop(&["--instance", &dir, "kill"], |a| self.run(a));
        }
        // The default instance of this private environment: root/xdg/tuiui-it.
        let _ = common::stop(&["kill"], |a| self.run(a));
    }
}

fn ok(o: &std::process::Output, what: &str) {
    assert!(
        o.status.success(),
        "{what} failed ({}): {}{}",
        o.status,
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

/// `--instance DIR` reaches exactly DIR: with no host there it finds nothing
/// and kills nothing, even while a default host and another explicit one run.
#[test]
fn explicit_instance_never_reaches_another_host() {
    let r = Root::new("ix");
    let (a, b) = (r.inst("a"), r.inst("b"));
    let on_a = ["--instance", a.as_str()];
    ok(&r.run(&["start"]), "start the default host");
    ok(&r.run(&["launch", "--name", "def", "cat"]), "launch on the default host");
    ok(&r.run(&["--instance", &a, "start"]), "start host a");
    ok(&r.run(&["--instance", &a, "launch", "--name", "one", "cat"]), "launch on host a");
    let (default_dir, default_pids) = r.pids(&[]).expect("default host answers");
    let (a_dir, a_pids) = r.pids(&on_a).expect("host a answers");
    assert_eq!(a_dir, Path::new(&a));
    assert_ne!(default_dir, a_dir);
    assert_eq!((default_pids.len(), a_pids.len()), (1, 1));
    assert_ne!(default_pids, a_pids);

    // Nothing runs in b: ps finds nothing, and kill reaches nobody.
    assert!(r.pids(&["--instance", &b]).is_none(), "ps on an empty instance found a host");
    let o = r.run(&["--instance", &b, "kill"]);
    assert!(String::from_utf8_lossy(&o.stdout).contains("no daemon running"), "{o:?}");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(r.pids(&[]).expect("default host survived").1, default_pids);
    assert_eq!(r.pids(&on_a).expect("host a survived").1, a_pids);

    // Positive control: the same kill aimed at a stops a, and only a.
    ok(&common::stop(&["--instance", &a, "kill"], |a| r.run(a)), "kill host a");
    let deadline = Instant::now() + Duration::from_secs(8);
    while r.pids(&on_a).is_some() {
        assert!(Instant::now() < deadline, "host a outlived its own kill");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(r.pids(&[]).expect("default host survived a's kill").1, default_pids);
}

/// A reload respawns the daemon in the same instance, with its apps intact.
#[test]
fn reload_stays_in_its_instance() {
    let r = Root::new("ir");
    let a = r.inst("a");
    let on_a = ["--instance", a.as_str()];
    ok(&r.run(&["--instance", &a, "start"]), "start host a");
    ok(&r.run(&["--instance", &a, "launch", "--name", "one", "cat"]), "launch on host a");
    let before = r.pids(&on_a).expect("host a answers");
    ok(&r.run(&["--instance", &a, "reload"]), "reload host a");
    assert_eq!(r.pids(&on_a).expect("host a answers after the reload"), before);
    assert!(r.pids(&[]).is_none(), "the reload started a default host");
}

#[test]
fn bad_instance_arguments_are_refused() {
    use std::os::unix::fs::PermissionsExt;
    let r = Root::new("ib");
    let a = r.inst("a");
    let long = r.inst(&"x".repeat(200));
    for args in [
        vec!["--instance"],
        vec!["--instance", "", "ps"],
        vec!["--instance", "relative/dir", "ps"],
        vec!["--instance", &long, "ps"],
        vec!["--instance", &a, "service", "status"],
    ] {
        let o = r.run(&args);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {o:?}");
        // The usage line, not just any exit 2: an unknown command exits 2 too.
        assert!(String::from_utf8_lossy(&o.stderr).contains("usage: tuiui --instance DIR"), "{args:?}: {o:?}");
    }
    // A server with a broken tag must not fall back to the default instance.
    for args in [vec!["--daemon", "--instance"], vec!["--apphost", "--instance", "relative/dir"]] {
        let o = r.run_briefly(r.command(&args));
        assert_eq!(o.status.code(), Some(2), "{args:?}: {o:?}");
        assert!(String::from_utf8_lossy(&o.stderr).contains("usage: tuiui --instance DIR"), "{args:?}: {o:?}");
    }
    // An existing directory that is not private is refused, never chmodded:
    // `--instance ~` must not change the mode of a home directory.
    let shared = r.dir.join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    let o = r.run(&["--instance", &shared.to_string_lossy(), "start"]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("not private"), "{o:?}");
    assert_eq!(std::fs::metadata(&shared).unwrap().permissions().mode() & 0o777, 0o755);
    // The server forms refuse it too, whichever side the flag is on.
    let shared = shared.to_string_lossy().into_owned();
    for args in [
        ["--daemon", "--instance", &shared],
        ["--apphost", "--instance", &shared],
        ["--instance", &shared, "--daemon"],
    ] {
        let o = r.run_briefly(r.command(&args));
        assert_eq!(o.status.code(), Some(2), "{args:?}: {o:?}");
        assert!(String::from_utf8_lossy(&o.stderr).contains("not private"), "{args:?}: {o:?}");
        assert_eq!(std::fs::metadata(&shared).unwrap().permissions().mode() & 0o777, 0o755, "{args:?}");
    }
}

/// Bytes that are not UTF-8 are a usage error in every position, not a panic.
#[test]
fn arguments_that_are_not_utf8_are_refused() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let r = Root::new("iu");
    let mut raw = r.dir.join("a").into_os_string();
    raw.push(OsStr::from_bytes(b"\xff"));
    let raw: &OsStr = &raw;
    let word = |w: &'static str| OsStr::new(w);
    for args in [
        vec![word("--instance"), raw, word("ps")],
        vec![word("--daemon"), word("--instance"), raw],
        vec![word("kill-app"), raw],
    ] {
        let mut c = r.command(&[]);
        c.args(&args);
        let o = r.run_briefly(c);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {o:?}");
        assert!(String::from_utf8_lossy(&o.stderr).contains("not valid UTF-8"), "{args:?}: {o:?}");
    }
}

/// The flag works before any command, the server ones included.
#[test]
fn servers_start_with_the_flag_in_front() {
    let r = Root::new("iv");
    for (name, server, sock) in [("a", "--daemon", "daemon.sock"), ("b", "--apphost", "apphost.sock")] {
        let dir = r.inst(name);
        let sock = Path::new(&dir).join(sock);
        let mut child = r.command(&["--instance", &dir, server]).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut up = false;
        while !up && Instant::now() < deadline && child.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(50));
            up = std::os::unix::net::UnixStream::connect(&sock).is_ok();
        }
        // Stop the instance first: killing the daemon alone would orphan the
        // app server it started.
        let _ = common::stop(&["--instance", &dir, "kill"], |a| r.run(a));
        let _ = child.kill();
        let _ = child.wait();
        assert!(up, "{server} never listened on {sock:?}");
    }
}

/// The default directory is tuiui's own: one left with a wider mode is still
/// tightened, not refused, so an upgrade or reload keeps working there.
#[test]
fn the_default_directory_is_still_repaired() {
    use std::os::unix::fs::PermissionsExt;
    let r = Root::new("id");
    let dir = r.dir.join("xdg/tuiui-it");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    ok(&r.run(&["start"]), "start in a default directory with mode 0755");
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
}

/// A second app server leaves a live one alone, also when it finds the default
/// directory without the permission it needs to see that one.
fn a_second_app_server_leaves_the_live_one_alone(mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    let xdg = scratch(&format!("as{mode:o}"));
    let dir = xdg.join("tuiui-as");
    let sock = dir.join("apphost.sock");
    let start = || AppHostChild {
        child: tuiui(&xdg, "as").arg("--apphost").spawn().expect("spawn apphost"),
        sock: sock.clone(),
    };
    let chmod = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m)).expect("chmod");
    let answering = || UnixStream::connect(&sock).ok().and_then(|s| tuiui::peercred::peer_pid(&s));
    let wait = |f: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !f() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    };
    let first = start();
    let live = Some(first.child.id() as i32);
    assert!(wait(&mut || answering() == live), "the first app server never answered");

    chmod(mode);
    let mut second = start();
    let ended = wait(&mut || second.child.try_wait().unwrap().is_some());
    chmod(0o700);
    assert!(ended, "mode {mode:o}: the second app server must end, not serve");
    assert_eq!(answering(), live, "mode {mode:o}: the first app server must keep its socket");
}

#[test]
fn a_second_app_server_leaves_the_live_one_alone_at_mode_0000() {
    a_second_app_server_leaves_the_live_one_alone(0o000);
}

#[test]
fn a_second_app_server_leaves_the_live_one_alone_at_mode_0600() {
    a_second_app_server_leaves_the_live_one_alone(0o600);
}

/// Test files that may run the tuiui binary without naming an instance, each
/// with its reason. Everything else must pass `--instance` on every invocation,
/// so no test can ever reach a host outside its own directory.
const INSTANCE_FREE: &[(&str, &str)] = &[(
    "version_tests.rs",
    "`version`, `--version` and `-V` print and exit before any socket, instance \
     or terminal handling, so no host is reachable and there is nothing to name.",
)];

/// Every test that runs the tuiui binary names its own instance directory: a
/// test's `kill` or probe must never be able to reach a real session. Reads
/// the tests/ sources and fails on any file that runs the binary without the
/// `--instance` argv token, apart from the allowlist above.
#[test]
fn every_cli_test_names_its_instance() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .expect("read tests/")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".rs"))
        .collect();
    names.sort();
    let mut offenders = vec![];
    for name in names {
        let src = std::fs::read_to_string(dir.join(&name)).expect("read source");
        if !src.contains("CARGO_BIN_EXE_tuiui") {
            continue;
        }
        if INSTANCE_FREE.iter().any(|(f, _)| *f == name) {
            continue;
        }
        // The quoted token is the argv literal; a pkill regex that merely
        // mentions --instance inside a longer string does not count.
        if !src.contains("\"--instance\"") {
            offenders.push(name);
        }
    }
    assert!(
        offenders.is_empty(),
        "these test files run the tuiui binary without naming an instance \
         (pass --instance <dir> on every invocation, or add the file to \
         INSTANCE_FREE with a reason): {offenders:?}"
    );
}
