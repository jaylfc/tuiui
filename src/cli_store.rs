//! `tuiui store list` and `tuiui store install <id>`: the store for other
//! programs. What can be installed, and how, is in `tuiui::installs`; how it is
//! run in `tuiui::installrun`.

use crate::put_line;
use serde_json::{json, Value};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tuiui::installrun::{self, Event, Stopped, Work};
use tuiui::installs::{self, Found, Install};

const USAGE: &str = "usage: tuiui store list [--json] [--category NAME] [--allow-root]
       tuiui store install <id> [--json] [--allow-root]";

/// How long an unread event may wait before the caller counts as gone.
const UNREAD: Duration = Duration::from_secs(30);

fn usage(why: &str) -> ! {
    eprintln!("tuiui store: {why}\n{USAGE}");
    std::process::exit(2);
}

/// Keep only whole paths on our own `$PATH`: what we start looks there too (npm
/// is a script that asks for `node`), and the current folder must not decide.
fn whole_paths_only() {
    let path = std::env::var_os("PATH").unwrap_or_default();
    match std::env::join_paths(std::env::split_paths(&path).filter(|d| d.is_absolute())) {
        Ok(p) if !p.is_empty() => std::env::set_var("PATH", p),
        // An empty one would mean the current folder again.
        _ => std::env::remove_var("PATH"),
    }
}

pub fn run(args: &[String]) -> std::io::Result<()> {
    whole_paths_only();
    let (cmd, rest) = args.split_first().map_or(("", args), |(c, r)| (c.as_str(), r));
    let (mut as_json, mut allow_root, mut category, mut id) = (false, false, None, None);
    let mut rest = rest.iter();
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--json" => as_json = true,
            "--allow-root" => allow_root = true,
            "--category" if cmd == "list" => match rest.next() {
                Some(c) => category = Some(c.as_str()),
                None => usage("--category needs a name"),
            },
            a if a.starts_with('-') => usage(&format!("unknown flag {a}")),
            a if cmd == "install" && id.is_none() => id = Some(a),
            a => usage(&format!("unexpected '{a}'")),
        }
    }
    match (cmd, id) {
        ("list", _) => list(as_json, category, allow_root),
        ("install", Some(id)) => install(id, as_json, allow_root),
        ("install", None) => usage("install needs an id (see: tuiui store list)"),
        ("", _) => usage("what to do?"),
        (other, _) => usage(&format!("unknown command '{other}'")),
    }
}

/// The version a proven program names. Only a proven one is ever run, and none
/// as root where an install is refused too. The first start after an install can
/// take seconds.
fn version(path: &std::path::Path, allow_root: bool) -> Option<String> {
    if installrun::is_root() && !allow_root {
        return None;
    }
    let out = tuiui::system::run_capped(path.to_str()?, &["--version"], 10)?;
    out.split_whitespace()
        .map(installrun::plain)
        .map(|w| w.trim_start_matches('v').trim_end_matches([',', ')', '.']).to_string())
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()) && w.contains('.') && w.len() <= 40)
}

/// Why an install would be refused, before anything runs or is downloaded: the
/// error's code and text. `list` and `install` both ask here.
fn refused(app: &Install, dirs: &[PathBuf], allow_root: bool) -> Option<(&'static str, String)> {
    if installrun::is_root() && !allow_root {
        return Some(("root", "running as root, and the vendor's installer would too: use a normal user, or --allow-root".into()));
    }
    let Some(home) = installs::home() else {
        return Some(("not_installable", "HOME is not set to a whole path".into()));
    };
    if let Some(other) = app.in_the_way(&home) {
        return Some(("other_program", format!("{} is another program, and the installer may replace it", other.display())));
    }
    installrun::why_not(app, dirs).map(|why| ("not_installable", why))
}

fn row(app: &Install, dirs: &[PathBuf], allow_root: bool) -> Value {
    let (installed, path) = match app.find() {
        Found::No => (json!(false), None),
        Found::Unproven(p) => (Value::Null, Some(p)),
        Found::Proven(p) => (json!(true), Some(p)),
    };
    let version = path.as_ref().filter(|_| installed == json!(true)).and_then(|p| version(p, allow_root));
    let why_not = refused(app, dirs, allow_root).map(|(_, text)| text);
    json!({
        "id": app.id,
        "name": app.name,
        "program": app.programs[0],
        "category": tuiui::catalog::category_for(&app.name),
        "installed": installed,
        "path": path.map(|p| p.to_string_lossy().into_owned()),
        "version": version,
        "installable": why_not.is_none(),
        "why_not": why_not,
    })
}

fn list(as_json: bool, category: Option<&str>, allow_root: bool) -> std::io::Result<()> {
    let dirs = installs::search_dirs();
    let wanted = |a: &&Install| {
        let of = tuiui::catalog::category_for(&a.name);
        category.is_none_or(|c| of.is_some_and(|of| of.eq_ignore_ascii_case(c)))
    };
    // Each program takes its time to name its version: ask them all at once.
    let rows: Vec<Value> = std::thread::scope(|s| {
        let asked: Vec<_> = installs::all().iter().filter(wanted).map(|a| s.spawn(|| row(a, &dirs, allow_root))).collect();
        asked.into_iter().filter_map(|t| t.join().ok()).collect()
    });
    if as_json {
        return put_line(&json!({"schema": 1, "os": tuiui::catalog::current_os(), "apps": rows}).to_string());
    }
    for r in &rows {
        let state = match (&r["installed"], r["version"].as_str(), r["why_not"].as_str()) {
            (Value::Bool(true), v, _) => format!("installed {}", v.unwrap_or("")),
            (Value::Null, ..) => format!("another program of this name: {}", r["path"].as_str().unwrap_or("")),
            (_, _, Some(why)) => why.to_string(),
            _ => "not installed".into(),
        };
        let word = |k: &str| r[k].as_str().unwrap_or("").to_string();
        put_line(format!("{:<16} {:<16} {state}", word("id"), word("name")).trim_end())?;
    }
    Ok(())
}

