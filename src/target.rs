//! App targets for the scripting CLI: resolve what the user typed (an id or a
//! name, like a tmux target) to an app id. Pure, so every command shares one
//! set of rules and they can be tested without an apphost.

use std::fmt;

/// Why a target did not resolve to exactly one app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    /// No app has that name (exit 1).
    NoMatch(String),
    /// Several apps match; the ids are listed in roster order (exit 2).
    Ambiguous(String, Vec<u64>),
}

impl TargetError {
    /// The process exit code for this error.
    pub fn exit_code(&self) -> i32 {
        match self {
            TargetError::NoMatch(_) => 1,
            TargetError::Ambiguous(..) => 2,
        }
    }
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TargetError::NoMatch(t) => write!(f, "tuiui: no app named {t} (see tuiui ps)"),
            TargetError::Ambiguous(t, ids) => {
                let ids: Vec<String> = ids.iter().map(u64::to_string).collect();
                write!(f, "tuiui: {t} matches apps {}; use an id", ids.join(", "))
            }
        }
    }
}

/// Resolve `target` against `apps` (`(id, name)`, the name being what
/// `tuiui ps --json` reports). Rules, in order:
/// 1. a target that parses as a u64 is an id, even if an app is named "5";
/// 2. an exact name match wins (several with the same name: ambiguous);
/// 3. else a unique case-insensitive prefix of a name wins;
/// 4. no match is `NoMatch`, several prefix matches are `Ambiguous`.
pub fn resolve_app(target: &str, apps: &[(u64, String)]) -> Result<u64, TargetError> {
    // An empty target would prefix-match every name; never guess.
    if target.trim().is_empty() {
        return Err(TargetError::Ambiguous(String::from("\"\""), apps.iter().map(|(i, _)| *i).collect()));
    }
    if let Ok(id) = target.parse::<u64>() {
        return Ok(id);
    }
    let pick = |ids: Vec<u64>| match ids.as_slice() {
        [] => None,
        [one] => Some(Ok(*one)),
        _ => Some(Err(TargetError::Ambiguous(target.to_string(), ids))),
    };
    let exact: Vec<u64> = apps.iter().filter(|(_, n)| n == target).map(|(i, _)| *i).collect();
    if let Some(r) = pick(exact) {
        return r;
    }
    let want = target.to_lowercase();
    let prefix: Vec<u64> =
        apps.iter().filter(|(_, n)| n.to_lowercase().starts_with(&want)).map(|(i, _)| *i).collect();
    pick(prefix).unwrap_or_else(|| Err(TargetError::NoMatch(target.to_string())))
}
