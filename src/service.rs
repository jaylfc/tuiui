//! Install tuiui as a per-user service (launchd / systemd --user / ~/.profile
//! fallback): the app host, which restarts on crash, and a one-shot
//! `tuiui start` that brings the daemon and the saved seats back.

use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const LAUNCHD_LABEL: &str = "co.uk.janlabs.tuiui-apphost";
const LAUNCHD_SEATS_LABEL: &str = "co.uk.janlabs.tuiui-seats";
const SYSTEMD_UNIT: &str = "tuiui-apphost.service";
const SYSTEMD_SEATS_UNIT: &str = "tuiui-seats.service";
const PROFILE_START: &str = "# >>> tuiui apphost >>>";
const PROFILE_END: &str = "# <<< tuiui apphost <<<";

/// Which backend this platform uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Launchd,
    Systemd,
    Profile,
    Unsupported,
}

/// Variables that decide which socket directory and which settings tuiui uses.
/// A service that sees other values than the shell would run a second, empty
/// instance and find no seats, so these are also cleared when the shell has none.
const INSTANCE_ENV: [&str; 4] = ["USER", "TMPDIR", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"];

/// Environment to bake into the service so the apphost can find/launch apps
/// (a service's own env is sparse). Captured from the install-time shell.
fn service_env() -> Vec<(String, String)> {
    ["PATH", "HOME", "SHELL", "LANG"]
        .iter()
        .chain(&INSTANCE_ENV)
        .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
        .collect()
}

// ---- Templates ----
//
// An update recognises an installed file only if it can write the same bytes
// again. Before changing any template here (or `xml_escape`, `unit_word`,
// `unit_env`, `agent_plist`, `sh_quote`), keep the old one next to it, as the
// `v02_` functions do, and try it in `read_installed`. Otherwise every file that
// an earlier release installed reads as edited.

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// launchd LaunchAgent plist (macOS) for the apphost, restarted on a crash.
pub fn launchd_plist(label: &str, exe: &str, env: &[(String, String)]) -> String {
    agent_plist(label, exe, "--apphost", "<key>KeepAlive</key>\n  <dict><key>SuccessfulExit</key><false/></dict>", env)
}

/// LaunchAgent that runs `<exe> start` once per login. launchd ends what is left
/// of a job's process group when the job exits, which must not hit the daemon.
pub fn launchd_seats_plist(label: &str, exe: &str, env: &[(String, String)]) -> String {
    agent_plist(label, exe, "start", "<key>AbandonProcessGroup</key><true/>", env)
}

fn agent_plist(label: &str, exe: &str, arg: &str, policy: &str, env: &[(String, String)]) -> String {
    let mut env_xml = String::new();
    for (k, v) in env {
        env_xml.push_str(&format!(
            "    <key>{}</key><string>{}</string>\n",
            k,
            xml_escape(v)
        ));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n  \
<key>Label</key><string>{label}</string>\n  \
<key>ProgramArguments</key>\n  <array>\n    <string>{exe}</string>\n    <string>{arg}</string>\n  </array>\n  \
<key>RunAtLoad</key><true/>\n  \
{policy}\n  \
<key>ProcessType</key><string>Background</string>\n  \
<key>EnvironmentVariables</key>\n  <dict>\n{env_xml}  </dict>\n\
</dict>\n</plist>\n",
        exe = xml_escape(exe)
    )
}

/// One word of a unit file: `%` is a specifier there, and a value with spaces (a
/// WSL `PATH`) or quotes must be quoted or it is cut short. `$` stays as it is:
/// systemd expands it in the arguments of a command, not in its program path.
fn unit_word(s: &str) -> String {
    let s = s.replace('%', "%%");
    if s.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '\\')) {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s
    }
}

fn unit_env(env: &[(String, String)]) -> String {
    let mut lines = String::new();
    for (k, v) in env {
        lines.push_str(&format!("Environment={}\n", unit_word(&format!("{k}={v}"))));
    }
    for k in INSTANCE_ENV.iter().filter(|k| !env.iter().any(|(set, _)| set == *k)) {
        lines.push_str(&format!("UnsetEnvironment={k}\n"));
    }
    lines
}

/// One program that runs out of memory ends alone. systemd's own default stops
/// the whole unit then: the app server with every window, or the daemon.
const OOM_POLICY: &str = "OOMPolicy=continue\n";

/// A unit of today as v0.3.0 to v0.3.3 wrote it.
fn v03_unit(unit: &str) -> String {
    unit.replacen(OOM_POLICY, "", 1)
}

/// systemd user unit (Linux / WSL with systemd).
pub fn systemd_unit(exe: &str, env: &[(String, String)]) -> String {
    format!(
        "[Unit]\nDescription=tuiui apphost (keeps your terminal apps alive)\nAfter=default.target\n\n\
[Service]\nType=simple\nExecStart={exe} --apphost\nRestart=on-failure\nRestartSec=2\n{OOM_POLICY}{env}\n\
[Install]\nWantedBy=default.target\n",
        exe = unit_word(exe),
        env = unit_env(env)
    )
}

/// The systemd unit of v0.2.0 to v0.2.19: values are not quoted or escaped.
/// Their LaunchAgent is the same text as [`launchd_plist`] writes today.
fn v02_systemd_unit(exe: &str, env: &[(String, String)]) -> String {
    let lines: String = env.iter().map(|(k, v)| format!("Environment={k}={v}\n")).collect();
    format!(
        "[Unit]\nDescription=tuiui apphost (keeps your terminal apps alive)\nAfter=default.target\n\n\
[Service]\nType=simple\nExecStart={exe} --apphost\nRestart=on-failure\nRestartSec=2\n{lines}\n\
[Install]\nWantedBy=default.target\n"
    )
}

/// systemd user unit that runs `<exe> start` once.
///
/// - `After=default.target`: the apphost unit is ordered after that target, so
///   without it the two units and the target form a cycle, and systemd drops one
///   of the start jobs at boot.
/// - `KillMode=process`: the daemon is left behind in this unit, and must
///   outlive it when the unit is stopped or a seat failed to start.
/// - No start timeout: seats open `seat_stagger_secs` apart.
pub fn systemd_seats_unit(exe: &str, env: &[(String, String)]) -> String {
    format!(
        "[Unit]\nDescription=tuiui start (opens your saved seats)\nWants={SYSTEMD_UNIT}\nAfter=default.target {SYSTEMD_UNIT}\n\n\
[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart={exe} start\nKillMode=process\nTimeoutStartSec=infinity\n{OOM_POLICY}{env}\n\
[Install]\nWantedBy=default.target\n",
        exe = unit_word(exe),
        env = unit_env(env)
    )
}

/// `s` as one word for `sh`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Guarded ~/.profile block (no-systemd fallback). Idempotent via the markers,
/// and `tuiui start` itself adds nothing to what already runs. The `trap` is for
/// a login that drops while the seats are still opening, a pause apart.
pub fn profile_block(exe: &str) -> String {
    let exe = sh_quote(exe);
    format!(
        "{PROFILE_START}\n\
# Start tuiui and your saved seats at login, in the background (no user systemd).\n\
if [ -x {exe} ]; then\n  \
( trap '' HUP; {exe} start >/dev/null 2>&1 </dev/null & )\nfi\n\
{PROFILE_END}\n"
    )
}

/// The `~/.profile` block of v0.2.0 to v0.2.19.
fn v02_profile_block(exe: &str, sock: &str) -> String {
    format!(
        "{PROFILE_START}\n\
# Auto-start the tuiui apphost in the background (no systemd available).\n\
if command -v {exe} >/dev/null 2>&1 && [ ! -S \"{sock}\" ]; then\n  \
( {exe} --apphost >/dev/null 2>&1 & )\nfi\n\
{PROFILE_END}\n"
    )
}

/// One half of the service, as found on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Installed {
    No,
    /// The systemd unit file is there, but nothing starts it.
    Disabled,
    Yes,
}

/// What `service status` measured.
#[derive(Debug, Clone)]
pub struct Facts {
    pub exe: String,
    /// Login name for the `loginctl` hint, or the uid.
    pub user: String,
    pub socket_dir: String,
    pub running: bool,
    pub apphost: Installed,
    pub seats: Installed,
    /// systemd lingering; `None` when it could not be read.
    pub linger: Option<bool>,
    /// The machine runs systemd, whether or not `systemctl --user` answers here.
    pub systemd_host: bool,
}

/// Read the output of `loginctl show-user <uid> -p Linger`.
pub fn parse_linger(out: &str) -> Option<bool> {
    match out.trim() {
        "Linger=yes" => Some(true),
        "Linger=no" => Some(false),
        _ => None,
    }
}

