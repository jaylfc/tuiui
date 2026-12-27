//! Finding the session, window or pane named by a target.
//!
//! One tuiui app is session `$N`, window `@N` and pane `%N`; the window and
//! pane index is 0. [`find`] reads a tmux target the way tmux 3.5a reads one
//! and answers with the app number, or with the error text tmux prints. It is
//! pure: no sockets, no files, no environment.

use std::ffi::CString;
use std::fmt;
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub app: u64,
    pub name: String,
    pub started: u64,
    pub activity: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Session,
    Window,
    Pane,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::Session => "session",
            Kind::Window => "window",
            Kind::Pane => "pane",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.word())
    }
}

/// The app of the default target: `own_pane` when it is in `all`, else the
/// newest `activity`, equal activity going to the higher app number. An empty
/// list has no current target. App 0 is an ordinary app.
fn default_target(own_pane: Option<u64>, all: &[Session]) -> Result<u64, String> {
    if let Some(pane) = own_pane {
        if all.iter().any(|s| s.app == pane) {
            return Ok(pane);
        }
    }
    all.iter()
        .max_by(|a, b| a.activity.cmp(&b.activity).then(a.app.cmp(&b.app)))
        .map(|s| s.app)
        .ok_or_else(|| "no current target".to_string())
}

/// A locale in which the C library reads text as UTF-8, asked for in the order
/// tmux asks: `en_US.UTF-8`, `C.UTF-8`, the user's own. Null when there is none.
fn utf8_locale() -> libc::locale_t {
    // Kept as a number, a pointer is not `Sync`. It is made once, never freed.
    static LOCALE: OnceLock<usize> = OnceLock::new();
    *LOCALE.get_or_init(|| {
        [c"en_US.UTF-8", c"C.UTF-8", c""]
            .into_iter()
            // safety: the name is a C string, and no locale is given to change.
            .map(|name| unsafe {
                libc::newlocale(libc::LC_CTYPE_MASK, name.as_ptr(), std::ptr::null_mut()) as usize
            })
            .find(|locale| *locale != 0)
            .unwrap_or(0)
    }) as libc::locale_t
}

/// `libc::fnmatch` with flags 0, reading characters and not bytes: the locale
/// is set for this thread alone and put back after the call. A text with a NUL byte does not match: the C
/// string would end at the NUL and answer for another text.
fn fnmatch_pattern(pattern: &str, name: &str) -> bool {
    if pattern.contains('\0') || name.contains('\0') {
        return false;
    }
    let Ok(pat) = CString::new(pattern) else {
        return false;
    };
    let Ok(text) = CString::new(name) else {
        return false;
    };
    let locale = utf8_locale();
    // safety: both texts are C strings; the locale is null, which changes
    // nothing, or lives as long as the program.
    let rc = unsafe {
        let before = libc::uselocale(locale);
        let rc = libc::fnmatch(pat.as_ptr(), text.as_ptr(), 0);
        libc::uselocale(before);
        rc
    };
    rc == 0
}

/// One step of the session name match: `None` when no session answers it and
/// the next step is asked, `Some(Some(app))` when exactly one does, and
/// `Some(None)` when several do. Several hits end the search as not found,
/// with the ordinary error text, never the text "not found".
fn one_hit(mut hits: impl Iterator<Item = u64>) -> Option<Option<u64>> {
    let first = hits.next()?;
    Some(if hits.next().is_some() { None } else { Some(first) })
}

/// A session name: exact, then start of a name, then pattern; with `exact`
/// only the first. After a `$` only the number of an app in `all` is read,
/// also when a session has that very name.
fn session_match(name: &str, exact: bool, all: &[Session]) -> Option<u64> {
    if let Some(number) = name.strip_prefix('$') {
        return number_in(number, all);
    }
    if let Some(end) = one_hit(all.iter().filter(|s| s.name == name).map(|s| s.app)) {
        return end;
    }
    if exact {
        return None;
    }
    if let Some(end) = one_hit(all.iter().filter(|s| s.name.starts_with(name)).map(|s| s.app)) {
        return end;
    }
    one_hit(all.iter().filter(|s| fnmatch_pattern(name, &s.name)).map(|s| s.app)).flatten()
}

/// A number the way C reads one: `0`, `00`, ` 0`, `-0`, nothing after it.
fn c_number(text: &str) -> Option<i64> {
    text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']).parse().ok()
}

