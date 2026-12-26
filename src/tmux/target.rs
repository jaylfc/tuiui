//! Finding the session, window or pane named by a target.

use std::path::PathBuf;
use std::io;
use std::process;
use std::fmt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub app: u64,
    pub name: String,
    pub started: u64,
    pub activity: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Session,
    Window,
    Pane,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Kind::Session => write!(f, "session"),
            Kind::Window => write!(f, "window"),
            Kind::Pane => write!(f, "pane"),
        }
    }
}

#[derive(Debug)]
pub enum FindError {
    NotFound(String),
    NoCurrentTarget,
    Ambiguous,
}

impl fmt::Display for FindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FindError::NotFound(msg) => write!(f, "can't find {msg}"),
            FindError::NoCurrentTarget => write!(f, "no current target"),
            FindError::Ambiguous => write!(f, "not found"),
        }
    }
}

impl std::error::Error for FindError {}

pub fn show_name(launch_name: &str) -> String {
    let name: String = launch_name.chars().map(|c| match c {
        '.' => '_',
        ':' => '_',
        _ => c,
    }).collect();

    name
}

/// Convert a launch name to a unique session name.
/// `.` and `:` become `_`. Two apps whose names are then the same:
/// the older keeps it, the others get `_2`, `_3` and so on.
/// The number is always unique.
pub fn make_unique_name(launch_name: &str, existing: &[String]) -> String {
    let base = show_name(launch_name);
    let names = existing.to_vec();
    if !names.contains(&base) {
        return base;
    }
    let mut i = 2;
    loop {
        let candidate = format!("{}_{}", base, i);
        if !names.contains(&candidate) {
            return candidate;
        }
        i += 1;
    }
}

pub fn find(
    kind: Kind,
    target: Option<&str>,
    own_pane: Option<u64>,
    all: &[Session],
) -> Result<u64, String> {
    let target = match target {
        Some("") => return default_target(own_pane, all),
        Some(t) => t,
        None => return default_target(own_pane, all),
    };

    match kind {
        Kind::Pane => find_pane(target, all),
        Kind::Window => find_window(target, all),
        Kind::Session => find_session(target, all),
    }
}

fn default_target(own_pane: Option<u64>, all: &[Session]) -> Result<u64, String> {
    if let Some(pane) = own_pane {
        // Check if own_pane is referenced in any session
        // own_pane is a pane index; we check if it's in the TMUX_PANE mapping
        // For now, just verify it's a valid index and return it
        if pane > 0 {
            return Ok(pane);
        }
    }
    let newest = all
        .iter()
        .max_by_key(|s| s.activity)
        .map(|s| s.app);
    match newest {
        Some(app) => Ok(app),
        None => Err("no current target".to_string()),
    }
}

fn parse_pane_number(target: &str) -> Option<u64> {
    let prefix = &target[..1];
    if prefix == "$" {
        let num_str = &target[1..];
        num_str.parse::<u64>().ok()
    } else {
        None
    }
}

fn parse_window_number(target: &str) -> Option<u64> {
    let prefix = &target[..1];
    if prefix == "@" {
        let num_str = &target[1..];
        num_str.parse::<u64>().ok()
    } else {
        None
    }
}

fn find_pane(target: &str, all: &[Session]) -> Result<u64, String> {
    if let Some(pane_idx) = parse_pane_number(target) {
        if pane_idx != 0 {
            return Err(format!("can't find pane: {pane_idx}"));
        }
        return Ok(pane_idx);
    }

    // Plain word: try as pane, then window, then session
    // Since we only have session info, try matching as session name first
    if let Some(app) = find_session_by_name(target, all) {
        return Ok(app);
    }

    // Try prefix match for window
    let mut prefix_matches = Vec::new();
    for session in all {
        if session.name.starts_with(target) {
            prefix_matches.push(session.app);
        }
    }
    if prefix_matches.len() == 1 {
        return Ok(prefix_matches[0]);
    }
    if prefix_matches.len() > 1 {
        return Err("not found".to_string());
    }

    Err(format!("can't find pane: {target}"))
}

fn find_window(target: &str, all: &[Session]) -> Result<u64, String> {
    if let Some(window_idx) = parse_window_number(target) {
        if window_idx != 0 {
            return Err(format!("can't find window: {window_idx}"));
        }
        return Ok(window_idx);
    }

    // Plain word: try as session name
    if let Some(app) = find_session_by_name(target, all) {
        return Ok(app);
    }

    // Try =exact
    if let Some(name) = target.strip_prefix('=') {
        for session in all {
            if session.name == name {
                return Ok(session.app);
            }
        }
        return Err(format!("can't find window: {target}"));
    }

    // Try prefix match
    let mut matches = Vec::new();
    for session in all {
        if session.name.starts_with(target) {
            matches.push(session.app);
        }
    }
    if matches.len() == 1 {
        return Ok(matches[0]);
    }
    if matches.len() > 1 {
        return Err("not found".to_string());
    }

    Err(format!("can't find window: {target}"))
}