/// Whether tuiui and the saved seats come back after a reboot by themselves, and
/// if not, what is missing.
pub fn boot_line(backend: Backend, f: &Facts) -> String {
    let answer = match (backend, f.seats) {
        (Backend::Unsupported, _) => "no, this platform has no service support".to_string(),
        (Backend::Profile, Installed::No) if f.systemd_host => format!("unknown, {}", systemd_silent(f)),
        (_, Installed::No) if f.apphost == Installed::No => "no, not installed; run `tuiui service install`".to_string(),
        (_, Installed::No) => {
            "no, only the app server is installed, not your seats; run `tuiui service install` again".to_string()
        }
        (_, Installed::Disabled) => format!("no, {SYSTEMD_SEATS_UNIT} is disabled; run `tuiui service install` again"),
        (Backend::Systemd, Installed::Yes) => match f.linger {
            Some(true) => "yes (lingering is on)".to_string(),
            Some(false) => format!(
                "no, only at your first login, because lingering is off; still missing: `loginctl enable-linger {}`",
                f.user
            ),
            None => format!(
                "unknown, loginctl did not say whether lingering is on; `loginctl enable-linger {}` turns it on",
                f.user
            ),
        },
        (Backend::Launchd, Installed::Yes) => "no, at login (a LaunchAgent runs when you log in)".to_string(),
        (Backend::Profile, Installed::Yes) if f.systemd_host => {
            format!("unknown, {}. Separately, ~/.profile runs `tuiui start` when you log in", systemd_silent(f))
        }
        (Backend::Profile, Installed::Yes) => format!(
            "no, at login: ~/.profile runs `tuiui start` when you log in, and there is no user systemd to do it at boot. \
For a container, have its own startup run this as {}: {} start",
            f.user,
            sh_quote(&f.exe)
        ),
    };
    format!("starts at boot: {answer}")
}

/// What to do on a systemd machine whose user instance this shell cannot reach.
fn systemd_silent(f: &Facts) -> String {
    format!(
        "this machine runs systemd, but `systemctl --user` does not answer in this shell (often so under su, sudo or a \
container exec), so its units were not checked; log in as {} directly and run `tuiui service install` there",
        f.user
    )
}

/// The measured part of `tuiui service status`.
pub fn status_lines(backend: Backend, f: &Facts) -> Vec<String> {
    let word = |i: Installed| match i {
        Installed::No => "no",
        Installed::Disabled => "yes, but disabled",
        Installed::Yes => "yes",
    };
    vec![
        format!("backend: {backend:?}"),
        format!("app server installed: {}", word(f.apphost)),
        format!("seats at start installed: {}", word(f.seats)),
        format!("running: {} ({})", if f.running { "yes" } else { "no" }, f.socket_dir),
        boot_line(backend, f),
    ]
}

fn current_exe() -> io::Result<String> {
    Ok(std::env::current_exe()?.to_string_lossy().into_owned())
}

/// Whether a usable systemd `--user` instance is available.
fn has_user_systemd() -> bool {
    match Command::new("systemctl").stdin(Stdio::null())
        .args(["--user", "show-environment"])
        .output()
    {
        Ok(out) => {
            out.status.success()
                && !String::from_utf8_lossy(&out.stderr).contains("Failed to connect")
        }
        Err(_) => false,
    }
}

/// The backend that would be used on this machine.
pub fn backend() -> Backend {
    if cfg!(target_os = "macos") {
        Backend::Launchd
    } else if cfg!(target_os = "linux") {
        if has_user_systemd() {
            Backend::Systemd
        } else {
            Backend::Profile
        }
    } else {
        Backend::Unsupported
    }
}

fn launchd_plist_path(label: &str) -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join("Library/LaunchAgents").join(format!("{label}.plist")))
}
fn systemd_unit_path(unit: &str) -> Option<PathBuf> {
    dirs::config_dir().map(|c| c.join("systemd/user").join(unit))
}
fn profile_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".profile"))
}

fn write_file(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text)
}

/// Run `systemctl --user <args>`; a failure names the command.
fn systemctl(args: &[&str]) -> io::Result<()> {
    let st = Command::new("systemctl").stdin(Stdio::null()).arg("--user").args(args).status()?;
    if st.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("`systemctl --user {}` failed", args.join(" "))))
    }
}

/// What `install` asks of `systemctl --user`, in order.
const SYSTEMD_INSTALL: [&[&str]; 4] = [
    &["daemon-reload"],
    &["enable", "--now", SYSTEMD_UNIT],
    &["enable", SYSTEMD_SEATS_UNIT],
    // `restart`, because the unit stays active after its job is done. That may cut
    // short a `tuiui start` that is still opening seats; the new one goes on with
    // the seats that are missing. Not waited for: there are pauses between seats.
    &["restart", "--no-block", SYSTEMD_SEATS_UNIT],
];

/// Run `launchctl <args>`; whether it succeeded.
fn launchctl(args: &[&str]) -> io::Result<bool> {
    Ok(Command::new("launchctl").stdin(Stdio::null()).args(args).status()?.success())
}

/// Load one LaunchAgent through `run` (`launchctl`).
fn load_agent(domain: &str, path: &str, run: &mut dyn FnMut(&[&str]) -> io::Result<bool>) -> io::Result<()> {
    if !run(&["bootstrap", domain, path])? {
        // Older macOS fallback.
        if !run(&["load", "-w", path])? {
            return Err(io::Error::other(format!(
                "`launchctl bootstrap {domain} {path}` and `launchctl load -w {path}` failed"
            )));
        }
    }
    Ok(())
}

/// The service's app server was just stopped. The daemon that used it would wait
/// for the next one, which may be another build's or never come: `end` it. While
/// an app server still `answers` after `tries` looks, it is not the service's,
/// and its apps and daemon are left alone.
fn end_stale_daemon(tries: u32, mut answers: impl FnMut() -> bool, end: impl FnOnce()) {
    if (0..tries).any(|_| !answers()) {
        end();
    }
}

/// [`end_stale_daemon`] for this instance, giving the app server 3 s to go.
fn end_daemon_without_apphost(end_daemon: fn()) {
    let mut first = true;
    let answers = || {
        if !std::mem::take(&mut first) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        apphost_answers()
    };
    end_stale_daemon(30, answers, || {
        crate::dbg_log("service: the app server is stopped, ending the daemon that used it");
        end_daemon();
    });
}

fn apphost_answers() -> bool {
    std::os::unix::net::UnixStream::connect(crate::protocol::apphost_socket_path()).is_ok()
}

/// The app server that installing or uninstalling the service would end.
pub struct Supervised {
    /// Its instance directory, which need not be the one of this shell.
    pub dir: PathBuf,
    /// Its process, where the supervisor names it.
    pub pid: Option<u32>,
}

/// The app server that installing or uninstalling the service ends, with its
/// apps. systemd leaves a running one alone at an install; launchd has to
/// unload the agent first, and cannot say whose app server answers.
pub fn ends_app_server(installs: bool) -> Option<Supervised> {
    let here = crate::protocol::socket_dir;
    match backend() {
        Backend::Launchd => {
            let agent = std::fs::read_to_string(launchd_plist_path(LAUNCHD_LABEL).filter(|p| p.exists())?).unwrap_or_default();
            let env = parse_agent(&agent).env;
            let dir = if env.is_empty() { here() } else { dir_of(|k| env.iter().find(|(set, _)| set == k).map(|(_, v)| v.clone())) };
            let answers = |d: &Path| std::os::unix::net::UnixStream::connect(d.join("apphost.sock")).is_ok();
            answers(&dir).then_some(Supervised { dir, pid: None })
        }
        Backend::Systemd => {
            if installs || !systemd_unit_path(SYSTEMD_UNIT)?.exists() {
                return None;
            }
            // Also when systemd does not say it: then nobody knows that nothing
            // runs, and the question has to say so.
            let pid = main_pid(SYSTEMD_UNIT).unwrap_or(u32::MAX);
            if pid == 0 {
                return None;
            }
            // Zero bytes stand between the variables.
            let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
            let env = String::from_utf8_lossy(&env);
            let get = |k: &str| env.split('\0').find_map(|pair| pair.strip_prefix(k)?.strip_prefix('=').map(String::from));
            Some(Supervised { dir: if env.is_empty() { here() } else { dir_of(get) }, pid: Some(pid) })
        }
        Backend::Profile | Backend::Unsupported => None,
    }
}