/// The number of an app that is in `all`.
fn number_in(number: &str, all: &[Session]) -> Option<u64> {
    let app = u64::try_from(c_number(number)?).ok()?;
    all.iter().any(|s| s.app == app).then_some(app)
}

/// The text without one leading `=`, and whether there was one.
fn strip_equals(text: &str) -> (&str, bool) {
    match text.strip_prefix('=') {
        Some(rest) => (rest, true),
        None => (text, false),
    }
}

/// The short sign tmux reads for a name in braces, for windows and for panes.
/// The error text shows the sign, as tmux does.
fn window_sign(part: &str) -> &str {
    match part {
        "{start}" => "^",
        "{end}" => "$",
        _ => pane_sign(part),
    }
}

fn pane_sign(part: &str) -> &str {
    match part {
        "{last}" => "!",
        "{next}" => "+",
        "{previous}" => "-",
        _ => part,
    }
}

/// The index 0, see [`c_number`].
fn is_zero(part: &str) -> bool {
    c_number(part) == Some(0)
}

/// A step to the next or the previous one, `+`, `-2`: an app has one window
/// and one pane, so every step ends where it started. tmux reads what is no
/// number after the sign as no step.
fn is_step(part: &str) -> bool {
    part.starts_with(['+', '-'])
}

/// Whether `part` is the only window of a session: empty, index 0, a step, or
/// the first or last one. After a `=` only an index is read.
fn is_only_window(part: &str, exact: bool) -> bool {
    if exact {
        return part.is_empty() || (is_zero(part) && !is_step(part));
    }
    part.is_empty() || is_zero(part) || is_step(part) || part == "^" || part == "$"
}

/// Whether `part` is the only pane of a window: empty, index 0, a step, or a
/// place in the window, with or without braces.
fn is_only_pane(part: &str) -> bool {
    const PLACES: [&str; 8] =
        ["top", "bottom", "left", "right", "top-left", "top-right", "bottom-left", "bottom-right"];
    let braced = part.strip_prefix('{').and_then(|p| p.strip_suffix('}'));
    part.is_empty()
        || is_zero(part)
        || is_step(part)
        || PLACES.iter().any(|p| part.eq_ignore_ascii_case(p) || braced == Some(*p))
}

/// A window that is named without a session, as `one`, `@1`, or the `one` of
/// `one.0`: what [`is_only_window`] takes is the window of the default target,
/// `@N` an app, and anything else is read as a session name, whose window it
/// is. A leading `=` does not make that name exact, tmux leaves it out.
fn find_window(window: &str, own_pane: Option<u64>, all: &[Session]) -> Result<u64, String> {
    let (window, exact) = strip_equals(window);
    let window = window_sign(window);
    if is_only_window(window, exact) {
        return default_target(own_pane, all);
    }
    let hit = match window.strip_prefix('@') {
        Some(number) => number_in(number, all),
        None => session_match(window, false, all),
    };
    hit.ok_or_else(|| format!("can't find window: {window}"))
}

/// Whether `part` is the number of `app` after `sign`.
fn is_number_of(part: &str, sign: char, app: u64) -> bool {
    part.strip_prefix(sign).and_then(c_number).and_then(|n| u64::try_from(n).ok()) == Some(app)
}

/// A target with `:` or `.`: the session part before the first `:`, the window
/// part up to the first `.`, the pane part after it. An empty session part is
/// the default. Without a `:` there is no session part, and the window part
/// may name a session, as in `one.0`.
fn find_parts(target: &str, own_pane: Option<u64>, all: &[Session]) -> Result<u64, String> {
    let (session, rest) = match target.split_once(':') {
        Some((before, after)) => (Some(before), after),
        None => (None, target),
    };
    let (window, pane) = rest.split_once('.').unwrap_or((rest, ""));
    let app = match session {
        Some(part) => {
            let (name, exact) = strip_equals(part);
            let app = if name.is_empty() {
                default_target(own_pane, all)?
            } else {
                session_match(name, exact, all)
                    .ok_or_else(|| format!("can't find session: {name}"))?
            };
            let (window, exact) = strip_equals(window);
            let window = window_sign(window);
            if !is_only_window(window, exact) && !is_number_of(window, '@', app) {
                return Err(format!("can't find window: {window}"));
            }
            app
        }
        None => find_window(window, own_pane, all)?,
    };
    let pane = pane_sign(pane);
    if !is_only_pane(pane) && !is_number_of(pane, '%', app) {
        return Err(format!("can't find pane: {pane}"));
    }
    Ok(app)
}

