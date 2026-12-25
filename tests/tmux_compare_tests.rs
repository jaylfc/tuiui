//! Compare `tuiui tmux` with tmux 3.5a.
//!
//! Each file in `tests/tmux_cases` is a list of cases. Cases in one file that
//! name the same `sessions` share one server, so later cards can add a file
//! without joining this one. A case that changes its server (options, new or
//! ended sessions) names sessions of its own, so no other case sees that. `later` must differ, `same` must match, and `own`
//! must be the answer written in the case. A call is a list of words, or an
//! object: `args` (the words), `stdin` (text for its input) and `wait_ms` (a
//! pause after the call, for a program that needs time to print or to end).
//! A `later` case that already matches
//! fails with `case X passes now: set it to same`, so the list stays true.
//!
//! `TUIUI_TEST_TMUX` unset: one line, and the comparison passes. Set, it must
//! be a tmux whose `-V` says exactly `tmux 3.5a`.

mod common;

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

const CALL_LIMIT: Duration = Duration::from_secs(10);
/// `tuiui launch` waits for the app server itself, up to about ten seconds.
const SETUP_LIMIT: Duration = Duration::from_secs(20);
/// The session program has to be in its pty, and a line it prints has to be there.
const SETTLE: Duration = Duration::from_millis(400);
const MASKS: [&str; 6] = ["ids", "time", "pid", "size", "path", "tty"];
/// The longest `wait_ms` a case may ask for.
const WAIT_LIMIT_MS: u64 = 2000;
const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Answer {
    code: i32,
    out: String,
    err: String,
    /// `finish()` could not run the child, it hit the time limit or a signal
    /// ended it, so it gave no real answer. Such a call fails its case on either side, in every
    /// state, instead of counting as a difference or a match. A real exit code
    /// (even 127) leaves this false.
    incomplete: bool,
}

impl std::fmt::Display for Answer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "code {} out {:?} err {:?}",
            self.code, self.out, self.err
        )
    }
}

#[derive(Clone, Debug)]
struct Session {
    name: String,
    cmd: String,
}

/// One call of a case, the same for tmux and for tuiui.
#[derive(Clone, Debug)]
struct Call {
    args: Vec<String>,
    stdin: Option<String>,
    wait: Duration,
}

#[derive(Clone, Debug)]
struct Case {
    id: String,
    sessions: Vec<Session>,
    run: Vec<Call>,
    mask: Vec<String>,
    state: String,
    own: Vec<Answer>,
    why: String,
}

struct Row {
    id: String,
    state: String,
    result: &'static str,
    detail: String,
}

fn cases_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/tmux_cases")
}

fn load_cases() -> Result<Vec<(String, Case)>, String> {
    let dir = cases_dir();
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!("no cases in {}", dir.display()));
    }
    let mut all = Vec::new();
    for path in files {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .to_string();
        let text = fs::read_to_string(&path).map_err(|e| format!("{name}: {e}"))?;
        let value: Value = serde_json::from_str(&text).map_err(|e| format!("{name}: {e}"))?;
        let list = value
            .as_array()
            .ok_or_else(|| format!("{name}: expected a list"))?;
        for (i, item) in list.iter().enumerate() {
            all.push((name.clone(), one_case(&name, i, item)?));
        }
    }
    let mut seen = Vec::new();
    for (_, case) in &all {
        if seen.iter().any(|id| id == &case.id) {
            return Err(format!("duplicate case id {}", case.id));
        }
        seen.push(case.id.clone());
    }
    Ok(all)
}

fn one_case(file: &str, index: usize, item: &Value) -> Result<Case, String> {
    let at = format!("{file} case {index}");
    let id = need_str(item, "id", &at)?;
    let sessions = item
        .get("sessions")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{at}: sessions must be a list"))?;
    let mut parsed = Vec::new();
    for (i, s) in sessions.iter().enumerate() {
        parsed.push(Session {
            name: need_str(s, "name", &format!("{id} session {i}"))?,
            cmd: need_str(s, "cmd", &format!("{id} session {i}"))?,
        });
    }
    let runs = item
        .get("run")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{id}: run must be a list"))?;
    if runs.is_empty() {
        return Err(format!("{id}: run is empty"));
    }
    let mut run = Vec::new();
    for (i, call) in runs.iter().enumerate() {
        run.push(one_call(call, &format!("{id} call {i}"))?);
    }
    let masks = item
        .get("mask")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{id}: mask must be a list"))?;
    let mut mask = Vec::new();
    for m in masks {
        let name = m
            .as_str()
            .ok_or_else(|| format!("{id}: mask entry is not a string"))?;
        if !MASKS.contains(&name) {
            return Err(format!("{id}: unknown mask {name}"));
        }
        mask.push(name.to_string());
    }
    let state = need_str(item, "state", &id)?;
    if !matches!(state.as_str(), "later" | "same" | "own") {
        return Err(format!("{id}: state {state} is not later, same or own"));
    }
    let (own, why) = if state == "own" {
        let why = need_str(item, "why", &id)?;
        let listed = item
            .get("own")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{id}: own must be a list"))?;
        if listed.len() != run.len() {
            return Err(format!(
                "{id}: own has {} answers for {} calls",
                listed.len(),
                run.len()
            ));
        }
        let mut own = Vec::new();
        for (i, a) in listed.iter().enumerate() {
            let code = a
                .get("code")
                .and_then(Value::as_i64)
                .ok_or_else(|| format!("{id} own {i}: code"))?;
            let code = i32::try_from(code).map_err(|_| format!("{id} own {i}: code {code}"))?;
            own.push(Answer {
                code,
                out: need_str(a, "out", &format!("{id} own {i}"))?,
                err: need_str(a, "err", &format!("{id} own {i}"))?,
                incomplete: false,
            });
        }
        (own, why)
    } else {
        if item.get("own").is_some() || item.get("why").is_some() {
            return Err(format!("{id}: own and why belong to state own"));
        }
        (Vec::new(), String::new())
    };
    Ok(Case {
        id,
        sessions: parsed,
        run,
        mask,
        state,
        own,
        why,
    })
}