/// The instance directory of a program with the variables `get` knows.
fn dir_of(get: impl Fn(&str) -> Option<String>) -> PathBuf {
    let tmp = get("TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
    crate::protocol::socket_dir_of(get("XDG_RUNTIME_DIR").map(PathBuf::from), &tmp, get("USER"))
}

/// The main process of `unit`, 0 when it does not run. `None`: systemd did not say.
fn main_pid(unit: &str) -> Option<u32> {
    let out = Command::new("systemctl").stdin(Stdio::null()).args(["--user", "show", "-p", "MainPID", unit]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).lines().find_map(|l| l.strip_prefix("MainPID="))?.trim().parse().ok()
}

/// Install + start the per-user service for this platform. `end_daemon` stops a
/// running daemon and waits until it is gone.
pub fn install(end_daemon: fn()) -> io::Result<()> {
    let exe = current_exe()?;
    let env = service_env();
    let backend = backend();
    match backend {
        Backend::Launchd => {
            let uid = unsafe { libc::getuid() };
            let domain = format!("gui/{uid}");
            let mut agents = Vec::new();
            for (label, text) in [
                (LAUNCHD_LABEL, launchd_plist(LAUNCHD_LABEL, &exe, &env)),
                (LAUNCHD_SEATS_LABEL, launchd_seats_plist(LAUNCHD_SEATS_LABEL, &exe, &env)),
            ] {
                let path = launchd_plist_path(label).ok_or_else(|| io::Error::other("no home dir"))?;
                write_file(&path, &text)?;
                agents.push(path.to_string_lossy().into_owned());
            }
            // Replace any existing instance: the seats job ends first, so that it
            // cannot start a daemon in between.
            for path in agents.iter().rev() {
                let _ = launchctl(&["bootout", &domain, path]);
            }
            end_daemon_without_apphost(end_daemon);
            for path in &agents {
                load_agent(&domain, path, &mut launchctl)?;
            }
            println!("tuiui: service installed (launchd: {LAUNCHD_LABEL}, {LAUNCHD_SEATS_LABEL}).");
        }
        Backend::Systemd => {
            for (unit, text) in
                [(SYSTEMD_UNIT, systemd_unit(&exe, &env)), (SYSTEMD_SEATS_UNIT, systemd_seats_unit(&exe, &env))]
            {
                write_file(&systemd_unit_path(unit).ok_or_else(|| io::Error::other("no config dir"))?, &text)?;
            }
            for args in SYSTEMD_INSTALL {
                systemctl(args)?;
            }
            // Left by an install from a shell that could not reach systemd.
            remove_profile_block()?;
            println!("tuiui: service installed (systemd --user: {SYSTEMD_UNIT}, {SYSTEMD_SEATS_UNIT}).");
            // A start at boot needs lingering. The line printed below measures
            // it once more and names the command if it is still off.
            let record = linger_record();
            let done = turn_linger_on(linger_uid(), measure_linger(), record.as_deref(), &mut loginctl, &mut measure_linger);
            if done != LingerOn::Left {
                crate::dbg_log(&format!("service: turning lingering on: {done:?}"));
            }
            for line in done.lines(&user_name()) {
                println!("tuiui: {line}");
            }
        }
        Backend::Profile => {
            let path = profile_path().ok_or_else(|| io::Error::other("no home dir"))?;
            // Only a missing file counts as empty, or a failed read would
            // replace the user's profile with our block alone.
            let mut text = match std::fs::read_to_string(&path) {
                Ok(t) => strip_profile_block(&t),
                Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
            };
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&profile_block(&exe));
            std::fs::write(&path, text)?;
            // Start it now too, in its own process group so that closing this
            // terminal does not end it between two seats.
            Command::new(&exe)
                .arg("start")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()?;
            println!("tuiui: added `tuiui start` to {} (`systemctl --user` does not answer here).", path.display());
        }
        Backend::Unsupported => {
            eprintln!("tuiui: service install is not supported on this platform.");
            return Ok(());
        }
    }
    println!("tuiui: {}", boot_line(backend, &measure(backend)?));
    Ok(())
}

/// Remove the per-user service. `end_daemon` as for [`install`].
pub fn uninstall(end_daemon: fn()) -> io::Result<()> {
    match backend() {
        Backend::Launchd => {
            let uid = unsafe { libc::getuid() };
            for path in [LAUNCHD_SEATS_LABEL, LAUNCHD_LABEL].into_iter().filter_map(launchd_plist_path) {
                let _ = launchctl(&["bootout", &format!("gui/{uid}"), &path.to_string_lossy()]);
                let _ = std::fs::remove_file(&path);
            }
            end_daemon_without_apphost(end_daemon);
            println!("tuiui: service removed (launchd).");
        }
        Backend::Systemd => {
            for unit in [SYSTEMD_SEATS_UNIT, SYSTEMD_UNIT] {
                let Some(path) = systemd_unit_path(unit).filter(|p| p.exists()) else { continue };
                if let Err(e) = systemctl(&["disable", "--now", unit]) {
                    eprintln!("tuiui: {e}");
                }
                let _ = std::fs::remove_file(&path);
            }
            let _ = systemctl(&["daemon-reload"]);
            end_daemon_without_apphost(end_daemon);
            remove_profile_block()?;
            println!("tuiui: service removed (systemd --user).");
            let done = turn_linger_off(linger_uid(), linger_record().as_deref(), &mut loginctl);
            if done != LingerOff::Left {
                crate::dbg_log(&format!("service: turning lingering off: {done:?}"));
            }
            for line in done.lines(&user_name()) {
                println!("tuiui: {line}");
            }
        }
        Backend::Profile => {
            remove_profile_block()?;
            println!("tuiui: auto-start removed from ~/.profile.");
        }
        Backend::Unsupported => {}
    }
    Ok(())
}

/// If the per-user apphost service is installed, ask its supervisor to start it
/// (so the supervised — and, on macOS, GUI-session / Keychain-capable — apphost
/// owns the socket) and return `true`. Returns `false` when no service is
/// installed for this platform, so the caller falls back to a direct spawn.
///
/// This is what keeps the daemon's on-demand spawn from racing and beating the
/// service: when a service exists, the daemon defers to it instead of starting a
/// competing apphost that wouldn't be in the login session.
pub fn ensure_started() -> bool {
    match backend() {
        Backend::Launchd => {
            let Some(path) = launchd_plist_path(LAUNCHD_LABEL) else {
                return false;
            };
            if !path.exists() {
                return false;
            }
            let uid = unsafe { libc::getuid() };
            let label = format!("gui/{uid}/{LAUNCHD_LABEL}");
            // `kickstart` starts the agent if it isn't running (and is a no-op if
            // it already is). No `-k`, so a running apphost is left untouched.
            matches!(
                Command::new("launchctl").stdin(Stdio::null()).args(["kickstart", &label]).status(),
                Ok(s) if s.success()
            )
        }
        Backend::Systemd => {
            let Some(path) = systemd_unit_path(SYSTEMD_UNIT) else {
                return false;
            };
            if !path.exists() {
                return false;
            }
            matches!(
                Command::new("systemctl").stdin(Stdio::null()).args(["--user", "start", SYSTEMD_UNIT]).status(),
                Ok(s) if s.success()
            )
        }
        // The profile-hook backend has no supervisor to invoke (the login shell
        // starts it); and Unsupported has none at all. Fall back to a spawn.
        Backend::Profile | Backend::Unsupported => false,
    }
}

/// The app server at the other end of `s` if systemd runs it. It serves the
/// default instance only. Never so with launchd: it leaves an agent that ended
/// cleanly alone, so waiting for it could last for ever. Asking it to start the
/// agent ([`ensure_started`]) always works.
pub fn runs_app_server(s: &std::os::unix::net::UnixStream) -> Option<u32> {
    let pid = crate::peercred::peer_pid(s)? as u32;
    (crate::protocol::is_default_instance() && systemd_runs(pid)).then_some(pid)
}

#[cfg(target_os = "linux")]
fn systemd_runs(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup")).is_ok_and(|text| in_unit(&text, SYSTEMD_UNIT))
}

#[cfg(not(target_os = "linux"))]
fn systemd_runs(_: u32) -> bool {
    false
}

/// Whether the text of a `/proc/<pid>/cgroup` names `unit`.
fn in_unit(cgroup: &str, unit: &str) -> bool {
    cgroup.lines().any(|l| l.split('/').any(|part| part == unit))
}

/// Whether this process belongs to `tuiui-seats.service`. The desktop that it
/// started does too, and so may an app of that desktop.
pub fn in_seats_unit() -> bool {
    std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|text| in_unit(&text, SYSTEMD_SEATS_UNIT))
}

/// How the main process of a unit ended.
#[derive(Debug, PartialEq)]
enum Ending {
    /// systemd has not noticed the end yet.
    NotYet,
    /// By itself with exit code 0, as after a stop message.
    Clean,
    /// Any other way: a signal, `systemctl stop`, a crash, or it is another process.
    Other,
}

