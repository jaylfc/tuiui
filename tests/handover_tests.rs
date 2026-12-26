//! Two moments a command used to miss: the change from one daemon to the next
//! during `tuiui reload`, and the one picture a quiet app sends a new viewer.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};
use tuiui::apphost::proto::{send, HostEvt, HostReq};
use tuiui::buffer::CellBuffer;
use tuiui::ptyhost::AppInstance;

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
            let _ = common::stop(&["kill"], |a| tuiui(&self.0, instance, a));
        }
        std::thread::sleep(Duration::from_millis(300));
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// This process plays the daemon of `now`: attached, and `on_reload` decides
/// what follows. It stops answering when that returns false. Gives what it hears.
fn old_daemon(dir: &Path, on_reload: impl Fn() -> bool + Send + 'static) -> Receiver<String> {
    let listener = UnixListener::bind(dir.join("now/daemon-ctl.sock")).unwrap();
    let (tx, heard) = channel();
    std::thread::spawn(move || {
        for s in listener.incoming().map_while(Result::ok) {
            let mut line = String::new();
            let mut r = BufReader::new(s);
            let _ = r.read_line(&mut line);
            let _ = tx.send(line.clone());
            if line.contains("AttachStatus") {
                let _ = r.get_mut().write_all(b"{\"attached\":true}\n");
            } else if line.contains("Reload") && !on_reload() {
                return;
            }
        }
    });
    heard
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
    let heard = old_daemon(&dir, || true);
    let o = tuiui(&dir, "now", &["reload"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("did not exit for the reload"), "{o:?}");
    // The daemon to wait for is the one that got the request. A question before
    // it could reach another one, when two reloads overlap.
    let first = heard.recv().unwrap();
    assert!(first.contains("Reload"), "asked first: {first}");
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
    let _ = common::stop(&["kill"], |a| tuiui(&dir, "now", a));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stderr).contains("the daemon is down after the reload"), "{o:?}");
}

fn picture(cols: i32, rows: i32) -> HostEvt {
    let mut grid = CellBuffer::new(cols, rows);
    let white = tuiui::cell::Rgba { r: 255, g: 255, b: 255, a: 255 };
    grid.write_str(0, 0, "quiet-app", white, tuiui::cell::Rgba::TRANSPARENT);
    HostEvt::Frame {
        app: 1, grid, placements: vec![], images: vec![], alive: true,
        mouse: Default::default(), bells: 0, clip: None, title: None,
        cursor: None, bracketed_paste: false, scroll_offset: 0, rows: None,
    }
}

/// This process plays an app server whose one app draws nothing more. It sends
/// the pictures of `sizes` before it answers the question for the app's id, and
/// one after each resize. Gives the sizes it is asked for.
fn quiet_app_server(dir: &Path, sizes: &'static [(i32, i32)]) -> Receiver<(i32, i32)> {
    let listener = UnixListener::bind(dir.join("now/apphost.sock")).unwrap();
    let (tx, asked) = channel();
    std::thread::spawn(move || {
        for s in listener.incoming().map_while(Result::ok) {
            let mut w = s.try_clone().unwrap();
            let _ = writeln!(w, "{}", serde_json::json!({"Roster": {"apps": [{"app": 1, "meta": []}], "proto": 10}}));
            for line in BufReader::new(s).lines().map_while(Result::ok) {
                match serde_json::from_str(&line) {
                    Ok(HostReq::ListApps) => {
                        for (cols, rows) in sizes {
                            let _ = send(&mut w, &picture(*cols, *rows));
                        }
                        let app = serde_json::json!({"app": 1, "cmd": "quiet", "args": [], "pid": null, "cols": 40,
                            "rows": 5, "age_secs": 1, "alive": true});
                        let _ = writeln!(w, "{}", serde_json::json!({"AppList": {"apps": [app]}}));
                    }
                    Ok(HostReq::Resize { cols, rows, .. }) => {
                        let _ = tx.send((cols, rows));
                        let _ = send(&mut w, &picture(cols, rows));
                    }
                    _ => {}
                }
            }
        }
    });
    asked
}

/// `tuiui view <args>` on a terminal of 100x30.
fn view(dir: &Path, args: &[&str]) -> AppInstance {
    let mut all = vec![
        format!("HOME={}", dir.join("home").display()),
        format!("TMPDIR={}", dir.join("tmp").display()),
        BIN.to_string(),
        "--instance".to_string(),
        dir.join("now").display().to_string(),
        "view".to_string(),
    ];
    all.extend(args.iter().map(|a| a.to_string()));
    AppInstance::spawn("env", &all, 100, 30, None, None, None).expect("start the viewer")
}

/// The viewer's screen once it shows the app, or after 8 s.
fn shown(v: &AppInstance) -> String {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        let g = v.snapshot();
        let row = |y| (0..g.width()).map(|x| g.get(x, y).map_or(' ', |c| c.ch)).collect::<String>().trim_end().to_string();
        let screen = (0..g.height()).map(row).collect::<Vec<_>>().join("\n");
        if screen.contains("quiet-app") || Instant::now() >= until {
            return screen;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// An app server sends the picture of an app that draws nothing more only once,
/// and that can be before it answers the viewer's question for the app's id.
#[test]
fn view_by_name_shows_an_app_that_draws_nothing_more() {
    let dir = private_dir("v");
    let _asked = quiet_app_server(&dir, &[(40, 5)]);
    let mut v = view(&dir, &["quiet"]);
    let screen = shown(&v);
    v.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(screen.contains("quiet-app"), "the viewer shows:\n{}", screen.trim());
}

/// Of the pictures that came during the question, the last one has the size to
/// put back.
#[test]
fn view_puts_back_the_size_the_app_had_last() {
    let dir = private_dir("w");
    let asked = quiet_app_server(&dir, &[(40, 5), (50, 6)]);
    let mut v = view(&dir, &["--resize", "quiet"]);
    let wait = Duration::from_secs(8);
    let first = asked.recv_timeout(wait);
    // The viewer must have the picture in its own size before it leaves.
    std::thread::sleep(Duration::from_millis(500));
    v.write_input(b"\x00q");
    let back = asked.recv_timeout(wait);
    v.kill();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!((first, back), (Ok((100, 30)), Ok((50, 6))));
}