/// Find the app a tmux target names, as tmux 3.5a finds it:
///
/// 1. None or empty: the default target.
/// 2. `=` or `{mouse}`: `no mouse target`.
/// 3. With `:` or `.`: session, window and pane parts.
/// 4. `$N`, `@N` or `%N`: the app `N` for every [`Kind`]; the first character
///    decides the error text.
/// 5. One plain word: a session name. A window or pane index, step or place
///    (`0`, `+`, `^`, `{top}`) is the default for those two kinds, also when a
///    session has that name.
pub fn find(
    kind: Kind,
    target: Option<&str>,
    own_pane: Option<u64>,
    all: &[Session],
) -> Result<u64, String> {
    let target = target.unwrap_or("");
    if target.is_empty() {
        return default_target(own_pane, all);
    }
    if target == "=" || target == "{mouse}" {
        return Err("no mouse target".to_string());
    }
    if target.contains([':', '.']) {
        return find_parts(target, own_pane, all);
    }
    for (sign, word) in [('$', "session"), ('@', "window"), ('%', "pane")] {
        if let Some(number) = target.strip_prefix(sign) {
            return number_in(number, all).ok_or_else(|| format!("can't find {word}: {target}"));
        }
    }
    match kind {
        Kind::Session => {
            let (name, exact) = strip_equals(target);
            session_match(name, exact, all).ok_or_else(|| format!("can't find session: {name}"))
        }
        Kind::Window => find_window(target, own_pane, all),
        // A pane takes no `=`. A word that is no pane is tried as a window.
        Kind::Pane => {
            let target = pane_sign(target);
            if is_only_pane(target) || is_only_window(target, false) {
                return default_target(own_pane, all);
            }
            let hit = if target.starts_with('=') { None } else { session_match(target, false, all) };
            hit.ok_or_else(|| format!("can't find pane: {target}"))
        }
    }
}

/// The name a session shows: `.` and `:` become `_`.
pub fn show_name(launch_name: &str) -> String {
    launch_name
        .chars()
        .map(|c| match c {
            '.' => '_',
            ':' => '_',
            _ => c,
        })
        .collect()
}