/// Read `systemctl show -p ExecMainPID,ExecMainCode,ExecMainStatus`. The code
/// is that of `waitid`: 1 means that the process ended by itself.
fn ending(show: &str, pid: u32) -> Ending {
    let of = |key: &str| show.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).and_then(|v| v.trim().parse::<u32>().ok());
    match (of("ExecMainPID"), of("ExecMainCode"), of("ExecMainStatus")) {
        (Some(p), Some(0), _) if p == pid => Ending::NotYet,
        (Some(p), Some(1), Some(0)) if p == pid => Ending::Clean,
        _ => Ending::Other,
    }
}

/// Whether the app server `pid`, which systemd ran and which is gone, ended as
/// after a stop message. Waits for systemd, some seconds at most.
pub fn stopped_by_message(pid: u32) -> bool {
    for _ in 0..20 {
        let args = ["--user", "show", "-p", "ExecMainPID,ExecMainCode,ExecMainStatus", SYSTEMD_UNIT];
        let Some(show) = crate::system::run_capped("systemctl", &args, 5) else { return false };
        match ending(&show, pid) {
            Ending::NotYet => std::thread::sleep(std::time::Duration::from_millis(100)),
            e => {
                crate::dbg_log(&format!("daemon: how the app server ended: {}", show.split_whitespace().collect::<Vec<_>>().join(" ")));
                return e == Ending::Clean;
            }
        }
    }
    false
}

/// Look at what is installed and running.
fn measure(backend: Backend) -> io::Result<Facts> {
    let on_disk = |path: Option<PathBuf>| if path.is_some_and(|p| p.exists()) { Installed::Yes } else { Installed::No };
    let unit = |name: &str| match systemd_unit_path(name) {
        Some(p) if p.exists() => {
            // `systemctl enable` makes this link; without it nothing starts the unit.
            let link = p.with_file_name("default.target.wants").join(name);
            if link.exists() { Installed::Yes } else { Installed::Disabled }
        }
        _ => Installed::No,
    };
    let (apphost, seats) = match backend {
        Backend::Launchd => (on_disk(launchd_plist_path(LAUNCHD_LABEL)), on_disk(launchd_plist_path(LAUNCHD_SEATS_LABEL))),
        Backend::Systemd => (unit(SYSTEMD_UNIT), unit(SYSTEMD_SEATS_UNIT)),
        Backend::Profile => profile_installed(&profile_path().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default()),
        Backend::Unsupported => (Installed::No, Installed::No),
    };
    Ok(Facts {
        exe: current_exe()?,
        user: user_name(),
        socket_dir: crate::protocol::socket_dir().display().to_string(),
        running: apphost_answers(),
        apphost,
        seats,
        linger: (backend == Backend::Systemd).then(measure_linger).flatten(),
        systemd_host: Path::new("/run/systemd/system").is_dir(),
    })
}

/// (app server, seats) as started by this profile text. Blocks written before
/// saved seats existed start only the app server.
fn profile_installed(text: &str) -> (Installed, Installed) {
    let mut block = text.lines().skip_while(|l| l.trim() != PROFILE_START).take_while(|l| l.trim() != PROFILE_END).peekable();
    if block.peek().is_none() {
        (Installed::No, Installed::No)
    } else if block.any(|l| l.contains(" start >")) {
        (Installed::Yes, Installed::Yes)
    } else {
        (Installed::Yes, Installed::No)
    }
}

/// Print what is installed, what runs and whether it starts at boot.
pub fn status() -> io::Result<()> {
    let backend = backend();
    println!("tuiui service:");
    for line in status_lines(backend, &measure(backend)?) {
        println!("  {line}");
    }
    for path in edited_files(&installed_files()) {
        println!("  edited, so updates leave it alone: {}; `tuiui service install` replaces it", path.display());
    }
    if backend == Backend::Systemd {
        for unit in [SYSTEMD_UNIT, SYSTEMD_SEATS_UNIT] {
            if systemd_unit_path(unit).is_some_and(|p| p.exists()) {
                // Non-zero for a stopped unit, which is no error here.
                let _ = Command::new("systemctl").stdin(Stdio::null()).args(["--user", "--no-pager", "status", unit]).status();
            }
        }
    }
    Ok(())
}

/// Take our block out of ~/.profile; a profile without one is not written.
fn remove_profile_block() -> io::Result<()> {
    let Some(path) = profile_path() else { return Ok(()) };
    match std::fs::read_to_string(&path) {
        Ok(text) if text.contains(PROFILE_START) => std::fs::write(&path, strip_profile_block(&text)),
        _ => Ok(()),
    }
}

/// Remove the guarded tuiui block from profile text (idempotent).
fn strip_profile_block(text: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in text.lines() {
        if line.trim() == PROFILE_START {
            skipping = true;
            continue;
        }
        if line.trim() == PROFILE_END {
            skipping = false;
            continue;
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

// ---- lingering, which a start at boot on systemd needs ----

/// The user is always named: without one logind takes the owner of the caller's
/// session, which under su can be someone else. `loginctl` never asks for a
/// password here: a refusal is reported with the command to run.
const LINGER_ON: [&str; 2] = ["--no-ask-password", "enable-linger"];
const LINGER_OFF: [&str; 2] = ["--no-ask-password", "disable-linger"];

/// Run one of the two commands above for `uid`.
fn linger_command(
    [flag, verb]: [&str; 2],
    uid: u32,
    run: &mut dyn FnMut(&[&str]) -> Result<(), String>,
) -> Result<(), String> {
    run(&[flag, verb, &uid.to_string()])
}

/// What `install` did about lingering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LingerOn {
    /// It was on, or could not be read: nothing was run.
    Left,
    /// Turned on, and recorded so that `uninstall` turns it off again.
    Recorded,
    /// Turned on, but the record could not be written.
    NotRecorded(String),
    /// Still off, with the reason if the command was refused.
    StillOff(Option<String>),
    /// The command ran, and lingering could not be read afterwards.
    Unmeasured(Option<String>),
}

/// What `uninstall` did about lingering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LingerOff {
    /// tuiui did not turn it on: nothing was run.
    Left,
    TurnedOff,
    /// Still recorded as ours.
    Failed(String),
    /// Turned off, but the record could not be removed.
    RecordKept(String),
}

impl LingerOn {
    /// What `install` prints, before the "starts at boot" line. `user` is named
    /// in the commands to run.
    pub fn lines(&self, user: &str) -> Vec<String> {
        const KEEPS: &str = "with lingering your user services keep running after you log out";
        const ONLY: &str = "`tuiui service uninstall` turns lingering off only if tuiui turned it on";
        match self {
            LingerOn::Left => Vec::new(),
            LingerOn::Recorded => vec![format!("turned lingering on: {KEEPS}."), format!("{ONLY}.")],
            LingerOn::NotRecorded(why) => vec![
                format!("turned lingering on: {KEEPS}."),
                format!(
                    "could not record that ({why}), so `tuiui service uninstall` will leave it on; \
`loginctl disable-linger {user}` turns it off"
                ),
            ],
            LingerOn::StillOff(Some(why)) => vec![format!("could not turn lingering on: {why}")],
            LingerOn::StillOff(None) => {
                vec![format!("`loginctl enable-linger {user}` reported success, but lingering still measures off.")]
            }
            LingerOn::Unmeasured(why) => vec![format!(
                "tried to turn lingering on{}; it could not be read afterwards, so `tuiui service uninstall` \
will leave it as it is.",
                why.as_ref().map(|w| format!(" ({w})")).unwrap_or_default()
            )],
        }
    }
}

impl LingerOff {
    /// What `uninstall` prints. `user` as for [`LingerOn::lines`].
    pub fn lines(&self, user: &str) -> Vec<String> {
        match self {
            LingerOff::Left => Vec::new(),
            LingerOff::TurnedOff => vec!["lingering turned off again (tuiui had turned it on).".to_string()],
            LingerOff::Failed(why) => {
                vec![format!("could not turn lingering off: {why}; to do it yourself: `loginctl disable-linger {user}`")]
            }
            LingerOff::RecordKept(why) => {
                vec![format!("lingering turned off, but its record could not be removed: {why}")]
            }
        }
    }
}

/// Remove the record; one that is not there is no error.
fn forget_linger(record: &Path) -> io::Result<()> {
    match std::fs::remove_file(record) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Turn lingering on for `uid` if it was measured off, and `record` that tuiui
/// did once a second measurement says on. `run` is `loginctl`.
pub fn turn_linger_on(
    uid: u32,
    before: Option<bool>,
    record: Option<&Path>,
    run: &mut dyn FnMut(&[&str]) -> Result<(), String>,
    measure: &mut dyn FnMut() -> Option<bool>,
) -> LingerOn {
    if before != Some(false) {
        return LingerOn::Left;
    }
    // Off now, so a record from an earlier install no longer says who turned it on.
    // Best effort: nothing here can do better than try.
    let _ = record.map(forget_linger);
    let refused = linger_command(LINGER_ON, uid, run).err();
    match measure() {
        Some(true) => {
            let written = record
                .ok_or_else(|| "no home directory".to_string())
                .and_then(|p| write_file(p, "").map_err(|e| format!("{}: {e}", p.display())));
            match written {
                Ok(()) => LingerOn::Recorded,
                Err(why) => LingerOn::NotRecorded(why),
            }
        }
        Some(false) => LingerOn::StillOff(refused),
        None => LingerOn::Unmeasured(refused),
    }
}

/// Turn lingering off for `uid` if `record` says that tuiui turned it on.
pub fn turn_linger_off(uid: u32, record: Option<&Path>, run: &mut dyn FnMut(&[&str]) -> Result<(), String>) -> LingerOff {
    let Some(record) = record.filter(|p| p.exists()) else { return LingerOff::Left };
    if let Err(why) = linger_command(LINGER_OFF, uid, run) {
        return LingerOff::Failed(why);
    }
    match forget_linger(record) {
        Ok(()) => LingerOff::TurnedOff,
        Err(e) => LingerOff::RecordKept(format!("{}: {e}", record.display())),
    }
}

/// Exists only while lingering is on because `service install` turned it on.
fn linger_record() -> Option<PathBuf> {
    crate::assistant::data_dir().map(|d| d.join("linger-enabled"))
}

fn loginctl(args: &[&str]) -> Result<(), String> {
    let command = format!("loginctl {}", args.join(" "));
    let done = crate::system::run_capped("loginctl", args, 10);
    let result = if done.is_some() { "ok" } else { "failed" };
    crate::dbg_log(&format!("service: `{command}` {result}"));
    done.map(drop).ok_or_else(|| format!("`{command}` failed or did not answer"))
}

/// The user that lingering is measured and set for.
fn linger_uid() -> u32 {
    unsafe { libc::getuid() }
}

/// Login name for the printed `loginctl` commands, or the uid.
fn user_name() -> String {
    std::env::var("USER").ok().filter(|u| !u.is_empty()).unwrap_or_else(|| linger_uid().to_string())
}

/// Whether lingering is on for this user; `None` when it could not be read.
fn measure_linger() -> Option<bool> {
    let uid = linger_uid().to_string();
    crate::system::run_capped("loginctl", &["show-user", &uid, "-p", "Linger"], 5).and_then(|out| parse_linger(&out))
}

// ---- an update brings the installed files up to date ----
//
// Files are recognised by writing them again with every template a release has
// used (see "Templates" above) and comparing the exact bytes.

/// Variables `service install` stored from v0.2.0 to v0.2.19.
const V02_ENV: [&str; 4] = ["PATH", "HOME", "SHELL", "LANG"];

/// The files `service install` writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    AppUnit,
    SeatsUnit,
    AppAgent,
    SeatsAgent,
    Profile,
}

/// An installed file (for `~/.profile`, our block) against this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// This build would write the same text for what the file stores.
    Current,
    /// An earlier release's text, untouched.
    Older,
    Edited,
}