fn one_call(call: &Value, at: &str) -> Result<Call, String> {
    let (words, stdin, wait_ms) = match call.as_object() {
        None => (call, None, 0),
        Some(fields) => {
            if let Some(key) = fields
                .keys()
                .find(|k| !matches!(k.as_str(), "args" | "stdin" | "wait_ms"))
            {
                return Err(format!("{at}: unknown field {key}"));
            }
            let args = fields
                .get("args")
                .ok_or_else(|| format!("{at}: missing args"))?;
            let stdin = match fields.get("stdin") {
                None => None,
                Some(_) => Some(need_str(call, "stdin", at)?),
            };
            let wait_ms = match fields.get("wait_ms") {
                None => 0,
                Some(v) => v
                    .as_u64()
                    .filter(|ms| *ms <= WAIT_LIMIT_MS)
                    .ok_or_else(|| format!("{at}: wait_ms must be 0 to {WAIT_LIMIT_MS}"))?,
            };
            (args, stdin, wait_ms)
        }
    };
    let words = words
        .as_array()
        .ok_or_else(|| format!("{at}: not a list"))?;
    if words.is_empty() {
        return Err(format!("{at}: empty"));
    }
    let mut args = Vec::new();
    for w in words {
        args.push(
            w.as_str()
                .ok_or_else(|| format!("{at}: word is not a string"))?
                .to_string(),
        );
    }
    Ok(Call {
        args,
        stdin,
        wait: Duration::from_millis(wait_ms),
    })
}

fn need_str(item: &Value, key: &str, at: &str) -> Result<String, String> {
    item.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("{at}: missing {key}"))
}

fn wants(masks: &[String], name: &str) -> bool {
    masks.iter().any(|m| m == name)
}

fn apply_masks(text: &str, masks: &[String], paths: &[String]) -> String {
    let mut text = text.to_string();
    if wants(masks, "path") {
        text = mask_path(&text, paths);
    }
    // Before `pid`, which would take the number out of the name.
    if wants(masks, "tty") {
        text = mask_tty(&text);
    }
    if wants(masks, "time") {
        text = mask_time(&text);
    }
    if wants(masks, "size") {
        text = mask_size(&text);
    }
    if wants(masks, "pid") {
        text = mask_pid(&text);
    }
    if wants(masks, "ids") {
        text = mask_ids(&text);
    }
    text
}

fn mask_answer(a: &Answer, masks: &[String], paths: &[String]) -> Answer {
    Answer {
        code: a.code,
        out: apply_masks(&a.out, masks, paths),
        err: apply_masks(&a.err, masks, paths),
        incomplete: a.incomplete,
    }
}

fn mask_path(text: &str, paths: &[String]) -> String {
    let mut paths: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|p| !p.is_empty())
        .collect();
    paths.sort_by_key(|p| std::cmp::Reverse(p.len()));
    paths.dedup();
    let mut text = text.to_string();
    for path in paths {
        text = text.replace(path, "SOCKET");
    }
    text
}

/// `/dev/pts/N` (Linux) and `/dev/ttysN` (macOS).
fn mask_tty(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("/dev/") {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let digits = ["/dev/pts/", "/dev/ttys"].iter().find_map(|name| {
            let tail = rest.strip_prefix(name)?;
            let n = tail.bytes().take_while(u8::is_ascii_digit).count();
            (n > 0).then_some(name.len() + n)
        });
        let taken = match digits {
            Some(n) => {
                out.push_str("TTY");
                n
            }
            None => {
                out.push_str("/dev/");
                "/dev/".len()
            }
        };
        rest = &rest[taken..];
    }
    out.push_str(rest);
    out
}