/// Set by a signal that asks us to end.
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// Whether standard output takes more, waiting up to [`UNREAD`]. `false`: the
/// reader is gone, does not read, or we were asked to end.
fn ready() -> bool {
    let end = Instant::now() + UNREAD;
    while !STOP.load(Ordering::Relaxed) && Instant::now() < end {
        let mut p = libc::pollfd { fd: std::io::stdout().as_raw_fd(), events: libc::POLLOUT, revents: 0 };
        // SAFETY: one valid pollfd, for the time of the call.
        let n = unsafe { libc::poll(&mut p, 1, 200) };
        if n > 0 {
            return p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0;
        }
    }
    false
}

/// Say one thing, as JSON or in words. `false` if nobody hears it.
fn say(as_json: bool, event: &Value) -> bool {
    let line = match event["event"].as_str() {
        _ if as_json => event.to_string(),
        Some("start") => format!("Runs: {}", event["command"].as_str().unwrap_or("")),
        Some("output") => event["text"].as_str().unwrap_or("").to_string(),
        Some("end") => match event["error"]["text"].as_str() {
            Some(e) => format!("Not installed: {e}"),
            None => format!("Installed: {}", event["path"].as_str().unwrap_or("")),
        },
        _ => return ready(),
    };
    ready() && {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{line}").and_then(|()| out.flush()).is_ok()
    }
}

/// How an install ended: `installed` or `already` with the program's place, or
/// an error's code and text.
type Ended = Result<(&'static str, PathBuf), (&'static str, String)>;

fn install(id: &str, as_json: bool, allow_root: bool) -> std::io::Result<()> {
    for sig in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the handler only stores to an atomic.
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
    let ended = try_install(id, as_json, allow_root);
    let (result, path, error) = match &ended {
        Ok((result, path)) => (*result, Some(path), None),
        Err((code, text)) => ("failed", None, Some(json!({"code": code, "text": text}))),
    };
    // Refused as root: leave nothing of root's in a home folder, also no log.
    if !matches!(ended, Err(("root", _))) {
        tuiui::dbg_log(&format!("store install {id}: {result} {}", error.as_ref().unwrap_or(&Value::Null)));
    }
    say(as_json, &json!({
        "event": "end",
        "id": id,
        "result": result,
        "path": path.map(|p| p.to_string_lossy()),
        "version": path.and_then(|p| version(p, allow_root)),
        "error": error,
    }));
    if ended.is_err() {
        std::process::exit(1);
    }
    Ok(())
}

fn try_install(id: &str, as_json: bool, allow_root: bool) -> Ended {
    let failed = |e: std::io::Error| ("command_failed", e.to_string());
    let app = installs::by_id(id).ok_or_else(|| ("unknown_id", format!("'{id}' is not in the list")))?;
    if let Found::Proven(path) = app.find() {
        return Ok(("already", path));
    }
    let dirs = installs::search_dirs();
    if let Some(why) = refused(app, &dirs, allow_root) {
        return Err(why);
    }
    let home = installs::home().ok_or(("not_installable", "HOME is not set".to_string()))?;
    let state = tuiui::assistant::data_dir().ok_or(("not_installable", "no home folder".to_string()))?;
    std::fs::create_dir_all(&state).map_err(failed)?;
    // Held until this process ends.
    let lock = std::fs::File::options().create(true).truncate(false).write(true).open(state.join("store-install.lock")).map_err(failed)?;
    if lock.try_lock().is_err() {
        return Err(("busy", "another install is running".into()));
    }
    // Without this folder Grok's installer links into /usr/local/bin where it
    // may, over what is there.
    std::fs::create_dir_all(home.join(".local/bin")).map_err(failed)?;
    let work = Work::new().map_err(failed)?;
    let steps = installrun::steps(app, &dirs, &home, &work).map_err(|e| ("not_installable", e))?;
    let command = installrun::describe(&steps);
    tuiui::dbg_log(&format!("store install {id}: {command}"));
    let mut heard = say(as_json, &json!({"event": "start", "id": id, "command": command}));
    let ran = if !heard {
        Err(Stopped::Gone)
    } else {
        installrun::run(&steps, &dirs, &work, installrun::LIMIT, installrun::ALIVE_EVERY, &mut |e| {
            heard = say(as_json, &match e {
                Event::Output(text) => json!({"event": "output", "text": text}),
                Event::Alive => json!({"event": "alive"}),
            });
            heard
        })
    };
    match ran {
        Ok(()) => {}
        Err(Stopped::Timeout) => return Err(("timeout", format!("not done after {} minutes", installrun::LIMIT.as_secs() / 60))),
        Err(Stopped::Gone) => return Err(("command_failed", "ended, because the caller went away or asked for it".into())),
        // It was not there before, so this run has put it there.
        Err(Stopped::Failed(text)) => {
            return match app.find() {
                Found::Proven(path) if app.signs_in && version(&path, allow_root).is_some() => Ok(("installed", path)),
                _ => Err(("command_failed", text)),
            };
        }
    }
    let name = &app.programs[0];
    match app.find() {
        Found::Proven(path) => Ok(("installed", path)),
        Found::Unproven(path) => Err(("not_found_after", format!("the installer ended well, but {} does not look like {}", path.display(), app.name))),
        Found::No => Err(("not_found_after", format!("the installer ended well, but {name} is not where it should be"))),
    }
}