/// What an installed file stores.
struct Stored {
    exe: String,
    env: Vec<(String, String)>,
    /// A unit clears the instance variables it does not set. False for one that
    /// came from v0.2, which never did: clearing `USER` and `XDG_RUNTIME_DIR`
    /// there would move the service to another socket directory.
    unset: bool,
}

fn render(kind: FileKind, s: &Stored) -> String {
    let unit = |text: String| {
        if s.unset {
            text
        } else {
            text.split_inclusive('\n').filter(|l| !l.starts_with("UnsetEnvironment=")).collect()
        }
    };
    match kind {
        FileKind::AppUnit => unit(systemd_unit(&s.exe, &s.env)),
        FileKind::SeatsUnit => unit(systemd_seats_unit(&s.exe, &s.env)),
        FileKind::AppAgent => launchd_plist(LAUNCHD_LABEL, &s.exe, &s.env),
        FileKind::SeatsAgent => launchd_seats_plist(LAUNCHD_SEATS_LABEL, &s.exe, &s.env),
        FileKind::Profile => profile_block(&s.exe),
    }
}

/// The reverse of [`unit_word`].
fn unit_unword(word: &str) -> String {
    let Some(quoted) = word.strip_prefix('"').and_then(|w| w.strip_suffix('"')) else {
        return word.replace("%%", "%");
    };
    let mut out = String::new();
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        out.extend(if c == '\\' { chars.next() } else { Some(c) });
    }
    out.replace("%%", "%")
}

/// Program path and environment of a unit whose words `decode` reads.
fn parse_unit(text: &str, arg: &str, decode: fn(&str) -> String) -> Stored {
    let mut s = Stored { exe: String::new(), env: Vec::new(), unset: true };
    for line in text.lines() {
        if let Some(cmd) = line.strip_prefix("ExecStart=") {
            s.exe = decode(cmd.strip_suffix(arg).unwrap_or(cmd));
        } else if let Some(pair) = line.strip_prefix("Environment=") {
            if let Some((k, v)) = decode(pair).split_once('=') {
                s.env.push((k.to_string(), v.to_string()));
            }
        }
    }
    s
}

/// The reverse of [`xml_escape`].
fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

fn parse_agent(text: &str) -> Stored {
    let exe = text
        .split_once("<array>\n    <string>")
        .and_then(|(_, rest)| rest.split_once("</string>"))
        .map(|(exe, _)| xml_unescape(exe))
        .unwrap_or_default();
    let mut env = Vec::new();
    let mut rest = text.split_once("<key>EnvironmentVariables</key>\n  <dict>\n").map_or("", |(_, r)| r);
    while let Some((k, tail)) = rest.strip_prefix("    <key>").and_then(|r| r.split_once("</key><string>")) {
        let Some((v, tail)) = tail.split_once("</string>\n") else { break };
        env.push((k.to_string(), xml_unescape(v)));
        rest = tail;
    }
    Stored { exe, env, unset: true }
}

/// Program path of the line in a profile block that runs it.
fn profile_exe<'a>(text: &'a str, before: &str, after: &str) -> Option<&'a str> {
    text.lines().find_map(|l| l.strip_prefix(before)?.strip_suffix(after))
}

/// Whether `env` holds only variables from `keys`, in the installer's order.
fn stored_by_installer<'a>(env: &[(String, String)], mut keys: impl Iterator<Item = &'a str>) -> bool {
    env.iter().all(|(k, _)| keys.any(|key| key == k))
}

/// The verdict on an installed file and, unless edited, what it stores.
fn read_installed(kind: FileKind, text: &str) -> (Verdict, Option<Stored>) {
    let now = match kind {
        FileKind::AppUnit => Some(parse_unit(text, " --apphost", unit_unword)),
        FileKind::SeatsUnit => Some(parse_unit(text, " start", unit_unword)),
        FileKind::AppAgent | FileKind::SeatsAgent => Some(parse_agent(text)),
        FileKind::Profile => profile_exe(text, "  ( trap '' HUP; '", "' start >/dev/null 2>&1 </dev/null & )")
            .map(|exe| Stored { exe: exe.replace("'\\''", "'"), env: Vec::new(), unset: true }),
    };
    if let Some(mut s) = now {
        if stored_by_installer(&s.env, V02_ENV.into_iter().chain(INSTANCE_ENV)) {
            let unit = matches!(kind, FileKind::AppUnit | FileKind::SeatsUnit);
            // The second look is for a unit refreshed from v0.2 by an earlier start.
            let carried = unit && !s.env.iter().any(|(k, _)| INSTANCE_ENV.contains(&k.as_str()));
            for unset in [true, false] {
                if !unset && !carried {
                    break;
                }
                s.unset = unset;
                let today = render(kind, &s);
                if today == text {
                    return (Verdict::Current, Some(s));
                }
                if unit && v03_unit(&today) == text {
                    return (Verdict::Older, Some(s));
                }
            }
        }
    }
    let older = match kind {
        FileKind::AppUnit => {
            let mut s = parse_unit(text, " --apphost", str::to_string);
            s.unset = false;
            let same = stored_by_installer(&s.env, V02_ENV.into_iter()) && v02_systemd_unit(&s.exe, &s.env) == text;
            same.then_some(s)
        }
        FileKind::Profile => profile_exe(text, "  ( ", " --apphost >/dev/null 2>&1 & )").and_then(|exe| {
            let (_, rest) = text.split_once("[ ! -S \"")?;
            let (sock, _) = rest.split_once("\" ]; then\n")?;
            (v02_profile_block(exe, sock) == text).then(|| Stored { exe: exe.to_string(), env: Vec::new(), unset: true })
        }),
        _ => None,
    };
    match older {
        Some(s) => (Verdict::Older, Some(s)),
        None => (Verdict::Edited, None),
    }
}