fn mask_time(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(n) = date_len(rest) {
            out.push_str("TIME");
            rest = &rest[n..];
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    mask_digit_runs(&out, |digits| {
        (digits.len() == 10).then(|| "TIME".to_string())
    })
}

fn date_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let day = DAYS.iter().find(|d| s.starts_with(**d))?;
    let mut i = day.len();
    if b.get(i) != Some(&b' ') {
        return None;
    }
    i += 1;
    let month = MONTHS.iter().find(|m| s[i..].starts_with(**m))?;
    i += month.len();
    let spaces = b.get(i..)?.iter().take_while(|c| **c == b' ').count();
    if spaces == 0 {
        return None;
    }
    i += spaces;
    let digits = b
        .get(i..)?
        .iter()
        .take_while(|c| c.is_ascii_digit())
        .count();
    if !(1..=2).contains(&digits) {
        return None;
    }
    i += digits;
    let tail = b.get(i..)?;
    if tail.len() < 14 || tail[0] != b' ' {
        return None;
    }
    let clock = &tail[1..9];
    let clock_ok = clock[2] == b':'
        && clock[5] == b':'
        && clock
            .iter()
            .enumerate()
            .all(|(k, c)| matches!(k, 2 | 5) || c.is_ascii_digit());
    if !clock_ok || tail[9] != b' ' || !tail[10..14].iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(i + 14)
}

