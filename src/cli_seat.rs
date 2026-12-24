//! `tuiui seat add|list|remove|start|stop`, and the part of `tuiui start` that
//! brings the saved seats up. The file and its rules are in `tuiui::seats`.

use crate::{bound, launch_app, put_line, query_app_list, send_and_drain, wait_apphost, Launched, STOP_WAIT};
use std::collections::HashSet;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use tuiui::apphost::AppListEntry;
use tuiui::stopask::Plan;
use tuiui::seats::{parse_add, Scope, Seat, Seats, Store, ADD_USAGE};

const USAGE: &str = tuiui::clihelp::SEAT_USAGE;

/// How long to wait for the app server before the first seat. At boot it can
/// take a while.
const HOST_WAIT: Duration = Duration::from_secs(30);

/// How long the installed service has to bring the app server back by itself.
const SERVICE_WAIT: Duration = Duration::from_secs(5);

/// A failed command: what to print and the exit code.
struct Failure(i32, String);

/// Everything but a usage error exits 1.
impl From<String> for Failure {
    fn from(e: String) -> Self {
        Failure(1, e)
    }
}

fn usage(e: String) -> Failure {
    Failure(2, e)
}

/// One seat, or all of this instance.
enum Which {
    One(String),
    All,
}

pub fn run(args: &[String]) -> std::io::Result<()> {
    let (cmd, rest) = match args.split_first() {
        Some((c, r)) => (c.as_str(), r),
        None => ("", args),
    };
    let done = match cmd {
        "add" => add(rest),
        "list" => list(rest),
        "remove" => remove(rest),
        "start" => which(rest).and_then(start),
        "stop" => stop(rest),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    match done {
        Ok(Some(out)) => put_line(&out),
        Ok(None) => Ok(()),
        Err(Failure(code, e)) => {
            eprintln!("tuiui seat {cmd}: {e}");
            std::process::exit(code);
        }
    }
}

type Outcome = Result<Option<String>, Failure>;

fn one_name(args: &[String]) -> Result<&str, Failure> {
    match args {
        [name] if !name.starts_with('-') => Ok(name),
        _ => Err(usage(format!("wants one seat name\n{USAGE}"))),
    }
}

fn which(args: &[String]) -> Result<Which, Failure> {
    match args {
        [a] if a == "--all" => Ok(Which::All),
        [a] if !a.starts_with('-') => Ok(Which::One(a.clone())),
        _ => Err(usage(format!("wants one seat name or --all\n{USAGE}"))),
    }
}

fn unknown(name: &str) -> Failure {
    Failure(1, format!("no saved seat named {name} (see `tuiui seat list`)"))
}

/// The running apps; none when no app server runs. Any other failure is an
/// error, because it would make a running seat look stopped.
fn running() -> Result<Vec<AppListEntry>, String> {
    let mut tries = 10;
    loop {
        match query_app_list() {
            Ok(l) => return Ok(l.apps),
            Err(e) if e.no_host() => return Ok(Vec::new()),
            // It was just ending: ask what is there now.
            Err(e) if e.ended() && tries > 0 => {
                tries -= 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(bare(e.to_string())),
        }
    }
}

/// Ids of the live apps launched under exactly `name`. Never a target lookup:
/// that also matches prefixes and window titles.
fn live_ids(apps: &[AppListEntry], name: &str) -> Vec<u64> {
    tuiui::pslist::app_targets(apps).into_iter().filter(|a| a.alive && a.launch_name == name).map(|a| a.id).collect()
}

/// An error line without the command it was written for.
fn bare(line: String) -> String {
    let line = line.strip_prefix("tuiui launch: ").or(line.strip_prefix("tuiui: ")).unwrap_or(&line);
    line.to_string()
}

/// Progress goes to stderr and may be lost: with nobody reading, the remaining
/// seats still have to start.
fn note(line: &str) {
    tuiui::dbg_log(&format!("seat: {line}"));
    let _ = writeln!(std::io::stderr(), "tuiui: {line}");
}

fn add(args: &[String]) -> Outcome {
    if args.is_empty() {
        return Err(usage(ADD_USAGE.into()));
    }
    let scope = Scope::current();
    let cur = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    let seat = parse_add(args, &cur, &scope).map_err(usage)?;
    let store = Store::open()?;
    let _lock = store.lock()?;
    let mut all = store.load()?;
    if all.find(&scope, &seat.name).is_some() {
        return Err(Failure(1, format!("there is already a seat named {}; remove it first", seat.name)));
    }
    let out = format!("saved seat {0} (`tuiui seat start {0}` opens it now, `tuiui start` brings it back)", seat.name);
    all.seats.push(seat);
    store.save(&all)?;
    Ok(Some(out))
}

/// What to say when this instance has no seats but the file does. The default
/// directory follows the environment, so the seats may just be in another one.
fn elsewhere(all: &Seats, scope: &Scope) -> Option<String> {
    let dirs: std::collections::BTreeSet<&str> = all.seats.iter().filter_map(|s| s.instance.as_deref()).collect();
    if dirs.is_empty() || all.seats.iter().any(|s| scope.owns(s)) {
        return None;
    }
    let dirs: Vec<&str> = dirs.into_iter().collect();
    Some(format!("no saved seats for {}; there are some for {}", scope.dir().display(), dirs.join(", ")))
}

fn list(args: &[String]) -> Outcome {
    let json = match args {
        [] => false,
        [a] if a == "--json" => true,
        _ => return Err(usage(format!("takes only --json\n{USAGE}"))),
    };
    let scope = Scope::current();
    let all = Store::open()?.load()?;
    let seats: Vec<&Seat> = all.seats.iter().filter(|s| scope.owns(s)).collect();
    let apps = if seats.is_empty() { Vec::new() } else { running()? };
    let up = |s: &Seat| !live_ids(&apps, &s.name).is_empty();
    // The daemon's restart watch (tsk-cednkh), so `seat list` can show whether a
    // seat is restarting (and when) or gave up (and how often). A missing or
    // unreadable watch file simply shows no watch state.
    let watch = tuiui::seatwatch::load(&tuiui::protocol::socket_dir());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if json {
        let rows: Vec<_> = seats
            .iter()
            .map(|s| {
                let w = watch.entry(&s.name);
                // A disabled seat is not coming back on its own, so it must
                // never show as restarting even if a restart is still pending
                // in the watch state (e.g. `seat stop` right after a crash).
                let restarting = s.enabled && w.is_some_and(|e| e.restart_at.is_some());
                let next = w.and_then(|e| e.restart_at).filter(|_| restarting);
                let failed = w.is_some_and(|e| e.watch.failed());
                let exits = w.map(|e| e.watch.exit_count()).unwrap_or(0);
                let mut row = serde_json::Map::new();
                row.insert("name".into(), serde_json::json!(s.name));
                row.insert("cwd".into(), serde_json::json!(s.cwd));
                row.insert("max".into(), serde_json::json!(s.max));
                row.insert("command".into(), serde_json::json!(s.command));
                row.insert("args".into(), serde_json::json!(s.args));
                row.insert("answers".into(), serde_json::json!(s.answers));
                row.insert("answer_timeout".into(), serde_json::json!(s.answer_secs()));
                row.insert("enabled".into(), serde_json::json!(s.enabled));
                row.insert("running".into(), serde_json::json!(up(s)));
                row.insert("restarting".into(), serde_json::json!(restarting));
                row.insert(
                    "restart_in".into(),
                    match next {
                        Some(t) => serde_json::json!(t.saturating_sub(now)),
                        None => serde_json::Value::Null,
                    },
                );
                row.insert("failed".into(), serde_json::json!(failed));
                row.insert("exits".into(), serde_json::json!(exits));
                serde_json::Value::Object(row)
            })
            .collect();
        return Ok(Some(serde_json::Value::from(rows).to_string()));
    }
    if seats.is_empty() {
        return Ok(Some(elsewhere(&all, &scope).unwrap_or_else(|| "(no saved seats)".into())));
    }
    let yn = |b: bool| if b { "yes" } else { "no" };
    let mut out = format!("{:<20} {:<7} {:<7} {:<14}  COMMAND", "NAME", "ENABLED", "RUNNING", "WATCH");
    for s in seats {
        let cmd = crate::format_cmdline(&s.command, &s.args);
        let w = watch.entry(&s.name);
        let watch_str = match w {
            // A disabled seat never shows as restarting (see the JSON path):
            // it is not coming back on its own.
            Some(e) if s.enabled && e.restart_at.is_some() => {
                let in_s = e.restart_at.unwrap().saturating_sub(now);
                format!("restarting in {}", short_age(in_s))
            }
            Some(e) if e.watch.failed() => format!("failed ({} exits)", e.watch.exit_count()),
            _ => "-".to_string(),
        };
        out.push_str(&format!(
            "\n{:<20} {:<7} {:<7} {:<14}  {cmd}  ({})",
            s.name,
            yn(s.enabled),
            yn(up(s)),
            watch_str,
            s.cwd
        ));
    }
    Ok(Some(out))
}

/// A short "in Ns / Nm / Nh" age for a restart that is still pending.
fn short_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

fn remove(args: &[String]) -> Outcome {
    let name = one_name(args)?;
    let scope = Scope::current();
    let store = Store::open()?;
    let _lock = store.lock()?;
    let mut all = store.load()?;
    if all.find(&scope, name).is_none() {
        return Err(unknown(name));
    }
    all.seats.retain(|s| !(scope.owns(s) && s.name == name));
    store.save(&all)?;
    // The seat is gone either way, so a host that does not answer is no error.
    let up = running().is_ok_and(|apps| !live_ids(&apps, name).is_empty());
    Ok(Some(if up {
        format!("removed seat {name}; its app keeps running (`tuiui kill-app {name}` ends it)")
    } else {
        format!("removed seat {name}")
    }))
}

/// The names `which` stands for in `all`.
fn names_of(which: &Which, all: &Seats, scope: &Scope) -> Result<Vec<String>, Failure> {
    match which {
        Which::One(n) if all.find(scope, n).is_none() => Err(unknown(n)),
        Which::One(n) => Ok(vec![n.clone()]),
        Which::All => Ok(all.seats.iter().filter(|s| scope.owns(s)).map(|s| s.name.clone()).collect()),
    }
}

fn stop(args: &[String]) -> Outcome {
    let taken = tuiui::stopask::take(args).map_err(usage)?;
    let which = which(&taken.rest)?;
    let scope = Scope::current();
    let store = Store::open()?;
    let asked = names_of(&which, &store.load()?, &scope)?;
    // Saved as stopped before anything is killed: a starter running at the
    // same time must not bring it straight back. Call with the lock held.
    let switch_off = || -> Result<Vec<String>, Failure> {
        let mut all = store.load()?;
        let names = names_of(&which, &all, &scope)?;
        // A seat added since was in no question.
        let names: Vec<String> = names.into_iter().filter(|n| asked.contains(n)).collect();
        let mut changed = false;
        for s in all.seats.iter_mut().filter(|s| scope.owns(s) && names.contains(&s.name)) {
            changed |= std::mem::replace(&mut s.enabled, false);
        }
        if changed {
            store.save(&all)?;
        }
        Ok(names)
    };
    let look = || crate::seats_plan(&taken.rest, |apps| asked.iter().flat_map(|n| live_ids(apps, n)).collect());
    if let Err(e) = look() {
        // Nothing ends here, but the seats must not open again later.
        let _lock = store.lock()?;
        let names = switch_off()?;
        return Err(Failure(1, format!("{e}\nNothing was stopped. Switched off, so that they do not open again: {}", names.join(", "))));
    }
    let (names, sessions) = loop {
        // Before anything is saved: a "no" leaves the seats as they are.
        let plan = crate::ask_stop(&taken, look).map_err(|e| Failure(1, e.to_string()))?;
        let _lock = store.lock()?;
        // The lock may have taken a while, and a seat may be another process
        // by now: ask about that one.
        let now = look().map_err(|e| Failure(1, e.to_string()))?;
        if now.as_ref().map(Plan::code) == plan.as_ref().map(Plan::code) {
            break (switch_off()?, plan.and_then(|p| p.sessions.ok()).unwrap_or_default());
        }
        tuiui::dbg_log("stop: what runs has changed since, nothing was stopped, asking again");
    };
    for s in &sessions {
        tuiui::dbg_log(&format!("seat: stopping {} (app {})", s.name, s.id));
        kill(s.id).map_err(|e| format!("could not reach the app server to end {}: {e}", s.name))?;
    }
    let left = crate::wait_gone(&sessions, STOP_WAIT);
    if !left.is_empty() {
        return Err(Failure(1, format!("still running after {}s: {}", STOP_WAIT.as_secs(), left.join(", "))));
    }
    if taken.json {
        return Ok(Some(serde_json::json!({ "stopped": true, "seats": names }).to_string()));
    }
    Ok(Some(match names.as_slice() {
        [] => "(no saved seats)".into(),
        names => format!("stopped {} (`tuiui seat start <name>` brings a seat back)", names.join(", ")),
    }))
}

fn kill(app: u64) -> std::io::Result<()> {
    let mut s = UnixStream::connect(tuiui::protocol::apphost_socket_path())?;
    bound(&s);
    let mut buf = serde_json::to_vec(&tuiui::apphost::proto::HostReq::Kill { app }).map_err(std::io::Error::other)?;
    buf.push(b'\n');
    send_and_drain(&mut s, &buf)
}

fn start(which: Which) -> Outcome {
    let store = Store::open()?;
    let ok = match which {
        Which::One(name) => return start_one(&store, &name),
        Which::All => start_enabled(&store, &store.load()?)?,
    };
    if !ok {
        std::process::exit(1);
    }
    Ok(None)
}

/// Start one seat by name and have `tuiui start` bring it back from now on.
fn start_one(store: &Store, name: &str) -> Outcome {
    let scope = Scope::current();
    {
        let _lock = store.lock()?;
        let mut all = store.load()?;
        let Some(s) = all.seats.iter_mut().find(|s| scope.owns(s) && s.name == name) else {
            return Err(unknown(name));
        };
        // Saved as enabled before anything is waited on, so `tuiui start`
        // brings it back even if this command is interrupted.
        let was = std::mem::replace(&mut s.enabled, true);
        if !was {
            store.save(&all)?;
        }
    }
    need_host()?;
    let _lock = store.lock()?;
    // The seat can be removed or stopped while `need_host` waits, so launch the
    // copy read under THIS lock, not the one from before the wait
    // (tsk-4v3kbc item 7). Gone: say so. Stopped meanwhile: say so, do not start.
    let all = store.load()?;
    let Some(seat) = all.seats.iter().find(|s| scope.owns(s) && s.name == name).cloned() else {
        return Err(unknown(name));
    };
    if !seat.enabled {
        return Ok(Some(format!("seat {name} was stopped while starting; not started")));
    }
    if !live_ids(&running()?, name).is_empty() {
        tuiui::atstart::opened(scope.dir(), name);
        return Ok(Some(format!("seat {name} is already running")));
    }
    let l = launch(&seat)?;
    tuiui::atstart::opened(scope.dir(), name);
    Ok(Some(format!("seat {name} started (app {})", l.app)))
}

/// Refuse when no daemon runs; wait for an app server that is still coming up.
pub fn need_host() -> Result<(), String> {
    if crate::attach_status().is_none() {
        return Err("no daemon running; `tuiui start` starts one and every enabled seat".into());
    }
    // The daemon waits for the installed service to bring a lost app server back.
    // One that was stopped on purpose comes back here, because somebody asks.
    let up = wait_apphost(Instant::now() + SERVICE_WAIT)
        || (tuiui::protocol::is_default_instance() && tuiui::service::ensure_started() && wait_apphost(Instant::now() + HOST_WAIT))
        || wait_apphost(Instant::now() + HOST_WAIT.saturating_sub(SERVICE_WAIT));
    if !up {
        return Err(format!("the app server did not answer within {}s", HOST_WAIT.as_secs()));
    }
    Ok(())
}

/// Launch `seat`. Call with the store's lock held and the seat seen not running.
fn launch(seat: &Seat) -> Result<Launched, String> {
    // The daemon would fall back to another directory without a word.
    if !std::path::Path::new(&seat.cwd).is_dir() {
        return Err(format!("{} is not an existing directory", seat.cwd));
    }
    launch_app(&seat.launch_args()?).map_err(bare)
}

/// For `tuiui start`: read the seats before anything is spawned, so a broken
/// file is reported and nothing starts.
pub fn load_or_exit() -> (Store, Seats) {
    let read = Store::open().and_then(|s| s.load().map(|all| (s, all)));
    read.unwrap_or_else(|e| {
        eprintln!("tuiui start: {e}");
        std::process::exit(1);
    })
}

/// Start every enabled seat of this instance that is not running, a pause apart.
/// Returns whether all of them came up; a seat that fails is reported and the
/// others still start. `known` is the file as just read.
pub fn start_enabled(store: &Store, known: &Seats) -> Result<bool, String> {
    let scope = Scope::current();
    // No seats, no locks and no files: most people have none.
    if !known.seats.iter().any(|s| scope.owns(s) && s.enabled) {
        // Somebody who named an instance knows which one it is.
        if let Some(line) = elsewhere(known, &scope).filter(|_| scope.is_default()) {
            note(&line);
        }
        tuiui::atstart::forget(scope.dir());
        return Ok(true);
    }
    need_host()?;
    // Only the service asks. A person who types `tuiui start` wants them open.
    let closed = if crate::run_by_seats_unit() { tuiui::atstart::ask(&tuiui::atstart::Place::of_taos(), tuiui::atstart::LIMIT) } else { None };
    // Held before the reason is kept or removed: a person may have opened the
    // seats while the service waited for the answer.
    let _turn = take_turn()?;
    let pause = Duration::from_secs(tuiui::config::Config::load().seat_stagger_secs);
    let mut tried: HashSet<String> = HashSet::new();
    let (mut ok, mut launched) = (true, false);
    // The file is read again every round: seats can be added, stopped or
    // removed during the pauses.
    let due = || -> Result<Vec<Seat>, String> {
        let all = store.load()?;
        let apps = running()?;
        Ok(all.seats.into_iter().filter(|s| scope.owns(s) && s.enabled && live_ids(&apps, &s.name).is_empty()).collect())
    };
    let next = |tried: &HashSet<String>| Ok::<_, String>(due()?.into_iter().find(|s| !tried.contains(&s.name)));
    if let Some(why) = closed {
        // Nobody opens one between the look and the note.
        let _lock = store.lock()?;
        let names: Vec<String> = due()?.into_iter().map(|s| s.name).collect();
        if !names.is_empty() {
            note(&why);
            tuiui::atstart::keep(scope.dir(), &why, names).map_err(|e| e.to_string())?;
            let _ = crate::send_control(&tuiui::session::ClientMsg::SeatsClosed);
        }
        return Ok(true);
    }
    {
        // Not between the look and the note of a `seat start`, which would put
        // the reason back.
        let _lock = store.lock()?;
        tuiui::atstart::forget(scope.dir());
    }
    loop {
        if next(&tried)?.is_none() {
            return Ok(ok);
        }
        if launched {
            std::thread::sleep(pause);
        }
        // Checked again with the lock held, which nobody has to wait out a
        // pause for.
        let _lock = store.lock()?;
        let Some(seat) = next(&tried)? else { return Ok(ok) };
        launched = std::path::Path::new(&seat.cwd).is_dir();
        match launch(&seat) {
            Ok(l) => note(&format!("seat {} started (app {})", seat.name, l.app)),
            Err(e) => {
                ok = false;
                note(&format!("seat {} did not start: {e}", seat.name));
            }
        }
        tried.insert(seat.name);
    }
}

/// One starter at a time per instance, or their pauses would overlap. The second
/// waits, so it too returns with the seats up.
fn take_turn() -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = tuiui::protocol::socket_dir();
    tuiui::protocol::ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("seat-start.lock");
    let fail = |e: std::io::Error| format!("{}: {e}", path.display());
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&path).map_err(fail)?;
    if file.try_lock().is_err() {
        note("another tuiui is starting the seats; waiting for it");
        file.lock().map_err(fail)?;
    }
    Ok(file)
}