/// How an installed file's text compares with what releases have written.
pub fn verdict(kind: FileKind, text: &str) -> Verdict {
    read_installed(kind, text).0
}

/// Where installed files are looked for; `None` is not looked at.
pub struct Files {
    pub systemd_dir: Option<PathBuf>,
    pub agents_dir: Option<PathBuf>,
    pub profile: Option<PathBuf>,
}

/// What a refresh did with one file. A current file gets no outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Updated,
    Created,
    LeftEdited,
    /// It runs another binary than this one.
    LeftOtherBinary,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub path: PathBuf,
    pub action: Action,
}

impl Outcome {
    fn new(path: &Path, action: Action) -> Self {
        Outcome { path: path.to_path_buf(), action }
    }

    fn log_line(&self) -> String {
        let path = self.path.display();
        match &self.action {
            Action::Updated => format!("service: brought {path} up to date"),
            Action::Created => format!("service: created {path}"),
            Action::LeftEdited => format!("service: left {path} alone, it was edited or is a symlink"),
            Action::LeftOtherBinary => format!("service: left {path} alone, it runs another binary than this one"),
            Action::Failed(why) => format!("service: could not bring {path} up to date: {why}"),
        }
    }
}

/// An installed file that may be rewritten, or why not.
type Found = Result<(Verdict, Stored, Vec<u8>), Action>;

/// Read one unit or LaunchAgent; `None` when there is none.
fn inspect(kind: FileKind, path: &Path) -> Option<Found> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => return Some(Err(Action::Failed(e.to_string()))),
    };
    if !meta.is_file() {
        return Some(Err(Action::LeftEdited));
    }
    Some(match std::fs::read(path) {
        Ok(bytes) => judge(kind, &bytes).map(|(v, s)| (v, s, bytes)),
        Err(e) => Err(Action::Failed(e.to_string())),
    })
}

fn judge(kind: FileKind, bytes: &[u8]) -> Result<(Verdict, Stored), Action> {
    match std::str::from_utf8(bytes).map(|text| read_installed(kind, text)) {
        Ok((v, Some(s))) => Ok((v, s)),
        _ => Err(Action::LeftEdited),
    }
}

/// Our block in the bytes of a profile: `None` without one, `Some(None)` when
/// there are two or one has no end.
fn block_span(bytes: &[u8]) -> Option<Option<std::ops::Range<usize>>> {
    let (mut at, mut starts, mut begin, mut end) = (0, 0, 0, None);
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        if line.trim_ascii() == PROFILE_START.as_bytes() {
            starts += 1;
            begin = at;
        } else if line.trim_ascii() == PROFILE_END.as_bytes() && starts == 1 && end.is_none() {
            end = Some(at + line.len());
        }
        at += line.len();
    }
    (starts > 0).then(|| end.filter(|_| starts == 1).map(|end| begin..end))
}

/// A profile that may be rewritten: its bytes, where our block is and what the
/// block stores.
struct Block {
    bytes: Vec<u8>,
    span: std::ops::Range<usize>,
    verdict: Verdict,
    stored: Stored,
}

/// Read our block of the profile; `None` when there is none.
fn inspect_profile(path: &Path) -> Option<Result<Block, Action>> {
    let link = match std::fs::symlink_metadata(path) {
        Ok(m) => m.file_type().is_symlink(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => return Some(Err(Action::Failed(e.to_string()))),
    };
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        // A link to nothing: there is an entry, and it is not ours to write.
        Err(e) if link && e.kind() == io::ErrorKind::NotFound => return Some(Err(Action::LeftEdited)),
        Err(e) => return Some(Err(Action::Failed(e.to_string()))),
    };
    let span = block_span(&bytes)?;
    let Some(span) = span.filter(|_| !link) else { return Some(Err(Action::LeftEdited)) };
    Some(judge(FileKind::Profile, &bytes[span.clone()]).map(|(verdict, stored)| Block { bytes, span, verdict, stored }))
}

fn same_binary(stored: &str, running: &Path) -> bool {
    matches!((std::fs::canonicalize(stored), std::fs::canonicalize(running)), (Ok(a), Ok(b)) if a == b)
}