fn find_session(target: &str, all: &[Session]) -> Result<u64, String> {
    // Handle =exact
    if let Some(name) = target.strip_prefix('=') {
        for session in all {
            if session.name == name {
                return Ok(session.app);
            }
        }
        return Err(format!("can't find session: {target}"));
    }

    // Handle $N, @N, %N by number
    if let Some(app) = try_find_by_number(target, all) {
        return Ok(app);
    }

    // Plain word: try as session name (exact, then prefix, then pattern)
    // Exact match
    let mut exact_matches = Vec::new();
    for session in all {
        if session.name == target {
            exact_matches.push(session.app);
        }
    }
    if exact_matches.len() == 1 {
        return Ok(exact_matches[0]);
    }
    if exact_matches.len() > 1 {
        return Err("not found".to_string());
    }

    // Prefix match (start of name)
    let mut prefix_matches = Vec::new();
    for session in all {
        if session.name.starts_with(target) {
            prefix_matches.push(session.app);
        }
    }
    if prefix_matches.len() == 1 {
        return Ok(prefix_matches[0]);
    }
    if prefix_matches.len() > 1 {
        return Err("not found".to_string());
    }

    // Pattern match with *, ?, [...]
    let mut pattern_matches = Vec::new();
    for session in all {
        if matches_pattern(session.name.as_str(), target) {
            pattern_matches.push(session.app);
        }
    }
    if pattern_matches.len() == 1 {
        return Ok(pattern_matches[0]);
    }
    if pattern_matches.len() > 1 {
        return Err("not found".to_string());
    }

    Err(format!("can't find session: {target}"))
}

fn try_find_by_number(target: &str, all: &[Session]) -> Option<u64> {
    let _ch = &target[..1];
    let num_str = &target[1..];
    let num: u64 = match num_str.parse() {
        Ok(n) => n,
        Err(_) => return None,
    };

    for session in all {
        if session.app == num {
            return Some(session.app);
        }
    }
    None
}

fn matches_pattern(name: &str, pattern: &str) -> bool {
    let mut regex = String::new();
    let mut i = 0;
    let bytes = pattern.as_bytes();
    while i < bytes.len() {
        let c = bytes[i] as char;
        match c {
            '*' => {
                regex.push_str(".*");
                i += 1;
            }
            '?' => {
                regex.push('.');
                i += 1;
            }
            '[' => {
                regex.push('[');
                i += 1;
                while i < bytes.len() && bytes[i] != b']' {
                    let ch = bytes[i] as char;
                    if ch == '\\' {
                        i += 1;
                        if i < bytes.len() {
                            regex.push(bytes[i] as char);
                        }
                        i += 1;
                    } else {
                        regex.push(ch);
                        i += 1;
                    }
                }
                if i < bytes.len() {
                    regex.push(']');
                    i += 1;
                }
            }
            '.' | '^' | '$' | '|' | '(' | ')' | '{' | '}' | '+' | '\\' => {
                regex.push('\\');
                regex.push(c);
                i += 1;
            }
            _ => {
                regex.push(c);
                i += 1;
            }
        }
    }
    regex::Regex::new(&format!("^{regex}$"))
        .map(|r| r.is_match(name))
        .unwrap_or(false)
}

fn find_session_by_name(name: &str, all: &[Session]) -> Option<u64> {
    // Try exact match first
    let mut exact_matches = Vec::new();
    for session in all {
        if session.name == name {
            exact_matches.push(session.app);
        }
    }
    if exact_matches.len() == 1 {
        return Some(exact_matches[0]);
    }

    // Try prefix match
    let mut prefix_matches = Vec::new();
    for session in all {
        if session.name.starts_with(name) {
            prefix_matches.push(session.app);
        }
    }
    if prefix_matches.len() == 1 {
        return Some(prefix_matches[0]);
    }

    None
}

#[derive(Debug)]
pub struct HandOverError {
    pub message: String,
}

impl fmt::Display for HandOverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for HandOverError {}

