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

/// One hosted app as a target sees it (see `pslist::app_targets`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppRef {
    pub id: u64,
    /// The name it was launched under; never changes.
    pub launch_name: String,
    /// What `tuiui ps --json` reports as `name`; may follow the app's title.
    pub name: String,
    pub alive: bool,
}

/// Whether `name` could be read as an app id, so it can never be a name.
pub fn reads_as_id(name: &str) -> bool {
    name.parse::<u64>().is_ok() || (!name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()))
}

/// The app list names an ended app for a while: it never competes with a
/// running one.
fn live_first(found: &mut Vec<&AppRef>) {
    if found.iter().any(|a| a.alive) {
        found.retain(|a| a.alive);
    }
}

/// Resolve `target` against `apps`. Rules, in order:
/// 1. a target that parses as a u64 is an id, even if an app is named "5";
/// 2. a launch name wins over every current name, so no app can take another
///    app's address by setting its title. A running app comes before exited
///    ones with the same launch name; if several are left, the one whose
///    current name is also `target` wins, else they are ambiguous;
/// 3. else an exact current name (several: ambiguous);
/// 4. else a unique case-insensitive prefix of either name;
/// 5. no match is `NoMatch`, several prefix matches are `Ambiguous`.
pub fn resolve_app(target: &str, apps: &[AppRef]) -> Result<u64, TargetError> {
    // An empty target would prefix-match every name; never guess.
    if target.trim().is_empty() {
        return Err(TargetError::Ambiguous(String::from("\"\""), apps.iter().map(|a| a.id).collect()));
    }
    if let Ok(id) = target.parse::<u64>() {
        return Ok(id);
    }
    let pick = |found: &[&AppRef]| match found {
        [] => None,
        [one] => Some(Ok(one.id)),
        _ => Some(Err(TargetError::Ambiguous(target.to_string(), found.iter().map(|a| a.id).collect()))),
    };
    let mut launched: Vec<&AppRef> = apps.iter().filter(|a| a.launch_name == target).collect();
    live_first(&mut launched);
    let named: Vec<&AppRef> = launched.iter().copied().filter(|a| a.name == target).collect();
    if let [one] = named.as_slice() {
        return Ok(one.id);
    }
    if let Some(r) = pick(&launched) {
        return r;
    }
    let mut exact: Vec<&AppRef> = apps.iter().filter(|a| a.name == target).collect();
    live_first(&mut exact);
    if let Some(r) = pick(&exact) {
        return r;
    }
    let want = target.to_lowercase();
    let starts = |n: &str| n.to_lowercase().starts_with(&want);
    let mut prefix: Vec<&AppRef> = apps.iter().filter(|a| starts(&a.launch_name) || starts(&a.name)).collect();
    live_first(&mut prefix);
    pick(&prefix).unwrap_or_else(|| Err(TargetError::NoMatch(target.to_string())))
}
