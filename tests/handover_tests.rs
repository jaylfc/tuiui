//! Two moments a command used to miss: the change from one daemon to the next
//! during `tuiui reload`, and the one picture a quiet app sends a new viewer.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tuiui::apphost::proto::HostEvt;

const BIN: &str = env!("CARGO_BIN_EXE_tuiui");

fn private_dir(tag: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("ho{tag}{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["home", "tmp", "now", "next"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
        std::fs::set_permissions(dir.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

fn tuiui(dir: &Path, instance: &str, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--instance")
        .arg(dir.join(instance))
        .args(args)
        .env("HOME", dir.join("home"))
        .env("TMPDIR", dir.join("tmp"))
        .env_remove("TUIUI_DEBUG")
        .stdin(Stdio::null())
        .output()
        .expect("run tuiui")
}

/// Ends the daemons of `next` and `now`, also when the test fails.
struct Next(PathBuf);

impl Drop for Next {
    fn drop(&mut self) {
        for instance in ["next", "now"] {
            let _ = tuiui(&self.0, instance, &["kill"]);
        }
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// This process plays the daemon of `now`: attached, and `on_reload` decides
/// what follows. It stops answering when that returns false.
fn old_daemon(dir: &Path, on_reload: impl Fn() -> bool + Send + 'static) {
    let listener = UnixListener::bind(dir.join("now/daemon-ctl.sock")).unwrap();
    std::thread::spawn(move || {
        for s in listener.incoming().map_while(Result::ok) {
            let mut line = String::new();
            let mut r = BufReader::new(s);
            let _ = r.read_line(&mut line);
            if line.contains("AttachStatus") {
                let _ = r.get_mut().write_all(b"{\"attached\":true}\n");
            } else if line.contains("Reload") && !on_reload() {
                return;
            }
        }
    });
}

/// The next daemon can answer before `tuiui reload` looks again. Here there is
/// no gap at all: the socket of a running daemon takes the place of the old one.
#[test]
fn reload_sees_a_next_daemon_that_leaves_no_gap() {
    let dir = private_dir("r");
    let _next = Next(dir.clone());
    let o = tuiui(&dir, "next", &["start"]);
    assert!(o.status.success(), "start: {o:?}");
    let d = dir.clone();
    old_daemon(&dir, move || {
        // A link, so that the running daemon still finds its own path.
        std::fs::hard_link(d.join("next/daemon-ctl.sock"), d.join("now/link")).unwrap();
        std::fs::rename(d.join("now/link"), d.join("now/daemon-ctl.sock")).unwrap();
        true
    });
    let o = tuiui(&dir, "now", &["reload"]);
    assert!(o.status.success(), "reload: {o:?}");
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "tuiui: reloaded");
}

#[test]
fn reload_fails_when_the_old_daemon_stays() {
    let dir = private_dir("s");
    old_daemon(&dir, || true);
    let o = tuiui(&dir, "now", &["reload"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("did not exit for the reload"), "{o:?}");
}

#[test]
fn reload_fails_when_no_next_daemon_comes_up() {
    let dir = private_dir("n");
    // A daemon cannot listen here, so the one that `reload` starts ends at once.
    std::fs::create_dir_all(dir.join("now/daemon.sock/taken")).unwrap();
    let ctl = dir.join("now/daemon-ctl.sock");
    old_daemon(&dir, move || {
        std::fs::remove_file(&ctl).unwrap();
        false
    });
    let o = tuiui(&dir, "now", &["reload"]);
    let _ = tuiui(&dir, "now", &["kill"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("the daemon is down after the reload"), "{o:?}");
}

/// An app server sends the picture of an app that draws nothing more only once,
/// and that can be before it answers the viewer's question for the app's id.
#[test]
fn view_by_name_shows_an_app_that_draws_nothing_more() {
    let dir = private_dir("v");
    let listener = UnixListener::bind(dir.join("now/apphost.sock")).unwrap();
    std::thread::spawn(move || {
        for s in listener.incoming().map_while(Result::ok) {
            let mut grid = tuiui::buffer::CellBuffer::new(40, 5);
            let white = tuiui::cell::Rgba { r: 255, g: 255, b: 255, a: 255 };
            grid.write_str(0, 0, "quiet-app", white, tuiui::cell::Rgba::TRANSPARENT);
            let mut w = s.try_clone().unwrap();
            let _ = writeln!(w, "{}", serde_json::json!({"Roster": {"apps": [{"app": 1, "meta": []}], "proto": 10}}));
            for line in BufReader::new(s).lines().map_while(Result::ok) {
                if line.contains("ListApps") {
                    let picture = HostEvt::Frame {
                        app: 1, grid: grid.clone(), placements: vec![], images: vec![], alive: true,
                        mouse: Default::default(), bells: 0, clip: None, title: None,
                        cursor: None, bracketed_paste: false, scroll_offset: 0,
                    };
                    let _ = tuiui::apphost::proto::send(&mut w, &picture);
                    let app = serde_json::json!({"app": 1, "cmd": "quiet", "args": [], "pid": null, "cols": 40,
                        "rows": 5, "age_secs": 1, "alive": true});
                    let _ = writeln!(w, "{}", serde_json::json!({"AppList": {"apps": [app]}}));
                }
            }
        }
    });
    let args = [
        format!("HOME={}", dir.join("home").display()),
        format!("TMPDIR={}", dir.join("tmp").display()),
        BIN.to_string(),
        "--instance".to_string(),
        dir.join("now").display().to_string(),
        "view".to_string(),
        "quiet".to_string(),
    ];
    let mut view = tuiui::ptyhost::AppInstance::spawn("env", &args, 100, 30, None).expect("start the viewer");
    let screen = |v: &tuiui::ptyhost::AppInstance| {
        let g = v.snapshot();
        let row = |y| (0..g.width()).map(|x| g.get(x, y).map_or(' ', |c| c.ch)).collect::<String>().trim_end().to_string();
        (0..g.height()).map(row).collect::<Vec<_>>().join("\n")
    };
    let until = Instant::now() + Duration::from_secs(8);
    while !screen(&view).contains("quiet-app") && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    let shown = screen(&view);
    view.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(shown.contains("quiet-app"), "the viewer shows:\n{}", shown.trim());
}