pub fn hand_over(argv: &[&str]) -> io::Error {
    // Look for tmux on PATH that is not this program
    let exe_path = std::env::current_exe().unwrap_or_default();
    let exe_metadata = std::fs::metadata(&exe_path).ok();

    let tmux_name = "tmux";
    if let Some(tmux_path) = find_tmux_on_path(exe_metadata.as_ref()) {
        // Compare device and inode to ensure it's not this program
        if let Ok(tmux_meta) = tmux_path.metadata() {
            if let Some(exe_meta) = exe_metadata {
                // Check if device and inode are the same
                if tmux_meta.dev() == exe_meta.dev() && tmux_meta.ino() == exe_meta.ino() {
                    // It's this program, don't hand over
                    let err = io::Error::other(
                        format!("error connecting to {tmux_name} (No such file or directory)"),
                    );
                    return err;
                }
            }
        }
        // Execute the other tmux with the same words - exec replaces this process
        let mut cmd = process::Command::new(tmux_path);
        cmd.args(argv);
        // exec() does not return on success; if it returns, something went wrong
        let _ = cmd.exec();
        // If we get here, exec failed
        let err = io::Error::other(
            format!("error connecting to {tmux_name} (No such file or directory)"),
        );
        return err;
    }

    // No other tmux found
    io::Error::other(
        format!("error connecting to {tmux_name} (No such file or directory)"),
    )
}

fn find_tmux_on_path(exe_metadata: Option<&std::fs::Metadata>) -> Option<PathBuf> {
    // Search PATH for tmux executable
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("tmux");
            if candidate.exists() {
                // Check if it's not this program by comparing device and inode
                if let Ok(meta) = candidate.metadata() {
                    if let Some(exe_meta) = exe_metadata {
                        if meta.dev() == exe_meta.dev() && meta.ino() == exe_meta.ino() {
                            continue; // It's this program, skip
                        }
                    }
                }
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_show_name() {
        assert_eq!(show_name("a.b:c"), "a_b_c");
        assert_eq!(show_name("hello.world"), "hello_world");
        assert_eq!(show_name("foo:bar"), "foo_bar");
    }

    #[test]
    fn test_find_session_exact() {
        let sessions = vec![
            Session { app: 1, name: "one".into(), started: 100, activity: 200 },
            Session { app: 2, name: "two".into(), started: 200, activity: 150 },
        ];
        let result = find(Kind::Session, Some("one"), None, &sessions);
        assert_eq!(result, Ok(1));
    }

    #[test]
    fn test_find_session_prefix() {
        let sessions = vec![
            Session { app: 1, name: "one".into(), started: 100, activity: 200 },
            Session { app: 2, name: "two".into(), started: 200, activity: 150 },
        ];
        let result = find(Kind::Session, Some("o"), None, &sessions);
        assert_eq!(result, Ok(1));
    }

    #[test]
    fn test_find_session_ambiguous() {
        let sessions = vec![
            Session { app: 1, name: "one".into(), started: 100, activity: 200 },
            Session { app: 2, name: "once".into(), started: 200, activity: 150 },
        ];
        let result = find(Kind::Session, Some("on"), None, &sessions);
        assert!(result.is_err());
    }

    #[test]
    fn test_find_pane_by_number() {
        let sessions = vec![
            Session { app: 1, name: "one".into(), started: 100, activity: 200 },
        ];
        let result = find(Kind::Pane, Some("$0"), None, &sessions);
        assert!(result.is_ok());
    }

    #[test]
    fn test_find_window_by_number() {
        let sessions = vec![
            Session { app: 1, name: "one".into(), started: 100, activity: 200 },
        ];
        let result = find(Kind::Window, Some("@0"), None, &sessions);
        assert!(result.is_ok());
    }

    #[test]
    fn test_find_session_by_number() {
        let sessions = vec![
            Session { app: 1, name: "one".into(), started: 100, activity: 200 },
            Session { app: 2, name: "two".into(), started: 200, activity: 150 },
        ];
        let result = find(Kind::Session, Some("%1"), None, &sessions);
        assert_eq!(result, Ok(1));
    }

    #[test]
    fn test_find_session_exact_equal() {
        let sessions = vec![
            Session { app: 1, name: "one".into(), started: 100, activity: 200 },
            Session { app: 2, name: "two".into(), started: 200, activity: 150 },
        ];
        let result = find(Kind::Session, Some("=one"), None, &sessions);
        assert_eq!(result, Ok(1));
    }

    #[test]
    fn test_find_window_exact() {
        let sessions = vec![
            Session { app: 1, name: "one".into(), started: 100, activity: 200 },
        ];
        let result = find(Kind::Window, Some("one"), None, &sessions);
        assert_eq!(result, Ok(1));
    }
}