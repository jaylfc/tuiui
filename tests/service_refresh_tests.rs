//! An update brings the installed service files up to date: verdicts per file,
//! and the whole refresh on files in a temp folder with a recording runner.

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use tuiui::service::{
    edited_files, launchd_plist, launchd_seats_plist, profile_block, refresh, systemd_seats_unit, systemd_unit,
    verdict, Action, FileKind, Files, Outcome, Verdict,
};

const APP: &str = "tuiui-apphost.service";
const SEATS: &str = "tuiui-seats.service";
const APP_AGENT: &str = "co.uk.janlabs.tuiui-apphost.plist";
const SEATS_AGENT: &str = "co.uk.janlabs.tuiui-seats.plist";
const APP_LABEL: &str = "co.uk.janlabs.tuiui-apphost";
const SEATS_LABEL: &str = "co.uk.janlabs.tuiui-seats";

/// A folder of its own for one test, with a fake binary in it.
struct Dir {
    root: PathBuf,
    exe: PathBuf,
}

impl Dir {
    fn new(name: &str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("refresh-{name}-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let exe = root.join("tuiui");
        fs::write(&exe, "").unwrap();
        Dir { root, exe }
    }
    fn exe(&self) -> &str {
        self.exe.to_str().unwrap()
    }
    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap()
    }
    fn write(&self, name: &str, text: &str) {
        fs::write(self.path(name), text).unwrap();
    }
    /// What `systemctl enable` leaves behind.
    fn enable(&self, unit: &str) {
        fs::create_dir_all(self.path("default.target.wants")).unwrap();
        symlink(self.path(unit), self.path("default.target.wants").join(unit)).unwrap();
    }
    fn units(&self) -> Files {
        Files { systemd_dir: Some(self.root.clone()), agents_dir: None, profile: None }
    }
    fn agents(&self) -> Files {
        Files { systemd_dir: None, agents_dir: Some(self.root.clone()), profile: None }
    }
    fn profile(&self) -> Files {
        Files { systemd_dir: None, agents_dir: None, profile: Some(self.path(".profile")) }
    }
    /// Refresh with a runner that records, and answers `ok`.
    fn run(&self, files: &Files, ok: bool) -> (Vec<Outcome>, Vec<String>) {
        let mut calls = Vec::new();
        let out = refresh(files, &self.exe, &mut |args| {
            calls.push(args.join(" "));
            ok
        });
        for c in &calls {
            assert!(!c.contains("start") && !c.contains("--now"), "nothing is started: {c}");
        }
        (out, calls)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn plain_env() -> Vec<(String, String)> {
    env(&[("PATH", "/usr/bin:/bin"), ("HOME", "/h"), ("SHELL", "/bin/sh"), ("LANG", "C.UTF-8")])
}

const AWKWARD: &str = "/a b:/c \"d\" 'e':$HOME:100%:x&y<z>";

/// The unit `service install` wrote from v0.2.0 to v0.2.19.
fn v02_unit(exe: &str, env: &[(String, String)]) -> String {
    let lines: String = env.iter().map(|(k, v)| format!("Environment={k}={v}\n")).collect();
    format!(
        "[Unit]\nDescription=tuiui apphost (keeps your terminal apps alive)\nAfter=default.target\n\n\
[Service]\nType=simple\nExecStart={exe} --apphost\nRestart=on-failure\nRestartSec=2\n{lines}\n\
[Install]\nWantedBy=default.target\n"
    )
}

/// What an earlier build wrote for a unit of today: 0.3.0 to 0.3.3 left
/// `OOMPolicy=` to systemd, which stops the whole unit.
fn v03(unit: String) -> String {
    let old = unit.replace("OOMPolicy=continue\n", "");
    assert_ne!(old, unit, "the unit of today sets OOMPolicy");
    old
}

/// The LaunchAgent `service install` wrote from v0.2.0 to v0.2.19.
fn v02_plist(exe: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n  \
<key>Label</key><string>co.uk.janlabs.tuiui-apphost</string>\n  \
<key>ProgramArguments</key>\n  <array>\n    <string>{exe}</string>\n    <string>--apphost</string>\n  </array>\n  \
<key>RunAtLoad</key><true/>\n  \
<key>KeepAlive</key>\n  <dict><key>SuccessfulExit</key><false/></dict>\n  \
<key>ProcessType</key><string>Background</string>\n  \
<key>EnvironmentVariables</key>\n  <dict>\n    <key>PATH</key><string>/usr/bin:/bin</string>\n  </dict>\n\
</dict>\n</plist>\n"
    )
}

/// The ~/.profile block `service install` wrote from v0.2.0 to v0.2.19.
fn v02_block(exe: &str) -> String {
    format!(
        "# >>> tuiui apphost >>>\n\
# Auto-start the tuiui apphost in the background (no systemd available).\n\
if command -v {exe} >/dev/null 2>&1 && [ ! -S \"/run/user/1/tuiui-x/apphost.sock\" ]; then\n  \
( {exe} --apphost >/dev/null 2>&1 & )\nfi\n\
# <<< tuiui apphost <<<\n"
    )
}

/// A current unit without the `UnsetEnvironment=` lines: what an older install
/// becomes, so that it keeps what the service manager gives it.
fn carried(unit: String) -> String {
    unit.split_inclusive('\n').filter(|l| !l.starts_with("UnsetEnvironment=")).collect()
}

fn actions(out: &[Outcome]) -> Vec<(String, Action)> {
    out.iter()
        .map(|o| (o.path.file_name().unwrap().to_string_lossy().into_owned(), o.action.clone()))
        .collect()
}

fn acted(name: &str, action: Action) -> (String, Action) {
    (name.to_string(), action)
}

#[test]
fn what_this_build_writes_is_current_whatever_the_values() {
    let exe = "/opt/my \"apps\" & 100% $x 'y'/tuiui";
    let e = env(&[("PATH", AWKWARD), ("HOME", "/h"), ("USER", "u"), ("XDG_CONFIG_HOME", "/c\\d")]);
    for (kind, text) in [
        (FileKind::AppUnit, systemd_unit(exe, &e)),
        (FileKind::SeatsUnit, systemd_seats_unit(exe, &e)),
        (FileKind::AppAgent, launchd_plist(APP_LABEL, exe, &e)),
        (FileKind::SeatsAgent, launchd_seats_plist(SEATS_LABEL, exe, &e)),
        (FileKind::Profile, profile_block(exe)),
    ] {
        assert_eq!(verdict(kind, &text), Verdict::Current, "{kind:?}:\n{text}");
    }
}

#[test]
fn older_templates_are_recognised() {
    let awkward = env(&[("PATH", AWKWARD), ("HOME", "/h")]);
    assert_eq!(verdict(FileKind::AppUnit, &v02_unit("/x/tuiui", &awkward)), Verdict::Older);
    assert_eq!(verdict(FileKind::Profile, &v02_block("/x/tuiui")), Verdict::Older);
    assert_eq!(verdict(FileKind::AppUnit, &v02_unit("/x/tuiui", &plain_env())), Verdict::Older);
    // Where the text did not change, an old file is simply current.
    assert_eq!(verdict(FileKind::AppAgent, &v02_plist("/x/tuiui")), Verdict::Current);
}

#[test]
fn anything_else_is_edited() {
    let unit = systemd_unit("/x/tuiui", &plain_env());
    for text in [
        unit.replace("RestartSec=2", "RestartSec=5"),
        unit.replace("\n[Install]", "Nice=5\n\n[Install]"),
        unit.replace("Environment=HOME=/h\n", "Environment=HOME=/h\nEnvironment=FOO=1\n"),
        unit.replace("UnsetEnvironment=TMPDIR\n", ""),
        format!("{unit}# mine\n"),
        "garbage".to_string(),
        String::new(),
    ] {
        assert_eq!(verdict(FileKind::AppUnit, &text), Verdict::Edited, "{text}");
    }
    // The control: without an edit it is not.
    assert_eq!(verdict(FileKind::AppUnit, &unit), Verdict::Current);
}

#[test]
fn an_old_unit_is_rewritten_with_its_own_values_and_gets_a_seats_unit() {
    let d = Dir::new("older-unit");
    let e = env(&[("PATH", AWKWARD), ("HOME", "/h")]);
    d.write(APP, &v02_unit(d.exe(), &e));
    fs::set_permissions(d.path(APP), fs::Permissions::from_mode(0o600)).unwrap();
    d.enable(APP);
    let (out, calls) = d.run(&d.units(), true);
    assert_eq!(actions(&out), [acted(APP, Action::Updated), acted(SEATS, Action::Created)]);
    assert_eq!(calls, [format!("enable {SEATS}"), "daemon-reload".to_string()]);
    // The old unit did not clear USER or XDG_RUNTIME_DIR, so neither may these:
    // without them tuiui would use another socket folder.
    assert_eq!(d.read(APP), carried(systemd_unit(d.exe(), &e)));
    assert_eq!(d.read(SEATS), carried(systemd_seats_unit(d.exe(), &e)));
    assert_eq!(fs::metadata(d.path(APP)).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(fs::read_dir(&d.root).unwrap().all(|f| !f.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
    // The next start finds all of it current.
    d.enable(SEATS);
    let (out, calls) = d.run(&d.units(), true);
    assert!(out.is_empty() && calls.is_empty(), "{out:?} {calls:?}");
}

#[test]
fn a_current_unit_without_a_seats_unit_gets_one() {
    // The second form is what an install from v0.2 becomes.
    for form in [|unit: String| unit, carried] {
        let d = Dir::new("seats-missing");
        let e = plain_env();
        d.write(APP, &form(systemd_unit(d.exe(), &e)));
        let before = d.read(APP);
        d.enable(APP);
        let (out, calls) = d.run(&d.units(), true);
        assert_eq!(actions(&out), [acted(SEATS, Action::Created)]);
        assert_eq!(calls, [format!("enable {SEATS}"), "daemon-reload".to_string()]);
        assert_eq!(d.read(APP), before);
        assert_eq!(d.read(SEATS), form(systemd_seats_unit(d.exe(), &e)));
    }
}

/// One program that runs out of memory must not end every window, so units of
/// 0.3.0 to 0.3.3 are brought up to date, whether v0.2 wrote them first or not.
/// Nothing is enabled or started: the reload alone gives a running app server
/// the new policy.
#[test]
fn both_units_of_0_3_are_brought_up_to_date() {
    for from_v02 in [false, true] {
        let d = Dir::new(if from_v02 { "v03-carried" } else { "v03" });
        let mut e = env(&[("PATH", AWKWARD), ("HOME", "/h")]);
        if !from_v02 {
            e.push(("USER".into(), "me".into()));
        }
        let form = |unit: String| if from_v02 { carried(unit) } else { unit };
        let (app, seats) = (form(systemd_unit(d.exe(), &e)), form(systemd_seats_unit(d.exe(), &e)));
        for (kind, now) in [(FileKind::AppUnit, &app), (FileKind::SeatsUnit, &seats)] {
            assert!(now.contains("\nOOMPolicy=continue\n"), "{now}");
            assert_eq!(verdict(kind, &v03(now.clone())), Verdict::Older);
            assert_eq!(verdict(kind, now), Verdict::Current);
        }
        d.write(APP, &v03(app.clone()));
        d.write(SEATS, &v03(seats.clone()));
        d.enable(APP);
        assert!(edited_files(&d.units()).is_empty());
        let (out, calls) = d.run(&d.units(), true);
        assert_eq!(actions(&out), [acted(APP, Action::Updated), acted(SEATS, Action::Updated)]);
        assert_eq!(calls, ["daemon-reload"]);
        assert_eq!((d.read(APP), d.read(SEATS)), (app, seats));
    }
}

#[test]
fn a_disabled_app_server_gets_a_seats_unit_that_is_not_enabled() {
    let d = Dir::new("app-disabled");
    d.write(APP, &v02_unit(d.exe(), &plain_env()));
    let (out, calls) = d.run(&d.units(), true);
    assert_eq!(actions(&out), [acted(APP, Action::Updated), acted(SEATS, Action::Created)]);
    assert_eq!(calls, ["daemon-reload"]);
}

#[test]
fn a_disabled_seats_unit_stays_disabled() {
    let d = Dir::new("seats-disabled");
    let e = env(&[("PATH", "/a b")]);
    d.write(APP, &v02_unit(d.exe(), &e));
    d.write(SEATS, &carried(systemd_seats_unit(d.exe(), &e)));
    d.enable(APP);
    let (out, calls) = d.run(&d.units(), true);
    assert_eq!(actions(&out), [acted(APP, Action::Updated)]);
    assert_eq!(calls, ["daemon-reload"]);
}

#[test]
fn a_seats_unit_that_cannot_be_enabled_is_taken_away_again() {
    let d = Dir::new("enable-fails");
    d.write(APP, &systemd_unit(d.exe(), &plain_env()));
    d.enable(APP);
    let (out, calls) = d.run(&d.units(), false);
    assert_eq!(calls, [format!("enable {SEATS}").as_str(), "daemon-reload", "daemon-reload", "daemon-reload"]);
    assert!(matches!(out.as_slice(), [a, b] if [a, b].iter().all(|o| matches!(o.action, Action::Failed(_)))), "{out:?}");
    assert!(!d.path(SEATS).exists(), "so the next start tries again");
}

#[test]
fn an_edited_apphost_file_is_left_alone_and_gets_no_seats_file() {
    let d = Dir::new("edited");
    let text = format!("{}Nice=5\n", systemd_unit(d.exe(), &plain_env()));
    d.write(APP, &text);
    d.enable(APP);
    let (out, calls) = d.run(&d.units(), true);
    assert_eq!(actions(&out), [acted(APP, Action::LeftEdited)]);
    assert!(calls.is_empty());
    assert_eq!(d.read(APP), text);
    assert!(!d.path(SEATS).exists());
    assert_eq!(edited_files(&d.units()), [d.path(APP)]);
}

#[test]
fn a_symlink_counts_as_edited() {
    let d = Dir::new("symlink");
    d.write("real", &v02_unit(d.exe(), &env(&[("PATH", "/a b")])));
    symlink(d.path("real"), d.path(APP)).unwrap();
    let before = d.read("real");
    let (out, _) = d.run(&d.units(), true);
    assert_eq!(actions(&out), [acted(APP, Action::LeftEdited)]);
    assert_eq!(d.read("real"), before);
    assert!(fs::symlink_metadata(d.path(APP)).unwrap().file_type().is_symlink());
    assert_eq!(edited_files(&d.units()), [d.path(APP)]);
}

#[test]
fn another_binary_never_rewrites_the_service() {
    let d = Dir::new("mismatch");
    let text = v02_unit("/somewhere/else/tuiui", &env(&[("PATH", "/a b")]));
    d.write(APP, &text);
    d.write(".profile", &v02_block("/somewhere/else/tuiui"));
    let files = Files { profile: Some(d.path(".profile")), ..d.units() };
    let (out, calls) = d.run(&files, true);
    assert_eq!(actions(&out), [acted(APP, Action::LeftOtherBinary), acted(".profile", Action::LeftOtherBinary)]);
    assert!(calls.is_empty());
    assert_eq!(d.read(APP), text);
    assert!(!d.path(SEATS).exists());
    assert_eq!(d.read(".profile"), v02_block("/somewhere/else/tuiui"));
    assert!(edited_files(&files).is_empty(), "not edited, only not ours");
}

#[test]
fn a_link_to_the_running_binary_is_the_running_binary() {
    let d = Dir::new("canonical");
    symlink(&d.exe, d.path("link")).unwrap();
    let link = d.path("link");
    d.write(APP, &systemd_unit(link.to_str().unwrap(), &plain_env()));
    let (out, _) = d.run(&d.units(), true);
    assert_eq!(actions(&out), [acted(SEATS, Action::Created)]);
    assert!(d.read(SEATS).contains(&format!("ExecStart={} start\n", link.display())), "the stored path is kept");
}

#[test]
fn nothing_installed_means_nothing_written() {
    let d = Dir::new("nothing");
    d.write(".profile", "export A=1\n");
    let files = Files {
        systemd_dir: Some(d.path("units")),
        agents_dir: Some(d.path("agents")),
        profile: Some(d.path(".profile")),
    };
    let (out, calls) = d.run(&files, true);
    assert!(out.is_empty() && calls.is_empty(), "{out:?} {calls:?}");
    assert!(!d.path("units").exists() && !d.path("agents").exists());
    assert_eq!(d.read(".profile"), "export A=1\n");
    // A seats file alone is not an installation either.
    d.write(SEATS, &systemd_seats_unit(d.exe(), &plain_env()));
    let (out, calls) = d.run(&d.units(), true);
    assert!(out.is_empty() && calls.is_empty() && !d.path(APP).exists(), "{out:?}");
    // The control: with the apphost file there is something to do.
    fs::remove_file(d.path(SEATS)).unwrap();
    d.write(APP, &systemd_unit(d.exe(), &plain_env()));
    assert_eq!(actions(&d.run(&d.units(), true).0), [acted(SEATS, Action::Created)]);
}

#[test]
fn launchd_files_are_only_written() {
    let d = Dir::new("launchd");
    d.write(APP_AGENT, &v02_plist(d.exe()));
    let (out, calls) = d.run(&d.agents(), true);
    assert_eq!(actions(&out), [acted(SEATS_AGENT, Action::Created)]);
    assert!(calls.is_empty());
    let e = env(&[("PATH", "/usr/bin:/bin")]);
    assert_eq!(d.read(SEATS_AGENT), launchd_seats_plist(SEATS_LABEL, d.exe(), &e));
    assert!(d.run(&d.agents(), true).0.is_empty());
}

#[test]
fn only_our_block_of_the_profile_is_replaced() {
    let d = Dir::new("profile");
    let around = |block: &str| {
        let mut b = b"# latin-1 \xe9\r\nexport A=1\r\n".to_vec();
        b.extend_from_slice(block.as_bytes());
        b.extend_from_slice(b"export B=2"); // no final newline
        b
    };
    fs::write(d.path(".profile"), around(&v02_block(d.exe()))).unwrap();
    fs::set_permissions(d.path(".profile"), fs::Permissions::from_mode(0o640)).unwrap();
    let (out, calls) = d.run(&d.profile(), true);
    assert_eq!(actions(&out), [acted(".profile", Action::Updated)]);
    assert!(calls.is_empty());
    assert_eq!(fs::read(d.path(".profile")).unwrap(), around(&profile_block(d.exe())));
    assert_eq!(fs::metadata(d.path(".profile")).unwrap().permissions().mode() & 0o777, 0o640);
    assert!(d.run(&d.profile(), true).0.is_empty());
}

#[test]
fn an_edited_or_broken_profile_block_is_left_alone() {
    let d = Dir::new("profile-edited");
    let block = v02_block(d.exe());
    for text in [
        block.replace("--apphost >", "--apphost 2>"),
        block.replace("# <<< tuiui apphost <<<\n", ""),
        format!("{block}{block}"),
    ] {
        d.write(".profile", &text);
        let (out, _) = d.run(&d.profile(), true);
        assert_eq!(actions(&out), [acted(".profile", Action::LeftEdited)], "{text}");
        assert_eq!(d.read(".profile"), text);
        assert_eq!(edited_files(&d.profile()), [d.path(".profile")]);
    }
}

#[test]
fn a_profile_that_links_to_nothing_is_named() {
    let d = Dir::new("profile-dangling");
    // No entry at all, and a link to a profile without our block: not ours.
    assert!(d.run(&d.profile(), true).0.is_empty());
    assert!(edited_files(&d.profile()).is_empty());
    d.write("real", "export A=1\n");
    symlink(d.path("real"), d.path(".profile")).unwrap();
    assert!(d.run(&d.profile(), true).0.is_empty());
    assert!(edited_files(&d.profile()).is_empty());
    // The target is gone.
    fs::remove_file(d.path("real")).unwrap();
    let (out, _) = d.run(&d.profile(), true);
    assert_eq!(actions(&out), [acted(".profile", Action::LeftEdited)]);
    assert_eq!(edited_files(&d.profile()), [d.path(".profile")]);
    assert!(!d.path("real").exists());
}