/// Replace `path` in one step: a temp file next to it, then a rename. An
/// existing file keeps its mode.
///
/// `expected` is what `path` held when it was judged, `None` for a file we
/// create. If it holds something else by now, nothing is written. This narrows
/// the window for losing a change saved meanwhile, it does not close it: a save
/// between the second read and the rename is still lost.
fn write_atomic(path: &Path, bytes: &[u8], expected: Option<&[u8]>) -> io::Result<()> {
    use std::io::Write;
    let tmp = path.with_file_name(format!(".tuiui-refresh-{}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let written = (|| {
        if let Ok(meta) = std::fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        let now = match std::fs::read(path) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if now.as_deref() != expected {
            return Err(io::Error::other("it changed meanwhile"));
        }
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn written(path: &Path, bytes: &[u8], expected: Option<&[u8]>, action: Action) -> Outcome {
    match write_atomic(path, bytes, expected) {
        Ok(()) => Outcome::new(path, action),
        Err(e) => Outcome::new(path, Action::Failed(e.to_string())),
    }
}

/// The app server's file and the seats' file of one supervisor. Returns whether
/// the seats' file was created.
fn refresh_pair(
    (app_kind, app): (FileKind, PathBuf),
    (seats_kind, seats): (FileKind, PathBuf),
    running: &Path,
    out: &mut Vec<Outcome>,
) -> bool {
    // Without the app server's file nothing is installed.
    let Some(found) = inspect(app_kind, &app) else { return false };
    let stored = match found {
        Ok((_, s, _)) if !same_binary(&s.exe, running) => {
            out.push(Outcome::new(&app, Action::LeftOtherBinary));
            return false;
        }
        Ok((Verdict::Older, s, read)) => {
            let done = written(&app, render(app_kind, &s).as_bytes(), Some(&read), Action::Updated);
            let ok = done.action == Action::Updated;
            out.push(done);
            if !ok {
                return false;
            }
            Some(s)
        }
        Ok((_, s, _)) => Some(s),
        Err(why) => {
            out.push(Outcome::new(&app, why));
            None
        }
    };
    match (inspect(seats_kind, &seats), stored) {
        (None, Some(s)) => {
            let done = written(&seats, render(seats_kind, &s).as_bytes(), None, Action::Created);
            let ok = done.action == Action::Created;
            out.push(done);
            return ok;
        }
        (Some(Err(why)), _) => out.push(Outcome::new(&seats, why)),
        (Some(Ok((_, s, _))), _) if !same_binary(&s.exe, running) => {
            out.push(Outcome::new(&seats, Action::LeftOtherBinary));
        }
        (Some(Ok((Verdict::Older, s, read))), _) => {
            out.push(written(&seats, render(seats_kind, &s).as_bytes(), Some(&read), Action::Updated));
        }
        _ => {}
    }
    false
}

fn refresh_profile(path: &Path, running: &Path, out: &mut Vec<Outcome>) {
    let Some(found) = inspect_profile(path) else { return };
    match found {
        Ok(b) if !same_binary(&b.stored.exe, running) => out.push(Outcome::new(path, Action::LeftOtherBinary)),
        Ok(mut b) if b.verdict == Verdict::Older => {
            let read = b.bytes.clone();
            b.bytes.splice(b.span, render(FileKind::Profile, &b.stored).into_bytes());
            out.push(written(path, &b.bytes, Some(&read), Action::Updated));
        }
        Ok(_) => {}
        Err(why) => out.push(Outcome::new(path, why)),
    }
}

/// Bring the installed files up to what this build writes, keeping the program
/// path and environment they store, and only if they run `running`. Nothing is
/// started. `run` is `systemctl --user` and says whether it succeeded.
pub fn refresh(files: &Files, running: &Path, run: &mut dyn FnMut(&[&str]) -> bool) -> Vec<Outcome> {
    let mut out = Vec::new();
    if let Some(dir) = &files.systemd_dir {
        let seats = dir.join(SYSTEMD_SEATS_UNIT);
        let created = refresh_pair(
            (FileKind::AppUnit, dir.join(SYSTEMD_UNIT)),
            (FileKind::SeatsUnit, seats.clone()),
            running,
            &mut out,
        );
        if out.iter().any(|o| matches!(o.action, Action::Updated | Action::Created)) {
            // Enabled first: it needs no reload, and a daemon that ends while the
            // reload is tried again would leave the unit as if the user had
            // disabled it.
            let enabled = dir.join("default.target.wants").join(SYSTEMD_UNIT).exists();
            if created && enabled && !run(&["enable", SYSTEMD_SEATS_UNIT]) {
                // Left in place it would read as disabled by the user for good.
                let _ = std::fs::remove_file(&seats);
                out.retain(|o| o.path != seats);
                out.push(Outcome::new(&seats, Action::Failed("could not enable it, so it was removed".into())));
            }
            // The files are right now, so no later start would ask again.
            if !(0..3).any(|_| run(&["daemon-reload"])) {
                out.push(Outcome::new(dir, Action::Failed("`systemctl --user daemon-reload` failed 3 times".into())));
            }
        }
    }
    if let Some(dir) = &files.agents_dir {
        let plist = |label: &str| dir.join(format!("{label}.plist"));
        refresh_pair(
            (FileKind::AppAgent, plist(LAUNCHD_LABEL)),
            (FileKind::SeatsAgent, plist(LAUNCHD_SEATS_LABEL)),
            running,
            &mut out,
        );
    }
    if let Some(path) = &files.profile {
        refresh_profile(path, running, &mut out);
    }
    out
}

/// The installed files that updates leave alone because they were edited.
pub fn edited_files(files: &Files) -> Vec<PathBuf> {
    let mut all = Vec::new();
    if let Some(dir) = &files.systemd_dir {
        all.push((FileKind::AppUnit, dir.join(SYSTEMD_UNIT)));
        all.push((FileKind::SeatsUnit, dir.join(SYSTEMD_SEATS_UNIT)));
    }
    if let Some(dir) = &files.agents_dir {
        all.push((FileKind::AppAgent, dir.join(format!("{LAUNCHD_LABEL}.plist"))));
        all.push((FileKind::SeatsAgent, dir.join(format!("{LAUNCHD_SEATS_LABEL}.plist"))));
    }
    let mut edited: Vec<PathBuf> = all
        .into_iter()
        .filter(|(kind, path)| matches!(inspect(*kind, path), Some(Err(Action::LeftEdited))))
        .map(|(_, path)| path)
        .collect();
    edited.extend(files.profile.clone().filter(|p| matches!(inspect_profile(p), Some(Err(Action::LeftEdited)))));
    edited
}

/// Where this platform's installed files are.
fn installed_files() -> Files {
    let linux = cfg!(target_os = "linux");
    let mac = cfg!(target_os = "macos");
    Files {
        systemd_dir: dirs::config_dir().filter(|_| linux).map(|c| c.join("systemd/user")),
        agents_dir: dirs::home_dir().filter(|_| mac).map(|h| h.join("Library/LaunchAgents")),
        profile: profile_path().filter(|_| linux),
    }
}

/// [`refresh`] for this machine. Runs at daemon startup, off the render loop,
/// for the default instance only.
pub fn refresh_installed() {
    let Ok(running) = std::env::current_exe() else { return };
    let mut files = installed_files();
    // A unit that cannot be enabled or reloaded is better left for a later start.
    if files.systemd_dir.as_ref().is_some_and(|d| d.join(SYSTEMD_UNIT).exists())
        && crate::system::run_capped("systemctl", &["--user", "show", "--property=Version"], 5).is_none()
    {
        crate::dbg_log("service: `systemctl --user` does not answer, the units are not checked");
        files.systemd_dir = None;
    }
    let mut systemctl = |args: &[&str]| {
        let full: Vec<&str> = std::iter::once("--user").chain(args.iter().copied()).collect();
        let ok = crate::system::run_capped("systemctl", &full, 30).is_some();
        let result = if ok { "ok" } else { "failed" };
        crate::dbg_log(&format!("service: `systemctl {}` {result}", full.join(" ")));
        ok
    };
    for outcome in refresh(&files, &running, &mut systemctl) {
        crate::dbg_log(&outcome.log_line());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn env() -> Vec<(String, String)> {
        vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("HOME".into(), "/home/x".into()),
        ]
    }

    #[test]
    fn launchd_plist_has_apphost_keepalive_and_env() {
        let p = launchd_plist(LAUNCHD_LABEL, "/usr/local/bin/tuiui", &env());
        assert!(p.contains("<string>--apphost</string>"));
        assert!(p.contains(LAUNCHD_LABEL));
        assert!(p.contains("<key>RunAtLoad</key><true/>"));
        assert!(p.contains("<key>SuccessfulExit</key><false/>"));
        assert!(p.contains("<key>PATH</key><string>/usr/bin:/bin</string>"));
    }

    #[test]
    fn systemd_unit_has_execstart_restart_and_env() {
        let u = systemd_unit("/usr/local/bin/tuiui", &env());
        assert!(u.contains("ExecStart=/usr/local/bin/tuiui --apphost"));
        assert!(u.contains("Restart=on-failure"));
        assert!(u.contains("Environment=PATH=/usr/bin:/bin"));
        assert!(u.contains("WantedBy=default.target"));
    }

    #[test]
    fn profile_block_is_guarded_and_runs_start() {
        let b = profile_block("/usr/local/bin/tuiui");
        assert!(b.starts_with(PROFILE_START));
        assert!(b.trim_end().ends_with(PROFILE_END));
        assert!(b.contains("( trap '' HUP; '/usr/local/bin/tuiui' start >/dev/null 2>&1 </dev/null & )"), "{b}");
        assert!(!b.contains("--apphost"), "`start` brings the app server up itself: {b}");
    }

    #[test]
    fn seats_unit_runs_start_once_and_leaves_the_daemon_alone() {
        let u = systemd_seats_unit("/usr/local/bin/tuiui", &env());
        let has = |line: &str| assert!(u.lines().any(|l| l == line), "no line {line:?} in:\n{u}");
        has("ExecStart=/usr/local/bin/tuiui start");
        has("Type=oneshot");
        has("RemainAfterExit=yes");
        has("KillMode=process");
        has("TimeoutStartSec=infinity");
        has("Wants=tuiui-apphost.service");
        // Without default.target here the units form an ordering cycle, and
        // systemd drops a start job at boot.
        has("After=default.target tuiui-apphost.service");
        has("Environment=PATH=/usr/bin:/bin");
        has("WantedBy=default.target");
        // Exit 1 also means "no daemon": it must show as a failed unit.
        assert!(!u.contains("SuccessExitStatus"));
    }

    #[test]
    fn seats_agent_runs_start_once_per_login() {
        let p = launchd_seats_plist(LAUNCHD_SEATS_LABEL, "/usr/local/bin/tuiui", &env());
        assert!(p.contains("<string>/usr/local/bin/tuiui</string>\n    <string>start</string>"), "{p}");
        assert!(p.contains("<key>Label</key><string>co.uk.janlabs.tuiui-seats</string>"));
        assert!(p.contains("<key>RunAtLoad</key><true/>"));
        assert!(p.contains("<key>AbandonProcessGroup</key><true/>"));
        assert!(!p.contains("KeepAlive"), "it would run again and again: {p}");
        assert!(p.contains("<key>PATH</key><string>/usr/bin:/bin</string>"));
    }

    #[test]
    fn units_see_the_same_instance_as_the_shell() {
        let mut env = env();
        env.push(("XDG_RUNTIME_DIR".into(), "/run/x".into()));
        for u in [systemd_unit("/x/tuiui", &env), systemd_seats_unit("/x/tuiui", &env)] {
            assert!(u.contains("\nEnvironment=XDG_RUNTIME_DIR=/run/x\n"), "{u}");
            assert!(!u.contains("UnsetEnvironment=XDG_RUNTIME_DIR"), "{u}");
            assert!(u.contains("\nUnsetEnvironment=XDG_CONFIG_HOME\n"), "{u}");
        }
    }

    #[test]
    fn unit_values_are_quoted_when_they_need_it() {
        let env = vec![("PATH".to_string(), "/mnt/c/Program Files:/100%".to_string())];
        let u = systemd_seats_unit("/opt/my apps/tuiui", &env);
        assert!(u.contains("\nEnvironment=\"PATH=/mnt/c/Program Files:/100%%\"\n"), "{u}");
        assert!(u.contains("\nExecStart=\"/opt/my apps/tuiui\" start\n"), "{u}");
    }

    /// systemd replaces `$` in the arguments only: a doubled one in the program
    /// path is looked up as two.
    #[test]
    fn a_dollar_in_the_program_path_stays_single() {
        for u in [systemd_unit("/x/tools$/tuiui", &env()), systemd_seats_unit("/x/tools$/tuiui", &env())] {
            assert!(u.contains("\nExecStart=/x/tools$/tuiui "), "{u}");
        }
    }

    /// The seats unit stays active after its job is done, so `start` would not
    /// open the seats again after a `tuiui kill`.
    #[test]
    fn installing_again_runs_the_seats_job_again() {
        assert!(SYSTEMD_INSTALL.contains(&["restart", "--no-block", SYSTEMD_SEATS_UNIT].as_slice()));
        // The app server must not be restarted: its apps keep running.
        assert!(SYSTEMD_INSTALL.contains(&["enable", "--now", SYSTEMD_UNIT].as_slice()));
        assert!(!SYSTEMD_INSTALL.iter().any(|c| c.contains(&"restart") && c.contains(&SYSTEMD_UNIT)));
    }

    /// Load an agent with a fake `launchctl`; returns the result and the calls.
    fn load(bootstrap: bool, load: bool) -> (io::Result<()>, Vec<String>) {
        let mut calls = Vec::new();
        let res = load_agent("gui/1", "/x/a.plist", &mut |args| {
            calls.push(args.join(" "));
            Ok(if args[0] == "bootstrap" { bootstrap } else { load })
        });
        (res, calls)
    }

    #[test]
    fn an_agent_that_does_not_load_is_an_error() {
        let (res, calls) = load(true, false);
        assert!(res.is_ok());
        assert_eq!(calls, ["bootstrap gui/1 /x/a.plist"]);
        let (res, calls) = load(false, true);
        assert!(res.is_ok());
        assert_eq!(calls, ["bootstrap gui/1 /x/a.plist", "load -w /x/a.plist"]);
        let e = load(false, false).0.unwrap_err().to_string();
        assert!(e.contains("launchctl bootstrap gui/1 /x/a.plist") && e.contains("launchctl load -w /x/a.plist"), "{e}");
    }

    #[test]
    fn the_daemon_ends_only_with_its_app_server() {
        let ended = |answers: &[bool]| {
            let mut answers = answers.iter().copied();
            let mut ended = false;
            end_stale_daemon(3, || answers.next().unwrap_or(true), || ended = true);
            ended
        };
        assert!(ended(&[false]), "a daemon without an app server can open nothing");
        assert!(ended(&[true, true, false]), "the app server may take a moment to go");
        // Not the service's app server: its apps are live and need the daemon.
        assert!(!ended(&[true, true, true]));
    }

    fn facts(seats: Installed, linger: Option<bool>) -> Facts {
        Facts {
            exe: "/usr/local/bin/tuiui".into(),
            user: "someone".into(),
            socket_dir: "/run/x/tuiui".into(),
            running: true,
            apphost: Installed::Yes,
            seats,
            linger,
            systemd_host: false,
        }
    }

    #[test]
    fn status_says_whether_it_starts_at_boot() {
        let boot = |linger| status_lines(Backend::Systemd, &facts(Installed::Yes, linger)).pop().unwrap_or_default();
        assert_eq!(boot(Some(true)), "starts at boot: yes (lingering is on)");
        let off = boot(Some(false));
        assert!(off.starts_with("starts at boot: no,"), "{off}");
        assert!(off.contains("`loginctl enable-linger someone`"), "{off}");
        let unknown = boot(None);
        assert!(unknown.starts_with("starts at boot: unknown,"), "{unknown}");
        let mac = boot_line(Backend::Launchd, &facts(Installed::Yes, None));
        assert!(mac.starts_with("starts at boot: no, at login"), "{mac}");
    }

    #[test]
    fn status_lists_what_was_measured() {
        let lines = status_lines(Backend::Systemd, &facts(Installed::No, Some(true)));
        assert!(lines.contains(&"app server installed: yes".to_string()), "{lines:?}");
        assert!(lines.contains(&"seats at start installed: no".to_string()), "{lines:?}");
        assert!(lines.contains(&"running: yes (/run/x/tuiui)".to_string()), "{lines:?}");
        // Installed by an older version: lingering alone does not bring seats back.
        let boot = lines.last().cloned().unwrap_or_default();
        assert!(boot.starts_with("starts at boot: no, only the app server"), "{boot}");
        let disabled = boot_line(Backend::Systemd, &facts(Installed::Disabled, Some(true)));
        assert!(disabled.starts_with("starts at boot: no, tuiui-seats.service is disabled"), "{disabled}");
    }

    #[test]
    fn without_systemd_the_container_command_is_named() {
        let l = boot_line(Backend::Profile, &facts(Installed::Yes, None));
        assert!(l.starts_with("starts at boot: no, at login"), "{l}");
        assert!(l.ends_with("as someone: '/usr/local/bin/tuiui' start"), "{l}");
    }

    #[test]
    fn systemd_that_does_not_answer_here_is_not_called_missing() {
        let line = |seats| boot_line(Backend::Profile, &Facts { systemd_host: true, apphost: seats, ..facts(seats, None) });
        let l = line(Installed::Yes);
        // Units from an earlier install may still start it at boot.
        assert!(l.starts_with("starts at boot: unknown,"), "{l}");
        assert!(l.contains("~/.profile runs `tuiui start` when you log in"), "{l}");
        assert!(l.contains("`systemctl --user` does not answer in this shell"), "{l}");
        assert!(l.contains("log in as someone"), "{l}");
        assert!(!l.contains("no user systemd"), "{l}");
        // Units may be installed that this shell cannot ask about.
        let l = line(Installed::No);
        assert!(l.starts_with("starts at boot: unknown,"), "{l}");
    }

    #[test]
    fn linger_is_read_not_guessed() {
        assert_eq!(parse_linger("Linger=yes\n"), Some(true));
        assert_eq!(parse_linger("Linger=no\n"), Some(false));
        assert_eq!(parse_linger(""), None);
        assert_eq!(parse_linger("Linger=\n"), None);
    }

    #[test]
    fn profile_text_shows_what_it_starts() {
        assert_eq!(profile_installed("export A=1\n"), (Installed::No, Installed::No));
        assert_eq!(profile_installed(&profile_block("/x/tuiui")), (Installed::Yes, Installed::Yes));
        let old = format!("{PROFILE_START}\n( /x/tuiui --apphost >/dev/null 2>&1 & )\n{PROFILE_END}\n");
        assert_eq!(profile_installed(&old), (Installed::Yes, Installed::No));
        assert_eq!(strip_profile_block(&old), "");
    }

    #[test]
    fn a_file_that_changed_since_it_was_read_is_not_replaced() {
        let dir = std::env::temp_dir().join(format!("tuiui-write-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".profile");
        let changed = |expected: Option<&[u8]>| {
            let e = write_atomic(&path, b"ours", expected).expect_err("it changed meanwhile");
            assert_eq!(e.to_string(), "it changed meanwhile");
        };
        // A file we create: it must still be absent.
        write_atomic(&path, b"read", None).unwrap();
        changed(None);
        // A file we rewrite: it must still hold what was read.
        std::fs::write(&path, "saved by the user").unwrap();
        changed(Some(b"read"));
        assert_eq!(std::fs::read(&path).unwrap(), b"saved by the user");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temp file is left");
        write_atomic(&path, b"ours", Some(b"saved by the user")).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"ours");
        // Removed meanwhile: it is not brought back.
        std::fs::remove_file(&path).unwrap();
        changed(Some(b"ours"));
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn strip_profile_block_is_idempotent() {
        let base = "export FOO=1\n";
        let with = format!("{base}{}", profile_block("/x/tuiui"));
        assert_eq!(strip_profile_block(&with), base);
        assert_eq!(strip_profile_block(base), base); // no-op when absent
    }

    #[test]
    fn a_stop_message_is_told_from_every_other_end() {
        let show = |pid: u32, code: u32, status: u32| format!("ExecMainPID={pid}\nExecMainCode={code}\nExecMainStatus={status}\n");
        assert_eq!(ending(&show(7, 1, 0), 7), Ending::Clean);
        assert_eq!(ending(&show(7, 0, 0), 7), Ending::NotYet);
        for (why, other) in [
            ("systemctl stop", show(7, 2, 15)),
            ("out of memory", show(7, 2, 9)),
            ("a crash", show(7, 1, 101)),
            ("another process", show(8, 1, 0)),
            ("started again", show(8, 0, 0)),
            ("reset", show(0, 0, 0)),
            ("no answer", String::new()),
        ] {
            assert_eq!(ending(&other, 7), Ending::Other, "{why}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_service_is_told_from_an_app_server_started_by_hand() {
        let base = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/";
        assert!(in_unit(&format!("{base}tuiui-apphost.service\n"), SYSTEMD_UNIT));
        assert!(in_unit(&format!("{base}tuiui-apphost.service/sub\n"), SYSTEMD_UNIT));
        for other in ["tuiui-seats.service", "my-tuiui-apphost.service", "session-3.scope"] {
            assert!(!in_unit(&format!("{base}{other}\n"), SYSTEMD_UNIT), "{other}");
        }
    }
}