fn mask_digit_runs(text: &str, mut replace: impl FnMut(&str) -> Option<String>) -> String {
    let b = text.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let digits = &text[start..i];
            if let Some(next) = replace(digits) {
                out.push_str(&next);
            } else {
                out.push_str(digits);
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn mask_size(text: &str) -> String {
    let text = mask_bracket(text, "layout");
    let text = mask_bracket(&text, "history");
    mask_cells(&text)
}

fn mask_bracket(text: &str, label: &str) -> String {
    let key = format!("[{label}");
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(&key) {
        out.push_str(&rest[..at]);
        let after = &rest[at + key.len()..];
        if let Some(end) = after.find(']') {
            out.push('[');
            out.push_str(label);
            out.push(']');
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[at..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn mask_cells(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if b.get(i) == Some(&b'x') && b.get(i + 1).is_some_and(|c| c.is_ascii_digit()) {
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                out.push_str("SIZE");
                continue;
            }
            out.push_str(&text[start..i]);
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn part_of_size(text: &str, start: usize, end: usize) -> bool {
    let b = text.as_bytes();
    if b.get(end) == Some(&b'x') && b.get(end + 1).is_some_and(|c| c.is_ascii_digit()) {
        return true;
    }
    start > 0 && b[start - 1] == b'x' && start >= 2 && b[start - 2].is_ascii_digit()
}

fn mask_pid(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let digits = &text[start..i];
            if (2..=9).contains(&digits.len()) && !part_of_size(text, start, i) {
                out.push_str("PID");
            } else {
                out.push_str(digits);
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn mask_ids(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut seen: Vec<u64> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, '$' | '@' | '%') && chars.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
            let mut n: u64 = 0;
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                n = n
                    .saturating_mul(10)
                    .saturating_add(u64::from(chars[j].to_digit(10).unwrap()));
                j += 1;
            }
            let pos = seen.iter().position(|s| *s == n).unwrap_or_else(|| {
                seen.push(n);
                seen.len() - 1
            });
            out.push(c);
            out.push_str(&pos.to_string());
            i = j;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

fn show_call(
    args: &[String],
    left_name: &str,
    left: &Answer,
    right_name: &str,
    right: &Answer,
) -> String {
    format!(
        "call: {}\n{left_name}: {left}\n{right_name}: {right}\n",
        args.join(" ")
    )
}

fn case_result(
    case: &Case,
    tmux: &[Answer],
    ours: &[Answer],
    paths: &[String],
) -> Result<(), String> {
    if tmux.len() != case.run.len() || ours.len() != case.run.len() {
        return Err(format!(
            "case {}: {} calls, tmux {}, tuiui {}",
            case.id,
            case.run.len(),
            tmux.len(),
            ours.len()
        ));
    }
    // A call that ran into the time limit or could not be started gave no real
    // answer. It fails the case on either side and in every state, kept apart
    // from a real exit code (even 127), which is an answer like any other.
    for (i, a) in tmux.iter().enumerate() {
        if a.incomplete {
            return Err(format!(
                "case {}: the tmux call {} timed out, was ended or could not run, so it is no answer to compare",
                case.id, i
            ));
        }
    }
    for (i, a) in ours.iter().enumerate() {
        if a.incomplete {
            return Err(format!(
                "case {}: the tuiui call {} timed out, was ended or could not run, so it is no answer to compare",
                case.id, i
            ));
        }
    }
    let same = |i: usize| {
        mask_answer(&tmux[i], &case.mask, paths) == mask_answer(&ours[i], &case.mask, paths)
    };
    let all_equal = (0..case.run.len()).all(same);
    let passed = format!("case {} passes now: set it to same", case.id);
    match case.state.as_str() {
        "later" if all_equal => Err(passed),
        "later" => Ok(()),
        "same" if all_equal => Ok(()),
        "same" => {
            let mut msg = String::new();
            for i in 0..case.run.len() {
                if !same(i) {
                    let left = mask_answer(&tmux[i], &case.mask, paths);
                    let right = mask_answer(&ours[i], &case.mask, paths);
                    msg.push_str(&show_call(&case.run[i].args, "tmux", &left, "tuiui", &right));
                }
            }
            Err(msg)
        }
        "own" if all_equal => Err(passed),
        "own" => {
            let mut msg = String::new();
            if !case.why.is_empty() {
                msg.push_str(&format!("why: {}\n", case.why));
            }
            let mut bad = false;
            for i in 0..case.run.len() {
                if ours[i] != case.own[i] {
                    bad = true;
                    msg.push_str(&show_call(
                        &case.run[i].args,
                        "tuiui",
                        &ours[i],
                        "own",
                        &case.own[i],
                    ));
                }
            }
            if bad {
                Err(msg)
            } else {
                Ok(())
            }
        }
        other => Err(format!("case {}: bad state {other}", case.id)),
    }
}

fn row_for(case: &Case, tmux: &[Answer], ours: &[Answer], paths: &[String]) -> Row {
    match case_result(case, tmux, ours, paths) {
        Ok(()) => Row {
            id: case.id.clone(),
            state: case.state.clone(),
            result: if case.state == "later" {
                "differ"
            } else {
                "match"
            },
            detail: String::new(),
        },
        Err(detail) => Row {
            id: case.id.clone(),
            state: case.state.clone(),
            result: "fail",
            detail,
        },
    }
}

fn render(rows: &[Row]) -> String {
    let mut out = String::new();
    for row in rows {
        out.push_str(&format!("{} {} {}\n", row.id, row.state, row.result));
    }
    let differ = rows.iter().filter(|r| r.result == "differ").count();
    let matched = rows.iter().filter(|r| r.result == "match").count();
    let failed = rows.iter().filter(|r| r.result == "fail").count();
    out.push_str(&format!(
        "totals: {} cases, {differ} differ, {matched} match, {failed} failed\n",
        rows.len()
    ));
    for row in rows.iter().filter(|r| r.result == "fail") {
        out.push('\n');
        out.push_str(&row.detail);
        if !row.detail.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn answer_of(out: &Output) -> Answer {
    Answer {
        code: out.status.code().unwrap_or(126),
        out: String::from_utf8_lossy(&out.stdout).into_owned(),
        err: String::from_utf8_lossy(&out.stderr).into_owned(),
        // Ended by a signal: it never got to say how it went.
        incomplete: out.status.code().is_none(),
    }
}

fn failed_answer(code: i32, err: String) -> Answer {
    Answer {
        code,
        out: String::new(),
        err,
        incomplete: true,
    }
}

/// Run one call. The child is its own process group, so the limit stops that
/// call and not a server it has already started.
fn finish(cmd: &mut Command, stdin: Option<&str>, limit: Duration) -> Answer {
    use std::os::unix::process::CommandExt;
    let mut child = match cmd
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return failed_answer(127, format!("could not run: {e}\n")),
    };
    let pid = child.id();
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let text = text.to_string();
        // On its own thread, so a child that never reads still meets the limit.
        // One that ends without reading closes the pipe: its answer says why.
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = pipe.write_all(text.as_bytes());
        });
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(limit) {
        Ok(Ok(out)) => answer_of(&out),
        Ok(Err(e)) => failed_answer(127, format!("could not read: {e}\n")),
        Err(_) => {
            let _ = Command::new("kill")
                .args(["-s", "KILL", &format!("-{pid}")])
                .output();
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(out)) => {
                    let mut ans = answer_of(&out);
                    ans.code = 124;
                    ans.incomplete = true;
                    if !ans.err.is_empty() && !ans.err.ends_with('\n') {
                        ans.err.push('\n');
                    }
                    ans.err.push_str("timed out\n");
                    ans
                }
                _ => failed_answer(124, "timed out\n".to_string()),
            }
        }
    }
}

fn prepare(cmd: &mut Command) {
    cmd.env("LANG", "C.UTF-8")
        .env("TZ", "UTC")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .stdin(Stdio::null());
}

struct Servers {
    bin: String,
    root: PathBuf,
    tmux_tmp: PathBuf,
    home: PathBuf,
    config: PathBuf,
    run: PathBuf,
    instance: PathBuf,
    sockets: Vec<String>,
}

impl Servers {
    fn create(bin: &str) -> Result<Servers, String> {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/t{}a{n}", std::process::id()));
        let tmux_tmp = root.join("m");
        let home = root.join("h");
        let config = root.join("c");
        let run = root.join("r");
        let instance = root.join("i");
        if root.exists() {
            let _ = fs::remove_dir_all(&root);
        }
        fs::create_dir_all(&tmux_tmp).map_err(|e| format!("mkdir: {e}"))?;
        fs::create_dir_all(&home).map_err(|e| format!("mkdir: {e}"))?;
        fs::create_dir_all(&config).map_err(|e| format!("mkdir: {e}"))?;
        fs::create_dir_all(&run).map_err(|e| format!("mkdir: {e}"))?;
        fs::create_dir_all(&instance).map_err(|e| format!("mkdir: {e}"))?;
        use std::os::unix::fs::PermissionsExt;
        for dir in [&root, &tmux_tmp, &home, &config, &run, &instance] {
            if let Err(e) = fs::set_permissions(dir, fs::Permissions::from_mode(0o700)) {
                let _ = fs::remove_dir_all(&root);
                return Err(format!("chmod: {e}"));
            }
        }
        let uid = match user_id() {
            Ok(uid) => uid,
            Err(e) => {
                let _ = fs::remove_dir_all(&root);
                return Err(e);
            }
        };
        let tmux_sock = tmux_tmp.join(format!("tmux-{uid}")).join("default");
        // With --instance the control socket is exactly <instance>/daemon-ctl.sock.
        let tuiui_sock = instance.join("daemon-ctl.sock");
        for path in [&tmux_sock, &tuiui_sock] {
            let len = path.as_os_str().len();
            if len > 104 {
                let _ = fs::remove_dir_all(&root);
                return Err(format!(
                    "socket path is {len} bytes, the limit is 104: {}",
                    path.display()
                ));
            }
        }
        Ok(Servers {
            bin: bin.to_string(),
            root,
            tmux_tmp,
            home,
            config,
            run,
            instance,
            sockets: vec![
                tmux_sock.display().to_string(),
                tuiui_sock.display().to_string(),
            ],
        })
    }

    fn tmux(&self, args: &[String], stdin: Option<&str>, limit: Duration) -> Answer {
        let mut cmd = Command::new(&self.bin);
        cmd.arg("-f")
            .arg("/dev/null")
            .args(args)
            .env("TMUX_TMPDIR", &self.tmux_tmp)
            .env("HOME", &self.home)
            .current_dir(&self.home);
        prepare(&mut cmd);
        finish(&mut cmd, stdin, limit)
    }

    fn tuiui(&self, args: &[String], stdin: Option<&str>, limit: Duration) -> Answer {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuiui"));
        cmd.arg("--instance")
            .arg(&self.instance)
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_RUNTIME_DIR", &self.run)
            .env("TMPDIR", &self.root)
            .current_dir(&self.home);
        prepare(&mut cmd);
        finish(&mut cmd, stdin, limit)
    }

    fn boot(&mut self, sessions: &[Session]) -> Result<(), String> {
        for session in sessions {
            // CMD goes as ONE word: tmux hands it to a shell, the same as our
            // `sh -c CMD`. Splitting it would run something else than we do.
            let args = vec![
                "new-session".to_string(),
                "-d".into(),
                "-s".into(),
                session.name.clone(),
                session.cmd.clone(),
            ];
            let ans = self.tmux(&args, None, SETUP_LIMIT);
            if ans.code != 0 {
                return Err(format!("tmux session {}: {ans}", session.name));
            }
        }
        if sessions.is_empty() {
            return Ok(());
        }
        let started = self.tuiui(&["start".to_string()], None, SETUP_LIMIT);
        if started.code != 0 {
            return Err(format!("tuiui start: {started}"));
        }
        for session in sessions {
            let args =
                ["launch", "--name", &session.name, "sh", "-c", &session.cmd].map(str::to_string);
            let ans = self.tuiui(&args, None, SETUP_LIMIT);
            if ans.code != 0 {
                return Err(format!("tuiui launch {}: {ans}", session.name));
            }
        }
        std::thread::sleep(SETTLE);
        Ok(())
    }

    fn stop(&mut self) {
        let _ = self.tmux(&["kill-server".to_string()], None, CALL_LIMIT);
        // Always run the kill, even when boot() never started a server: a case
        // like new-print starts one through `tuiui tmux`, and on an instance
        // with nothing running `kill` only prints "no daemon running".
        let dir = self.instance.to_string_lossy().into_owned();
        let out = common::stop(&["--instance", dir.as_str(), "kill"], |args| {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuiui"));
            cmd.args(&owned)
                .env("HOME", &self.home)
                .env("XDG_CONFIG_HOME", &self.config)
                .env("XDG_RUNTIME_DIR", &self.run)
                .env("TMPDIR", &self.root)
                .current_dir(&self.home);
            prepare(&mut cmd);
            match cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output() {
                Ok(out) => out,
                Err(e) => Output {
                    status: exit_code(1),
                    stdout: Vec::new(),
                    stderr: format!("tuiui kill: {e}").into_bytes(),
                },
            }
        });
        if !out.status.success() {
            eprintln!("tuiui kill: {}", String::from_utf8_lossy(&out.stderr));
        }
    }
}

fn exit_code(code: i32) -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(code << 8)
}

impl Drop for Servers {
    fn drop(&mut self) {
        self.stop();
        if fs::remove_dir_all(&self.root).is_err() {
            std::thread::sleep(Duration::from_millis(100));
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn user_id() -> Result<u32, String> {
    let out = Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| format!("id -u: {e}"))?;
    if !out.status.success() {
        return Err(format!("id -u: {}", String::from_utf8_lossy(&out.stderr)));
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .map_err(|_| format!("id -u: {}", String::from_utf8_lossy(&out.stdout)))
}

fn sessions_key(sessions: &[Session]) -> String {
    sessions
        .iter()
        .map(|s| format!("{}\0{}", s.name, s.cmd))
        .collect::<Vec<_>>()
        .join("\n")
}

fn fail_rows(cases: &[Case], detail: &str) -> Vec<Row> {
    cases
        .iter()
        .map(|case| Row {
            id: case.id.clone(),
            state: case.state.clone(),
            result: "fail",
            detail: detail.to_string(),
        })
        .collect()
}

fn run_group(bin: &str, sessions: &[Session], cases: &[Case]) -> Vec<Row> {
    let mut servers = match Servers::create(bin) {
        Ok(servers) => servers,
        Err(e) => return fail_rows(cases, &e),
    };
    if let Err(e) = servers.boot(sessions) {
        return fail_rows(cases, &e);
    }
    let mut rows = Vec::new();
    for case in cases {
        let mut tmux = Vec::new();
        let mut ours = Vec::new();
        for call in &case.run {
            let stdin = call.stdin.as_deref();
            tmux.push(servers.tmux(&call.args, stdin, CALL_LIMIT));
            let mut our_args = vec!["tmux".to_string()];
            our_args.extend(call.args.iter().cloned());
            ours.push(servers.tuiui(&our_args, stdin, CALL_LIMIT));
            std::thread::sleep(call.wait);
        }
        rows.push(row_for(case, &tmux, &ours, &servers.sockets));
    }
    rows
}

fn run_cases(bin: &str, loaded: &[(String, Case)]) -> Vec<Row> {
    let mut groups: Vec<(String, Vec<Session>, Vec<Case>)> = Vec::new();
    for (file, case) in loaded {
        let key = format!("{file}\0{}", sessions_key(&case.sessions));
        if let Some(group) = groups.iter_mut().find(|g| g.0 == key) {
            group.2.push(case.clone());
        } else {
            groups.push((key, case.sessions.clone(), vec![case.clone()]));
        }
    }
    let mut rows = Vec::new();
    for (_, sessions, cases) in groups {
        rows.extend(run_group(bin, &sessions, &cases));
    }
    rows
}

fn tmux_version(bin: &str) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.arg("-V");
    prepare(&mut cmd);
    let ans = finish(&mut cmd, None, CALL_LIMIT);
    if ans.code != 0 {
        return Err(format!("{bin} -V: {ans}"));
    }
    let text = ans.out.strip_suffix('\n').unwrap_or(&ans.out);
    if text.contains('\n') {
        return Err(format!("{bin} -V printed more than one line: {ans}"));
    }
    Ok(text.to_string())
}

fn words(args: &[&str]) -> Call {
    Call {
        args: args.iter().map(|a| a.to_string()).collect(),
        stdin: None,
        wait: Duration::ZERO,
    }
}

#[test]
fn ids_follow_the_order_they_first_appear() {
    assert_eq!(mask_ids("$2 @5 %2 %7 and $2"), "$0 @1 %0 %2 and $0");
    assert_eq!(mask_ids("no ids"), "no ids");
    // The same number after any sigil shares one position. A new number takes the next.
    assert_eq!(mask_ids("$1 %1 @1"), "$0 %0 @0");
    assert_eq!(mask_ids("%0 $1"), "%0 $1");
}

#[test]
fn time_hides_dates_and_ten_digit_numbers() {
    let text = mask_time("one: 1 windows (created Fri Dec 25 18:51:48 2026) 1700000000");
    assert_eq!(text, "one: 1 windows (created TIME) TIME");
    assert_eq!(mask_time("Thu Jan  1 00:00:00 2026"), "TIME");
    assert_eq!(
        mask_time("year 2026 and 17000000001"),
        "year 2026 and 17000000001"
    );
}

#[test]
fn pid_hides_process_ids_and_leaves_sizes() {
    assert_eq!(
        mask_pid("pid 4242 index 0 size 80x24"),
        "pid PID index 0 size 80x24"
    );
    assert_eq!(mask_pid("1700000000"), "1700000000");
}

#[test]
fn size_hides_cells_layout_and_history() {
    let windows = "one:0: sleep* (1 panes) [80x24] [layout b25d,80x24,0,0,0] @0";
    assert_eq!(
        mask_size(windows),
        "one:0: sleep* (1 panes) [SIZE] [layout] @0"
    );
    let panes = "one:0.0: [80x24] [history 0/2000, 960 bytes] %0 (active)";
    assert_eq!(mask_size(panes), "one:0.0: [SIZE] [history] %0 (active)");
}

#[test]
fn path_hides_the_socket() {
    let paths = vec!["/tmp/tmux-1000/default".to_string()];
    let text = "no server running on /tmp/tmux-1000/default\n";
    assert_eq!(mask_path(text, &paths), "no server running on SOCKET\n");
}

#[test]
fn tty_hides_the_terminal_name() {
    assert_eq!(mask_tty("/dev/pts/12\tone /dev/ttys003"), "TTY\tone TTY");
    assert_eq!(mask_tty("/dev/null /dev/pts/ x"), "/dev/null /dev/pts/ x");
    let masks = ["pid".to_string(), "tty".to_string()];
    assert_eq!(apply_masks("/dev/pts/12 4242", &masks, &[]), "TTY PID");
}

#[test]
fn a_call_is_a_list_or_an_object() {
    let list = one_call(&serde_json::json!(["ls", "-a"]), "x").unwrap();
    assert_eq!(list.args, ["ls", "-a"]);
    assert_eq!((list.stdin, list.wait), (None, Duration::ZERO));
    let object = serde_json::json!({"args": ["ls"], "stdin": "a\nb", "wait_ms": 400});
    let object = one_call(&object, "x").unwrap();
    assert_eq!(object.args, ["ls"]);
    assert_eq!(object.stdin.as_deref(), Some("a\nb"));
    assert_eq!(object.wait, Duration::from_millis(400));
    for (bad, want) in [
        (serde_json::json!({"stdin": "a"}), "x: missing args"),
        (serde_json::json!({"args": ["ls"], "wait": 1}), "x: unknown field wait"),
        (serde_json::json!({"args": ["ls"], "stdin": 1}), "x: missing stdin"),
        (serde_json::json!({"args": ["ls"], "wait_ms": 2001}), "x: wait_ms must be 0 to 2000"),
        (serde_json::json!({"args": []}), "x: empty"),
        (serde_json::json!("ls"), "x: not a list"),
    ] {
        assert_eq!(one_call(&bad, "x").unwrap_err(), want);
    }
}

#[test]
fn the_text_for_stdin_reaches_the_call() {
    let mut cat = Command::new("cat");
    let ans = finish(&mut cat, Some("a\nb"), CALL_LIMIT);
    assert_eq!((ans.code, ans.out.as_str()), (0, "a\nb"));
    // A call that ends without reading a long text still gives its own answer.
    let long = "x".repeat(1 << 20);
    let ans = finish(&mut Command::new("true"), Some(&long), CALL_LIMIT);
    assert_eq!((ans.code, ans.incomplete), (0, false));
}

#[test]
fn a_call_ended_by_a_signal_gave_no_answer() {
    let mut killed = Command::new("sh");
    killed.args(["-c", "kill -KILL $$"]);
    assert!(finish(&mut killed, None, CALL_LIMIT).incomplete);
    let mut refused = Command::new("sh");
    refused.args(["-c", "exit 126"]);
    let ans = finish(&mut refused, None, CALL_LIMIT);
    assert_eq!((ans.code, ans.incomplete), (126, false));
}

#[test]
fn different_answers_are_found() {
    let case = Case {
        id: "new-print".into(),
        sessions: Vec::new(),
        run: vec![words(&["new-session", "-d", "-s", "a", "-P"])],
        mask: Vec::new(),
        state: "same".into(),
        own: Vec::new(),
        why: String::new(),
    };
    let tmux = Answer {
        code: 0,
        out: "a:\n".into(),
        err: String::new(),
        incomplete: false,
    };
    let ours = Answer {
        code: 0,
        out: "b:\n".into(),
        err: String::new(),
        incomplete: false,
    };
    let err = case_result(&case, &[tmux], &[ours], &[]).unwrap_err();
    assert!(err.contains("call: new-session -d -s a -P"), "{err}");
    assert!(err.contains("a:") && err.contains("b:"), "{err}");
}

#[test]
fn an_own_answer_that_differs_is_shown() {
    let case = Case {
        id: "foo".into(),
        sessions: Vec::new(),
        run: vec![words(&["foo"])],
        mask: Vec::new(),
        state: "own".into(),
        own: vec![Answer {
            code: 1,
            out: String::new(),
            err: "nope\n".into(),
            incomplete: false,
        }],
        why: "the name is refused before a server exists".into(),
    };
    let tmux = Answer {
        code: 1,
        out: String::new(),
        err: "unknown command: foo\n".into(),
        incomplete: false,
    };
    let ours = Answer {
        code: 1,
        out: String::new(),
        err: "no such\n".into(),
        incomplete: false,
    };
    let err = case_result(&case, &[tmux], &[ours], &[]).unwrap_err();
    assert!(err.contains("call: foo"), "{err}");
    assert!(err.contains("no such") && err.contains("nope"), "{err}");
    assert!(
        err.contains("why: the name is refused before a server exists"),
        "{err}"
    );
}

#[test]
fn an_own_answer_that_matches_tmux_is_reported() {
    let case = Case {
        id: "foo".into(),
        sessions: Vec::new(),
        run: vec![words(&["foo"])],
        mask: Vec::new(),
        state: "own".into(),
        own: vec![Answer {
            code: 1,
            out: String::new(),
            err: "unknown command: foo\n".into(),
            incomplete: false,
        }],
        why: "same words".into(),
    };
    let ans = Answer {
        code: 1,
        out: String::new(),
        err: "unknown command: foo\n".into(),
        incomplete: false,
    };
    let err = case_result(
        &case,
        std::slice::from_ref(&ans),
        std::slice::from_ref(&ans),
        &[],
    )
    .unwrap_err();
    assert_eq!(err, "case foo passes now: set it to same");
}

#[test]
fn a_later_case_that_matches_is_reported() {
    let case = Case {
        id: "has-one".into(),
        sessions: Vec::new(),
        run: vec![words(&["has-session", "-t", "one"])],
        mask: Vec::new(),
        state: "later".into(),
        own: Vec::new(),
        why: String::new(),
    };
    let ans = Answer {
        code: 0,
        out: String::new(),
        err: String::new(),
        incomplete: false,
    };
    let err = case_result(
        &case,
        std::slice::from_ref(&ans),
        std::slice::from_ref(&ans),
        &[],
    )
    .unwrap_err();
    assert_eq!(err, "case has-one passes now: set it to same");
}

#[test]
fn a_masked_path_that_matches_is_the_same_answer() {
    let case = Case {
        id: "sock".into(),
        sessions: Vec::new(),
        run: vec![words(&["has-session", "-t", "one"])],
        mask: vec!["path".into()],
        state: "later".into(),
        own: Vec::new(),
        why: String::new(),
    };
    let tmux = Answer {
        code: 1,
        out: String::new(),
        err: "no server running on /tmp/one/default\n".into(),
        incomplete: false,
    };
    let ours = Answer {
        code: 1,
        out: String::new(),
        err: "no server running on /tmp/two/default\n".into(),
        incomplete: false,
    };
    let paths = vec!["/tmp/one/default".into(), "/tmp/two/default".into()];
    let err = case_result(&case, &[tmux], &[ours], &paths).unwrap_err();
    assert_eq!(err, "case sock passes now: set it to same");
}

#[test]
fn the_capture_session_prints_two_lines() {
    let loaded = load_cases().unwrap();
    let case = loaded
        .iter()
        .find(|(_, c)| c.id == "capture-two-lines")
        .unwrap();
    // The command goes to tmux as ONE word, and tmux hands it to a shell, the
    // same as our `sh -c CMD`. The case holds the whole command in one string.
    let cmd = &case.1.sessions[0].cmd;
    assert!(cmd.contains("printf alpha"), "{cmd}");
    assert!(cmd.contains("\\n"), "{cmd}");
}

#[test]
fn a_call_that_gave_no_answer_fails_its_case() {
    let case = Case {
        id: "slow".into(),
        sessions: Vec::new(),
        run: vec![words(&["list-sessions"])],
        mask: Vec::new(),
        state: "later".into(),
        own: Vec::new(),
        why: String::new(),
    };
    let real = Answer {
        code: 0,
        out: String::new(),
        err: String::new(),
        incomplete: false,
    };
    // A call that ran into the time limit gave no answer: it fails the case on
    // either side and in every state, instead of counting as a difference.
    let timed_out = Answer {
        code: 124,
        out: String::new(),
        err: "timed out\n".into(),
        incomplete: true,
    };
    let err = case_result(&case, std::slice::from_ref(&timed_out), std::slice::from_ref(&real), &[]).unwrap_err();
    assert!(err.contains("the tmux call 0 timed out"), "{err}");
    let err = case_result(&case, std::slice::from_ref(&real), std::slice::from_ref(&timed_out), &[]).unwrap_err();
    assert!(err.contains("the tuiui call 0 timed out"), "{err}");
    // A `same` case must not pass when both sides time out.
    let same = Case {
        state: "same".into(),
        ..case.clone()
    };
    let err = case_result(&same, std::slice::from_ref(&timed_out), std::slice::from_ref(&timed_out), &[]).unwrap_err();
    assert!(err.contains("the tmux call 0 timed out"), "{err}");
    // A real exit code, even 127, is an answer like any other: in a `same` case
    // it stays a plain difference, not a missing answer.
    let refused = Answer {
        code: 127,
        out: String::new(),
        err: "not found\n".into(),
        incomplete: false,
    };
    let err = case_result(&same, std::slice::from_ref(&real), std::slice::from_ref(&refused), &[]).unwrap_err();
    assert!(err.contains("call: list-sessions"), "{err}");
    assert!(!err.contains("no answer to compare"), "{err}");
}

#[test]
fn tmux_3_5a_answers_match_the_cases() {
    let loaded = load_cases().unwrap_or_else(|e| panic!("{e}"));
    let Some(bin) = std::env::var("TUIUI_TEST_TMUX")
        .ok()
        .filter(|s| !s.is_empty())
    else {
        eprintln!("skipped: set TUIUI_TEST_TMUX to a tmux 3.5a");
        return;
    };
    let version = tmux_version(&bin).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        version, "tmux 3.5a",
        "TUIUI_TEST_TMUX={bin} reports {version:?}, want tmux 3.5a"
    );
    let rows = run_cases(&bin, &loaded);
    let report = render(&rows);
    eprintln!("\n{report}");
    assert!(rows.iter().all(|r| r.result != "fail"), "{report}");
}