/// The name every app shows, with no two alike. The input is `(app, started,
/// launch name)`, sorted by `started` and then by `app`. The oldest keeps its
/// name, the others take the next free one of `_2`, `_3` and so on. A name
/// somebody really has is not given away, even when the app that has it has
/// not been reached yet.
pub fn unique_names(apps: &[(u64, u64, String)]) -> Vec<(u64, String)> {
    let mut order: Vec<&(u64, u64, String)> = apps.iter().collect();
    order.sort_by_key(|(app, started, _)| (*started, *app));
    let bases: Vec<String> = order.iter().map(|(_, _, name)| show_name(name)).collect();
    let held: Vec<&str> = bases.iter().map(String::as_str).collect();
    let mut taken: Vec<String> = Vec::with_capacity(apps.len());
    let mut out = Vec::with_capacity(apps.len());
    for (i, (app, _, _)) in order.iter().enumerate() {
        let base = &bases[i];
        let name = if i == 0 {
            base.clone()
        } else {
            let mut candidate = base.clone();
            let mut n = 1;
            loop {
                let given_away = taken.contains(&candidate);
                let really_held = candidate != *base && held.contains(&candidate.as_str());
                if !given_away && !really_held {
                    break;
                }
                n += 1;
                candidate = format!("{base}_{n}");
            }
            candidate
        };
        taken.push(name.clone());
        out.push((*app, name));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sessions of the card's table: one (0), once (1), a/b (2), é (3),
    /// and the default is 3, the newest activity.
    fn sessions() -> Vec<Session> {
        vec![
            Session { app: 0, name: "one".into(), started: 100, activity: 10 },
            Session { app: 1, name: "once".into(), started: 200, activity: 20 },
            Session { app: 2, name: "a/b".into(), started: 300, activity: 30 },
            Session { app: 3, name: "é".into(), started: 400, activity: 40 },
        ]
    }

    const KINDS: [Kind; 3] = [Kind::Session, Kind::Window, Kind::Pane];

    /// Every line of the card's table, for all three kinds.
    #[test]
    fn the_card_table_for_every_kind() {
        let all = sessions();
        let found_zero = [
            "$0", "@0", "%0", "one", "one:", "one:0", "one:0.0", "one:@0", "one:.0", "=one:0",
            "=one:0.0", "[o]ne", "[!a]ne",
        ];
        for target in found_zero {
            for kind in KINDS {
                assert_eq!(
                    find(kind, Some(target), None, &all),
                    Ok(0),
                    "target {target:?} kind {kind}"
                );
            }
        }
        for kind in KINDS {
            assert_eq!(find(kind, Some("a?b"), None, &all), Ok(2), "kind {kind}");
        }
        let found_three = ["é", "", ":", ".", ":0", ":.0", ".0"];
        for target in found_three {
            for kind in KINDS {
                assert_eq!(
                    find(kind, Some(target), None, &all),
                    Ok(3),
                    "target {target:?} kind {kind}"
                );
            }
        }
        let errors = [
            ("$9", "can't find session: $9"),
            ("@9", "can't find window: @9"),
            ("%9", "can't find pane: %9"),
            ("one:5", "can't find window: 5"),
            (":5", "can't find window: 5"),
            ("one:@1", "can't find window: @1"),
            ("one:0.5", "can't find pane: 5"),
            ("one:.5", "can't find pane: 5"),
            (".5", "can't find pane: 5"),
            ("nope:0", "can't find session: nope"),
        ];
        for (target, want) in errors {
            for kind in KINDS {
                assert_eq!(
                    find(kind, Some(target), None, &all),
                    Err(want.to_string()),
                    "target {target:?} kind {kind}"
                );
            }
        }
        for target in ["x1", "on", "on*", "nope", "èx"] {
            for kind in KINDS {
                assert_eq!(
                    find(kind, Some(target), None, &all),
                    Err(format!("can't find {}: {target}", kind.word())),
                    "target {target:?} kind {kind}"
                );
            }
        }
        for kind in KINDS {
            assert_eq!(
                find(kind, Some("=one"), None, &all),
                if kind == Kind::Pane {
                    Err("can't find pane: =one".to_string())
                } else {
                    Ok(0)
                },
                "kind {kind}"
            );
            assert_eq!(
                find(kind, Some("=on"), None, &all),
                match kind {
                    Kind::Session => Err("can't find session: on".to_string()),
                    Kind::Window => Err("can't find window: on".to_string()),
                    Kind::Pane => Err("can't find pane: =on".to_string()),
                },
                "kind {kind}"
            );
            assert_eq!(
                find(kind, Some("="), None, &all),
                Err("no mouse target".to_string())
            );
            assert_eq!(
                find(kind, Some("{mouse}"), None, &all),
                Err("no mouse target".to_string())
            );
        }
    }

    /// The table is the test: it checks 13 + 1 + 7 + 10 + 5 targets on three
    /// kinds, so an empty list would leave it with nothing to check.
    #[test]
    fn the_table_is_not_empty() {
        let all = sessions();
        assert_eq!(all.len(), 4);
        assert_eq!(KINDS.len(), 3);
        assert_eq!(find(Kind::Session, None, None, &all), Ok(3));
    }

    #[test]
    fn the_default_target_rules() {
        let all = sessions();
        // own_pane in the list wins, app 0 is an ordinary app.
        assert_eq!(find(Kind::Session, None, Some(0), &all), Ok(0));
        assert_eq!(find(Kind::Window, None, Some(2), &all), Ok(2));
        // own_pane not in the list: the newest activity.
        assert_eq!(find(Kind::Session, None, Some(9), &all), Ok(3));
        // equal activity: the higher app number.
        let tied = vec![
            Session { app: 1, name: "a".into(), started: 0, activity: 5 },
            Session { app: 4, name: "b".into(), started: 0, activity: 5 },
        ];
        assert_eq!(find(Kind::Session, None, None, &tied), Ok(4));
        // an empty list has no current target.
        assert_eq!(find(Kind::Session, None, None, &[]), Err("no current target".to_string()));
        assert_eq!(find(Kind::Pane, None, Some(0), &[]), Err("no current target".to_string()));
        // $0 with an empty list is the error of the first character.
        assert_eq!(
            find(Kind::Window, Some("$0"), None, &[]),
            Err("can't find session: $0".to_string())
        );
        assert_eq!(
            find(Kind::Session, Some("@0"), None, &[]),
            Err("can't find window: @0".to_string())
        );
    }

    #[test]
    fn the_first_character_decides_the_error_text() {
        let all = sessions();
        for kind in KINDS {
            assert_eq!(
                find(kind, Some("$x"), None, &all),
                Err("can't find session: $x".to_string()),
                "kind {kind}"
            );
            assert_eq!(
                find(kind, Some("@x"), None, &all),
                Err("can't find window: @x".to_string()),
                "kind {kind}"
            );
            assert_eq!(
                find(kind, Some("%x"), None, &all),
                Err("can't find pane: %x".to_string()),
                "kind {kind}"
            );
        }
    }

    #[test]
    fn the_session_part_accepts_dollar_number() {
        let all = sessions();
        for kind in KINDS {
            assert_eq!(find(kind, Some("$0:0.0"), None, &all), Ok(0), "kind {kind}");
            assert_eq!(
                find(kind, Some("$1:"), None, &all),
                Ok(1),
                "kind {kind}"
            );
            assert_eq!(
                find(kind, Some("$9:0"), None, &all),
                Err("can't find session: $9".to_string()),
                "kind {kind}"
            );
        }
    }

    #[test]
    fn several_hits_are_the_ordinary_error() {
        let all = sessions();
        // "on" is the start of "one" and "once": two hits, the ordinary text.
        for kind in KINDS {
            let err = find(kind, Some("on"), None, &all).unwrap_err();
            assert_eq!(err, format!("can't find {}: on", kind.word()));
            assert_ne!(err, "not found");
        }
        // two sessions with one name: exact has several hits.
        let doubled = vec![
            Session { app: 0, name: "dup".into(), started: 0, activity: 0 },
            Session { app: 1, name: "dup".into(), started: 1, activity: 1 },
        ];
        for kind in KINDS {
            let err = find(kind, Some("dup"), None, &doubled).unwrap_err();
            assert_eq!(err, format!("can't find {}: dup", kind.word()));
            assert_ne!(err, "not found");
        }
    }

    /// More lines measured with tmux 3.5a, sessions one (0), once (1), zed
    /// (2, the default), then three more.
    #[test]
    fn measured_equals_signs_dots_and_numbers() {
        let named = |names: &[&str]| -> Vec<Session> {
            (0..).zip(names).map(|(app, n)| Session { app, name: n.to_string(), started: app, activity: app }).collect()
        };
        let three = named(&["one", "once", "zed"]);
        let six = named(&["one", "once", "zed", "0", "5", "yy"]);
        // target, then the answer as session, as window and as pane target
        let first = [
            ("onc", "once", "once", "once"),
            ("=onc", "session: onc", "once", "pane: =onc"),
            ("=onc*", "session: onc*", "once", "pane: =onc*"),
            ("=[z]ed", "session: [z]ed", "zed", "pane: =[z]ed"),
            ("=nope", "session: nope", "window: nope", "pane: =nope"),
            ("==one", "session: =one", "window: =one", "pane: ==one"),
            ("=$0", "one", "one", "pane: =$0"),
            ("=@0", "session: @0", "one", "pane: =@0"),
            ("0", "session: 0", "zed", "zed"),
            ("=0", "session: 0", "zed", "pane: =0"),
            ("5", "session: 5", "window: 5", "pane: 5"),
        ];
        let second = [
            ("0", "0", "yy", "yy"),
            ("=0", "0", "yy", "pane: =0"),
            ("5", "5", "5", "5"),
            ("=5", "5", "5", "pane: =5"),
        ];
        // the same answer for every kind
        let parts = [
            ("=nope:0", "session: nope"), ("=on:", "session: on"), ("=onc:", "session: onc"),
            ("==one:", "session: =one"), ("=:0", "zed"), ("=$0:", "one"), ("0:", "session: 0"),
            ("one.0", "one"), ("one.", "one"), ("onc.0", "once"), ("=onc.0", "once"),
            ("o*e.0", "window: o*e"), ("on.0", "window: on"), ("nope.0", "window: nope"),
            ("one.5", "pane: 5"), ("one.%0", "one"), ("one.%1", "pane: %1"),
            ("0.0", "zed"), ("=0.0", "zed"), ("5.0", "window: 5"),
            ("@1.0", "once"), ("=@1.0", "once"), ("@1.%1", "once"), ("@9.0", "window: @9"),
            ("$1.0", "once"), ("$9.0", "window: $9"), ("%1.0", "window: %1"),
            (":one", "window: one"), (":one.0", "window: one"), ("zed:one", "window: one"),
            (":=one", "window: one"), (":$0", "window: $0"), ("one:=0", "one"),
            ("%1:", "session: %1"), ("@1:", "session: @1"), ("@1:0", "session: @1"),
        ];
        let parts_of_six = [("0:", "0"), ("5:", "5"), ("5.0", "5"), ("0.0", "yy"), (":5", "window: 5"), ("0:0.0", "0")];
        let check = |all: &[Session], kind: Kind, target: &str, want: &str| {
            let got = match find(kind, Some(target), None, all) {
                Ok(app) => all[app as usize].name.clone(),
                Err(text) => text.strip_prefix("can't find ").expect("the ordinary text").to_string(),
            };
            assert_eq!(got, want, "target {target:?} kind {kind}");
        };
        for (all, lines) in [(&three, &first[..]), (&six, &second[..])] {
            for (target, session, window, pane) in lines {
                check(all, Kind::Session, target, session);
                check(all, Kind::Window, target, window);
                check(all, Kind::Pane, target, pane);
            }
        }
        for (all, lines) in [(&three, &parts[..]), (&six, &parts_of_six[..])] {
            for (target, want) in lines {
                for kind in KINDS {
                    check(all, kind, target, want);
                }
            }
        }
    }

    /// After a `$` only an id is read, never a name, also when a session has
    /// that very name. Measured with tmux 3.5a: sessions $9 (0), other (1),
    /// $x (2, the default).
    #[test]
    fn measured_names_with_a_dollar_sign_are_no_names() {
        let all: Vec<Session> = (0..)
            .zip(["$9", "other", "$x"])
            .map(|(app, n)| Session { app, name: n.into(), started: app, activity: app })
            .collect();
        let lines = [
            ("$9", Err("session: $9")), ("$9:", Err("session: $9")), ("$9:0", Err("session: $9")),
            ("$9:0.0", Err("session: $9")), ("=$9:0", Err("session: $9")), ("$9*:0", Err("session: $9*")),
            ("$x", Err("session: $x")), ("$x:0", Err("session: $x")), ("=$x:0", Err("session: $x")),
            ("$:0", Err("session: $")), ("$9.0", Err("window: $9")), ("=$x.0", Err("window: $x")),
            ("$0", Ok(0)), ("$0:", Ok(0)), ("=$0:0", Ok(0)), ("$0.0", Ok(0)), ("$1:", Ok(1)), ("$.0", Ok(2)),
        ];
        for (target, want) in lines {
            for kind in KINDS {
                let want = want.map_err(|text| format!("can't find {text}"));
                assert_eq!(find(kind, Some(target), None, &all), want, "target {target:?} kind {kind}");
            }
        }
        // `=` with nothing after the name: every kind has its own text.
        for (kind, text) in [(Kind::Session, "session: $x"), (Kind::Window, "window: $x"), (Kind::Pane, "pane: =$x")] {
            assert_eq!(find(kind, Some("=$x"), None, &all), Err(format!("can't find {text}")));
        }
    }

    /// Every way to say "the only window" and "the only pane", measured with
    /// tmux 3.5a: sessions one (0), once (1), zed (2, the default).
    #[test]
    fn measured_index_step_and_place_spellings() {
        let all: Vec<Session> = (0..)
            .zip(["one", "once", "zed"])
            .map(|(app, n)| Session { app, name: n.into(), started: app, activity: app })
            .collect();
        let ok = |kind: Kind, target: &str, app: u64| {
            assert_eq!(find(kind, Some(target), None, &all), Ok(app), "target {target:?} kind {kind}");
        };
        let no = |kind: Kind, target: &str, want: &str| {
            let want = Err(format!("can't find {want}"));
            assert_eq!(find(kind, Some(target), None, &all), want, "target {target:?} kind {kind}");
        };
        let steps = ["+", "-", "+0", "-0", "+1", "-1", "+7", "+x", "-x", "{next}", "{previous}"];
        let places = ["{top}", "top", "TOP", "{bottom}", "{left}", "{right}", "top-left", "{bottom-right}"];
        for part in ["00", " 0"].iter().chain(&steps) {
            for kind in KINDS {
                ok(kind, &format!("one:{part}"), 0);
                ok(kind, &format!("one:0.{part}"), 0);
                ok(kind, &format!("one.{part}"), 0);
                ok(kind, &format!("{part}.0"), 2);
            }
            ok(Kind::Window, part, 2);
            ok(Kind::Pane, part, 2);
            no(Kind::Session, part, &format!("session: {part}"));
        }
        for part in ["^", "$", "{start}", "{end}"] {
            for kind in KINDS {
                ok(kind, &format!("one:{part}"), 0);
                ok(kind, &format!("{part}.0"), 2);
                no(kind, &format!("one:0.{part}"), &format!("pane: {part}"));
            }
        }
        for part in places {
            for kind in KINDS {
                ok(kind, &format!("one:0.{part}"), 0);
                no(kind, &format!("one:{part}"), &format!("window: {part}"));
            }
            ok(Kind::Pane, part, 2);
            no(Kind::Window, part, &format!("window: {part}"));
        }
        for part in ["!", "^x", "01", "{x}", "{next}1", "0x0", "0 "] {
            for kind in KINDS {
                no(kind, &format!("one:{part}"), &format!("window: {part}"));
                no(kind, &format!("one:0.{part}"), &format!("pane: {part}"));
            }
            no(Kind::Window, part, &format!("window: {part}"));
            no(Kind::Pane, part, &format!("pane: {part}"));
        }
        for kind in KINDS {
            // After a `=` a window is an index and nothing else.
            for part in ["00", " 0"] {
                ok(kind, &format!("one:={part}"), 0);
                ok(kind, &format!("={part}.0"), 2);
            }
            for (part, sign) in [("+", "+"), ("-1", "-1"), ("^", "^"), ("$", "$"), ("{end}", "$"), ("{next}", "+")] {
                no(kind, &format!("one:={part}"), &format!("window: {sign}"));
                no(kind, &format!("={part}.0"), &format!("window: {sign}"));
                no(kind, &format!("one:0.={part}"), &format!("pane: ={part}"));
            }
            no(kind, "one:{last}", "window: !");
            no(kind, "one:0.{last}", "pane: !");
            no(kind, "one:0.{up-of}", "pane: {up-of}");
            no(kind, "$", "session: $");
        }
        ok(Kind::Window, "{start}", 2);
        no(Kind::Pane, "{start}", "pane: {start}");
        ok(Kind::Pane, "^", 2);
        no(Kind::Pane, "{last}", "pane: !");
        no(Kind::Pane, "=+", "pane: =+");
    }

    /// `a?` is the start of two names, so the search ends there, although as a
    /// pattern it would match `ab` alone.
    #[test]
    fn several_hits_in_a_step_ask_no_further_step() {
        let all: Vec<Session> = ["a?x", "a?y", "ab"]
            .iter()
            .zip(0..)
            .map(|(name, app)| Session { app, name: name.to_string(), started: app, activity: app })
            .collect();
        for kind in KINDS {
            assert_eq!(
                find(kind, Some("a?"), None, &all),
                Err(format!("can't find {}: a?", kind.word())),
                "kind {kind}"
            );
        }
    }

    /// Patterns read characters, not bytes. Measured with tmux 3.5a.
    #[test]
    fn measured_patterns_with_letters_outside_ascii() {
        let all: Vec<Session> = (0..)
            .zip(["one", "é", "日本x"])
            .map(|(app, n)| Session { app, name: n.into(), started: app, activity: app })
            .collect();
        let lines = [
            ("?", Some(1)), ("[é]", Some(1)), ("[^a]", Some(1)), ("??x", Some(2)),
            ("日*", Some(2)), ("*本x", Some(2)), ("???x", None),
        ];
        for (target, want) in lines {
            for kind in KINDS {
                let want = want.ok_or_else(|| format!("can't find {}: {target}", kind.word()));
                assert_eq!(find(kind, Some(target), None, &all), want, "target {target:?} kind {kind}");
            }
        }
    }

    /// A number after `$`, `@` and `%` is read the way C reads one: blanks
    /// and a sign before it, nothing after it. Measured with tmux 3.5a.
    #[test]
    fn measured_spellings_of_an_id() {
        let all = sessions();
        for target in [
            "$ 0", "$\t0", "$-0", "$+0", "@ 0", "@-0", "% 0", "%-0", "$ 0:", "@ 0.0",
            "one:@ 0", "one:@-0", "one:0.% 0", "one:0.%-0",
        ] {
            for kind in KINDS {
                assert_eq!(find(kind, Some(target), None, &all), Ok(0), "target {target:?} kind {kind}");
            }
        }
        for (target, text) in [
            ("$-1", "session: $-1"), ("$0 ", "session: $0 "), ("$ ", "session: $ "),
            ("@0 ", "window: @0 "), ("%0 ", "pane: %0 "), ("one:0.%0 ", "pane: %0 "),
            ("one:@ 1", "window: @ 1"), ("$99999999999999999999", "session: $99999999999999999999"),
        ] {
            for kind in KINDS {
                assert_eq!(find(kind, Some(target), None, &all), Err(format!("can't find {text}")), "target {target:?} kind {kind}");
            }
        }
    }

    #[test]
    fn a_nul_byte_does_not_match() {
        let all = vec![
            Session { app: 0, name: "x\0y".into(), started: 0, activity: 0 },
            Session { app: 1, name: "plain".into(), started: 1, activity: 1 },
        ];
        // the pattern step does not match a name with a NUL: fnmatch would
        // read the name up to the NUL and answer for another text.
        assert_eq!(
            find(Kind::Session, Some("x*y"), None, &all),
            Err("can't find session: x*y".to_string())
        );
        // a pattern with a NUL matches nothing.
        assert_eq!(
            find(Kind::Session, Some("pl\0ain"), None, &all),
            Err("can't find session: pl\0ain".to_string())
        );
        // exact is string equality, it is no C string: it still answers.
        assert_eq!(find(Kind::Session, Some("x\0y"), None, &all), Ok(0));
    }

    #[test]
    fn show_name_maps_dot_and_colon() {
        assert_eq!(show_name("a.b:c"), "a_b_c");
        assert_eq!(show_name("hello.world"), "hello_world");
        assert_eq!(show_name("foo:bar"), "foo_bar");
        assert_eq!(show_name("a-b"), "a-b");
        assert_eq!(show_name(""), "");
    }

    #[test]
    fn unique_names_keeps_the_oldest_and_moves_the_rest() {
        // the example of the card: a.b, a:b and a_b_2, started in that order.
        let apps = vec![
            (0u64, 100u64, "a.b".to_string()),
            (1u64, 200u64, "a:b".to_string()),
            (2u64, 300u64, "a_b_2".to_string()),
        ];
        let out = unique_names(&apps);
        assert_eq!(
            out,
            vec![
                (0u64, "a_b".to_string()),
                (1u64, "a_b_3".to_string()),
                (2u64, "a_b_2".to_string()),
            ]
        );
        // every result differs.
        let mut names: Vec<&str> = out.iter().map(|(_, n)| n.as_str()).collect();
        names.sort();
        let before = names.len();
        names.dedup();
        assert_eq!(names.len(), before);
    }

    #[test]
    fn unique_names_sorts_by_started_then_app() {
        let apps = vec![
            (2u64, 300u64, "c".to_string()),
            (0u64, 100u64, "a".to_string()),
            (1u64, 200u64, "b".to_string()),
        ];
        let out = unique_names(&apps);
        assert_eq!(
            out,
            vec![
                (0u64, "a".to_string()),
                (1u64, "b".to_string()),
                (2u64, "c".to_string()),
            ]
        );
        // equal started: the lower app first.
        let apps = vec![
            (5u64, 100u64, "x".to_string()),
            (3u64, 100u64, "y".to_string()),
        ];
        let out = unique_names(&apps);
        assert_eq!(out[0], (3u64, "y".to_string()));
        assert_eq!(out[1], (5u64, "x".to_string()));
    }

    #[test]
    fn unique_names_does_not_give_away_a_real_name() {
        // bases x, x_2 and x: the middle one really has x_2.
        let apps = vec![
            (0u64, 100u64, "x".to_string()),
            (1u64, 200u64, "x_2".to_string()),
            (2u64, 300u64, "x".to_string()),
        ];
        let out = unique_names(&apps);
        assert_eq!(
            out,
            vec![
                (0u64, "x".to_string()),
                (1u64, "x_2".to_string()),
                (2u64, "x_3".to_string()),
            ]
        );
    }

    #[test]
    fn unique_names_on_one_and_no_app() {
        let apps = vec![(7u64, 1u64, "only.name".to_string())];
        assert_eq!(unique_names(&apps), vec![(7u64, "only_name".to_string())]);
        assert_eq!(unique_names(&[]), Vec::<(u64, String)>::new());
    }

    /// 100000 targets made at random of `$@%:.=*?[]{}0é a` do not panic.
    #[test]
    fn random_targets_never_panic() {
        let alphabet: Vec<char> = "$@%:.=*?[]{}0é a".chars().collect();
        let all = sessions();
        let mut state: u64 = 0x243F6A8885A308D3;
        for i in 0..100_000u64 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let len = (state % 9) as usize;
            let mut target = String::new();
            for _ in 0..len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let idx = (state % alphabet.len() as u64) as usize;
                target.push(alphabet[idx]);
            }
            let own = if i % 3 == 0 { None } else { Some(i % 5) };
            for kind in KINDS {
                let _ = find(kind, Some(&target), own, &all);
            }
        }
    }
}
