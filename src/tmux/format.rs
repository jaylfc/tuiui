//! Expanding a `#{...}` format the way tmux 3.5a does.
//!
//! One `#[...]` style run is copied as it is, one `#(` command is not run and
//! prints nothing, and no format ever starts a program. A name the facts do
//! not hold prints nothing, as tmux does.

const MAX_DEPTH: usize = 100;
const MAX_OUT: usize = 1024 * 1024;
const MAX_STEPS: u32 = 10000;

/// One expansion of one format. `expand` builds it once and hands `&mut` of it
/// to every function, so `depth`, `out_left` and `steps_left` are counted for
/// the WHOLE expansion: outside text, conditions, both sides of a comparison,
/// `s`, `=`, `p`, the one-letter chain and `E`. No function calls the public
/// `expand` and none builds a second context.
struct Ctx<'a> {
    facts: &'a dyn Fn(&str) -> Option<String>,
    now: i64,
    depth: usize,
    out_left: usize,
    steps_left: u32,
    /// Set when a broken form (a condition with fewer than three parts, or a
    /// comparison or `m` without a comma) ends the text being walked, so the
    /// walk stops where it stands and what it has so far stays (rework point 9).
    broken: bool,
    out: String,
}

impl<'a> Ctx<'a> {
    fn new(facts: &'a dyn Fn(&str) -> Option<String>, now: i64) -> Self {
        Ctx { facts, now, depth: 0, out_left: MAX_OUT, steps_left: MAX_STEPS, broken: false, out: String::new() }
    }

    /// Copy text into the output, cut at a character boundary when the budget
    /// runs out. A value is never built first and cut afterwards.
    fn push(&mut self, s: &str) {
        if self.out_left == 0 {
            return;
        }
        if s.len() <= self.out_left {
            self.out.push_str(s);
            self.out_left -= s.len();
        } else {
            let mut end = self.out_left;
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            self.out.push_str(&s[..end]);
            self.out_left = 0;
        }
    }

    /// Take one step of the evaluated-form budget. `false` when it is used up,
    /// so the caller produces nothing more.
    fn step(&mut self) -> bool {
        if self.steps_left == 0 {
            return false;
        }
        self.steps_left -= 1;
        true
    }
}

pub fn expand(format: &str, facts: &dyn Fn(&str) -> Option<String>, now: i64) -> String {
    let mut ctx = Ctx::new(facts, now);
    ctx.run(format);
    ctx.out
}

impl<'a> Ctx<'a> {
    /// Walk one format string, copying text and replacing every `#` form.
    fn run(&mut self, format: &str) {
        let bytes = format.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if self.out_left == 0 {
                break;
            }
            if bytes[i] == b'#' {
                if i + 1 >= bytes.len() {
                    self.push("#");
                    i += 1;
                    continue;
                }
                match bytes[i + 1] {
                    b'#' => {
                        self.push("#");
                        i += 2;
                    }
                    b',' | b'}' => {
                        // A real comma or brace, written with a leading #.
                        self.push((bytes[i + 1] as char).encode_utf8([0u8; 4].as_mut()));
                        i += 2;
                    }
                    b'(' => {
                        // #(command) is not run and prints nothing, but it is a
                        // step. Skip to the matching ')'.
                        if !self.step() {
                            break;
                        }
                        i += 2;
                        let mut nest = 1i32;
                        while i < bytes.len() && nest > 0 {
                            if bytes[i] == b'(' {
                                nest += 1;
                            } else if bytes[i] == b')' {
                                nest -= 1;
                            }
                            i += 1;
                        }
                    }
                    b'{' => {
                        if !self.step() {
                            break;
                        }
                        match parse_braced(format, i + 2) {
                            Some((expr, next)) => {
                                let val = self.eval_expr(expr);
                                self.push(&val);
                                if self.broken {
                                    // A broken form (a condition with fewer
                                    // than three parts, or a comparison or `m`
                                    // without a comma) ends this text, as a
                                    // missing brace does; what it has so far
                                    // stays (rework point 9).
                                    return;
                                }
                                i = next;
                            }
                            None => {
                                // Broken: no closing brace. As tmux, nothing
                                // more prints, and nothing panics.
                                return;
                            }
                        }
                    }
                    b'S' => {
                        self.one_letter(b'S');
                        i += 2;
                    }
                    b'W' => {
                        self.one_letter(b'W');
                        i += 2;
                    }
                    b'I' => {
                        self.one_letter(b'I');
                        i += 2;
                    }
                    b'P' => {
                        self.one_letter(b'P');
                        i += 2;
                    }
                    b'D' => {
                        self.one_letter(b'D');
                        i += 2;
                    }
                    b'T' => {
                        self.one_letter(b'T');
                        i += 2;
                    }
                    b'F' => {
                        self.one_letter(b'F');
                        i += 2;
                    }
                    b'H' => {
                        self.one_letter(b'H');
                        i += 2;
                    }
                    b'[' => {
                        // #[style] stays as it is, and the bracket ends it.
                        if let Some(end) = format[i..].find(']') {
                            let end = i + end + 1;
                            self.push(&format[i..end]);
                            i = end;
                        } else {
                            self.push("#[");
                            i += 2;
                        }
                    }
                    _ => {
                        // An unknown single character after #: '#' then the rest.
                        self.push("#");
                        i += 1;
                    }
                }
            } else {
                let ch = format[i..].chars().next().unwrap();
                self.push(ch.encode_utf8([0u8; 4].as_mut()));
                i += ch.len_utf8();
            }
        }
    }

    /// One of the single-letter forms `#S`, `#W`, ... A step each.
    fn one_letter(&mut self, c: u8) {
        if !self.step() {
            return;
        }
        let name = match c {
            b'S' => "session_name",
            b'W' => "window_name",
            b'I' => "window_index",
            b'P' => "pane_index",
            b'D' => "pane_id",
            b'T' => "pane_title",
            b'F' => "window_flags",
            b'H' => "host",
            _ => return,
        };
        if let Some(v) = (self.facts)(name) {
            self.push(&v);
        }
    }
}

/// The braces of a `#{...}` run, with `#{`/`#}` counted inside and the first
/// unescaped `}` at depth 0 closing it. The expression is what follows `#{`.
fn parse_braced(format: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = format.as_bytes();
    let mut i = start;
    let mut depth = 0i32;
    while i < bytes.len() {
        if bytes[i] == b'#' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            depth += 1;
            i += 2;
            continue;
        }
        if bytes[i] == b'#' && i + 1 < bytes.len() && bytes[i + 1] == b'#' {
            // ## is one unit, an escaped hash, also here: `##}` is `#` then the
            // closing brace, not an escaped brace (rework point 8).
            i += 2;
            continue;
        }
        if bytes[i] == b'#' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
            // #} is an escaped brace inside the expression.
            i += 2;
            continue;
        }
        if bytes[i] == b'}' {
            if depth == 0 {
                return Some((&format[start..i], i + 1));
            }
            depth -= 1;
            i += 1;
            continue;
        }
        let ch = format[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    None
}

#[derive(Debug, PartialEq)]
enum Action {
    Cond(String, String, String),
    Cmp(String, String),
    Match(String, String),
    Trim { limit: i64, marker: Option<String>, value: String },
    Pad { width: i64, value: String },
    Subst { pat: String, repl: String, ignore_case: bool, value: String },
    Chain { mods: Vec<char>, value: String },
    /// `t` with a form: `f/<strftime>`, `p/<value>` (age), or none (`ctime`).
    Time { form: TimeForm, value: String },
    Plain(String),
    /// A form that is broken the way tmux breaks it: a condition with fewer
    /// than three parts, or a comparison or `m` without a comma. It ends the
    /// text it stands in, as a missing brace does (rework point 9).
    Broken,
}

/// The form of a `t` time, after `t`.
#[derive(Debug, PartialEq)]
enum TimeForm {
    /// No form: the ctime form of the value.
    Ctime,
    /// `f/<strftime text>`: the text through `strftime`.
    Custom(String),
    /// `p/<value>`: the age form.
    Pretty,
}

fn is_chain_letter(c: char) -> bool {
    matches!(c, 'b' | 'd' | 'q' | 'l' | 'n' | 'w' | 'E')
}

/// Read one action out of the inside of a `#{...}`.
fn parse_action(expr: &str) -> Action {
    if let Some(rest) = expr.strip_prefix('?') {
        // A condition has a yes and a no part. With fewer than three parts, as
        // tmux, the form is broken and ends the text it stands in (rework
        // point 9).
        return match split_three(rest) {
            Some((c, y, n)) => Action::Cond(c, y, n),
            None => Action::Broken,
        };
    }
    for op in ["==", "!=", "<=", ">=", "<", ">", "||", "&&"] {
        if let Some(rest) = expr.strip_prefix(&format!("{op}:")) {
            return Action::Cmp(op.to_string(), rest.to_string());
        }
    }
    if let Some(rest) = expr.strip_prefix('m') {
        if let Some((flags, value)) = parse_m(rest) {
            return Action::Match(flags, value);
        }
        return Action::Plain(expr.to_string());
    }
    if let Some(rest) = expr.strip_prefix('s') {
        if let Some((pat, repl, ic, value)) = parse_s(rest) {
            return Action::Subst {
                pat,
                repl,
                ignore_case: ic,
                value,
            };
        }
        return Action::Plain(expr.to_string());
    }
    if let Some(rest) = expr.strip_prefix('=') {
        if let Some((limit, marker, value)) = parse_eq(rest) {
            return Action::Trim { limit, marker, value };
        }
        return Action::Plain(expr.to_string());
    }
    if let Some(rest) = expr.strip_prefix('p') {
        if let Some((width, value)) = parse_p(rest) {
            return Action::Pad { width, value };
        }
        return Action::Plain(expr.to_string());
    }
    if let Some(rest) = expr.strip_prefix('t') {
        // `t` only takes a form when what follows is `f/`, `p/` or `:`; a plain
        // name that starts with `t` is not a time.
        if let Some(time) = parse_t(rest) {
            return time;
        }
    }
    // A chain of single letter modifiers separated by `;`, then `:value`.
    // The modifier part must be only chain letters and `;` up to the first `:`.
    // A letter counts once: `#{q;q:@b}` is `#{q:@b}`, so a letter repeated in
    // the chain is kept only at its first place (rework point 2).
    if let Some(colon) = expr.find(':') {
        let head = &expr[..colon];
        let mut mods: Vec<char> = Vec::new();
        for c in head.chars().filter(|c| *c != ';') {
            if !mods.contains(&c) {
                mods.push(c);
            }
        }
        let all_mods = !head.is_empty()
            && head.chars().all(|c| c == ';' || is_chain_letter(c))
            && mods.iter().all(|c| is_chain_letter(*c));
        if all_mods {
            let value = &expr[colon + 1..];
            return Action::Chain { mods, value: value.to_string() };
        }
    }
    Action::Plain(expr.to_string())
}

/// `t` then its form. What follows `t` is `:<value>` for the ctime form, or
/// `/` then a form letter: `f` is `f/<strftime text>` (a `#:` is a colon that
/// does not end the text), `p` is `p:<value>` for the age form, and any other
/// letter gives the ctime form of the value. Returns `None` when `t` is not a
/// time here, so a plain name that starts with `t` stays one.
fn parse_t(rest: &str) -> Option<Action> {
    let bytes = rest.as_bytes();
    let first = bytes.first()?;
    match *first {
        b':' => {
            // `t:<value>`: the ctime form.
            Some(Action::Time { form: TimeForm::Ctime, value: rest[1..].to_string() })
        }
        b'/' => {
            let form = *bytes.get(1)?;
            match form {
                b'f' => {
                    // `t/f/<text>:<value>`. The text runs to the first `:` that
                    // is not `#:`. An empty text gives the ctime form.
                    if bytes.get(2) != Some(&b'/') {
                        return None;
                    }
                    let mut i = 3;
                    let mut fmt = String::new();
                    while i < bytes.len() {
                        if bytes[i] == b'#' && bytes.get(i + 1) == Some(&b':') {
                            fmt.push(':');
                            i += 2;
                            continue;
                        }
                        if bytes[i] == b':' {
                            let value = rest[i + 1..].to_string();
                            let form = if fmt.is_empty() {
                                TimeForm::Ctime
                            } else {
                                TimeForm::Custom(fmt)
                            };
                            return Some(Action::Time { form, value });
                        }
                        let ch = rest[i..].chars().next().unwrap();
                        fmt.push(ch);
                        i += ch.len_utf8();
                    }
                    // No `:`: the text is the rest and the value is empty.
                    if fmt.is_empty() {
                        None
                    } else {
                        Some(Action::Time {
                            form: TimeForm::Custom(fmt),
                            value: String::new(),
                        })
                    }
                }
                b'p' => {
                    // `t/p:<value>`: the age form.
                    if bytes.get(2) == Some(&b':') {
                        Some(Action::Time {
                            form: TimeForm::Pretty,
                            value: rest[3..].to_string(),
                        })
                    } else {
                        None
                    }
                }
                _ => {
                    // Any other form letter gives the ctime form of the value:
                    // the first `:` after the letter ends the form.
                    let mut i = 2;
                    while i < bytes.len() {
                        if bytes[i] == b':' {
                            return Some(Action::Time {
                                form: TimeForm::Ctime,
                                value: rest[i + 1..].to_string(),
                            });
                        }
                        i += 1;
                    }
                    None
                }
            }
        }
        _ => None,
    }
}

/// `m` then optional `/flags` then `:pattern,text`.
fn parse_m(rest: &str) -> Option<(String, String)> {
    if rest.is_empty() {
        return None;
    }
    if !rest.starts_with('/') && !rest.starts_with(':') {
        return None;
    }
    if let Some(after) = rest.strip_prefix('/') {
        let colon = after.find(':')?;
        let flags = after[..colon].to_string();
        return Some((flags, after[colon + 1..].to_string()));
    }
    // `m:pattern,text`: the colon right after the m is the separator.
    let rest = rest.strip_prefix(':').unwrap_or(rest);
    Some((String::new(), rest.to_string()))
}

/// `s` then `/pat/repl` then optional flags then `:value`.
fn parse_s(rest: &str) -> Option<(String, String, bool, String)> {
    let bytes = rest.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    // A substitution has a delimiter character after the `s`; a plain name
    // that happens to start with `s` is not one.
    let first = bytes[0] as char;
    if first.is_alphanumeric() {
        return None;
    }
    let delim = first;
    // pattern
    let mut i = 1;
    let pat = take_delimited(rest, &mut i, delim)?;
    let repl = take_delimited(rest, &mut i, delim)?;
    // flags up to the `:`
    let flag_start = i;
    while i < bytes.len() && bytes[i] != b':' {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let flags = &rest[flag_start..i];
    let ignore_case = flags.contains('i');
    i += 1;
    let value = rest[i..].to_string();
    Some((pat, repl, ignore_case, value))
}

fn take_delimited(s: &str, i: &mut usize, delim: char) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = String::new();
    while *i < bytes.len() {
        let ch = s[*i..].chars().next().unwrap();
        if ch == delim {
            *i += ch.len_utf8();
            return Some(out);
        }
        if bytes[*i] == b'\\' && *i + 1 < bytes.len() {
            let next = s[*i + 1..].chars().next().unwrap();
            out.push(next);
            *i += 1 + next.len_utf8();
            continue;
        }
        out.push(ch);
        *i += ch.len_utf8();
    }
    None
}

/// `=N`, `=-N` or `=/N/marker` then `:value`.
fn parse_eq(rest: &str) -> Option<(i64, Option<String>, String)> {
    let bytes = rest.as_bytes();
    if bytes.first() == Some(&b'/') {
        // =/N/marker:value
        let mut i = 1;
        let n_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == n_start {
            return None;
        }
        let limit: i64 = rest[n_start..i].parse().ok()?;
        if i >= bytes.len() || bytes[i] != b'/' {
            return None;
        }
        i += 1;
        let mark_start = i;
        while i < bytes.len() && bytes[i] != b':' {
            i += 1;
        }
        let marker = rest[mark_start..i].to_string();
        if i >= bytes.len() {
            return None;
        }
        i += 1;
        return Some((limit, Some(marker), rest[i..].to_string()));
    }
    // `=N`, `=-N` then `:value`. The limit is the text up to the first `:`. A
    // limit that is no number is 0, which cuts nothing, and the value is still
    // resolved and printed, as tmux's strtonum does (rework point 10).
    let colon = rest.find(':')?;
    let limit: i64 = rest[..colon].parse().unwrap_or(0);
    Some((limit, None, rest[colon + 1..].to_string()))
}

/// `pN` then `:value`.
fn parse_p(rest: &str) -> Option<(i64, String)> {
    let bytes = rest.as_bytes();
    let neg = bytes.first() == Some(&b'-');
    let mut i = if neg { 1 } else { 0 };
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return None;
    }
    let mut width: i64 = rest[start..i].parse().ok()?;
    if neg {
        width = -width;
    }
    if i >= bytes.len() || bytes[i] != b':' {
        return None;
    }
    Some((width, rest[i + 1..].to_string()))
}

fn split_three(s: &str) -> Option<(String, String, String)> {
    let mut parts = split_top_level_comma_parts(s);
    if parts.len() < 3 {
        return None;
    }
    let c = parts.remove(0);
    let y = parts.remove(0);
    let n = parts.join(",");
    Some((c, y, n))
}

/// Split at the commas that are not inside a `#{...}` run, with `#,`, `#}` and
/// `##` staying in the piece. A `#` that escapes nothing is an ordinary `#`, so
/// a comma right after it is a separator (as in `#{?pane_active,##,no}`).
fn split_top_level_comma_parts(s: &str) -> Vec<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut brackets = 0i32;
    while i < bytes.len() {
        if bytes[i] == b'#' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'{' => {
                    brackets += 1;
                    i += 2;
                    continue;
                }
                b'}' => {
                    // #} is an escaped brace, not a closing bracket.
                    i += 2;
                    continue;
                }
                b',' => {
                    // #, is an escaped comma, not a separator.
                    i += 2;
                    continue;
                }
                b'#' => {
                    // ## is an escaped hash, an ordinary character here.
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        if bytes[i] == b'}' {
            brackets -= 1;
        }
        if bytes[i] == b',' && brackets == 0 {
            out.push(s[start..i].to_string());
            i += 1;
            start = i;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    out.push(s[start..].to_string());
    out
}

fn is_true(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t != "0"
}

/// Split at the top-level comma of a comparison or match: the first is the
/// separator, the rest belongs to the right side, and both sides are expanded
/// on the one context, like text outside.
impl<'a> Ctx<'a> {
    fn split_comma(&mut self, value: &str) -> (String, String) {
        match split_top_level_comma_parts(value) {
            mut parts if parts.len() >= 2 => {
                let r = parts.split_off(1).join(",");
                (self.run_str(&parts[0]), self.run_str(&r))
            }
            _ => (self.run_str(value), String::new()),
        }
    }

    /// Whether `value` holds a top-level comma, the separator a comparison or
    /// a match needs. Without one the form is broken and ends the text it
    /// stands in, as a missing brace does (rework point 9).
    fn has_top_level_comma(value: &str) -> bool {
        split_top_level_comma_parts(value).len() >= 2
    }

    /// Expand one text the way the outside text of a format is expanded: every
    /// `#` form counts as a step and writes to the one output budget. This is
    /// the ONE function for text outside, inside a condition, both sides of a
    /// comparison, and a chain value (fault 7). A broken form inside this text
    /// ends only this text; the flag does not leak to the enclosing run.
    fn run_str(&mut self, s: &str) -> String {
        let mut buf = String::new();
        std::mem::swap(&mut self.out, &mut buf);
        let broken_before = self.broken;
        self.broken = false;
        self.run(s);
        // A broken form inside this text ends only this text: the run above
        // already returned on the flag, so it is put back and does not leak to
        // the enclosing run (rework point 9).
        self.broken = broken_before;
        std::mem::swap(&mut self.out, &mut buf);
        buf
    }

    fn eval_expr(&mut self, expr: &str) -> String {
        if self.depth >= MAX_DEPTH {
            return String::new();
        }
        self.depth += 1;
        let result = self.eval_action(parse_action(expr));
        self.depth -= 1;
        result
    }

    fn eval_action(&mut self, action: Action) -> String {
        match action {
            Action::Cond(c, y, n) => {
                let cond = self.eval_condition(&c);
                let branch = if is_true(&cond) { y } else { n };
                self.run_str(&branch)
            }
            Action::Cmp(op, value) => {
                // A comparison without a comma is broken and ends the text it
                // stands in, as a missing brace does (rework point 9).
                if !Self::has_top_level_comma(&value) {
                    self.broken = true;
                    return String::new();
                }
                let (left, right) = self.split_comma(&value);
                let ok = match op.as_str() {
                    "||" => is_true(&left) || is_true(&right),
                    "&&" => is_true(&left) && is_true(&right),
                    "==" => left == right,
                    "!=" => left != right,
                    "<" => left < right,
                    ">" => left > right,
                    "<=" => left <= right,
                    ">=" => left >= right,
                    _ => false,
                };
                if ok { "1".to_string() } else { "0".to_string() }
            }
            Action::Match(flags, value) => {
                // A match without a comma is broken and ends the text it
                // stands in, as a missing brace does (rework point 9).
                if !Self::has_top_level_comma(&value) {
                    self.broken = true;
                    return String::new();
                }
                let (pattern, text) = self.split_comma(&value);
                // A pattern of more than 1000 characters gives 0 (fault 8).
                let ok = if flags.contains('r') || pattern.chars().count() > 1000 {
                    false
                } else {
                    glob_match(&pattern, &text, flags.contains('i'))
                };
                if ok { "1".to_string() } else { "0".to_string() }
            }
            Action::Trim { limit, marker, value } => {
                let v = self.resolve_value(&value);
                apply_trim(&v, limit, marker.as_deref())
            }
            Action::Pad { width, value } => {
                let v = self.resolve_value(&value);
                // A width outside the range of i32 does no padding (fault 5).
                if !(i32::MIN as i64..=i32::MAX as i64).contains(&width) {
                    return v;
                }
                // The padding is never built first and cut afterwards: it stops
                // at the output budget that is still left.
                let w = width.unsigned_abs() as usize;
                let room = self.out_left.saturating_sub(v.len());
                let eff = w.min(v.len().saturating_add(room));
                if width >= 0 {
                    pad_right(&v, eff)
                } else {
                    pad_left(&v, eff)
                }
            }
            Action::Subst { pat, repl, ignore_case, value } => {
                let v = self.resolve_value(&value);
                // The replacement is expanded too (fault 7).
                let repl = self.run_str(&repl);
                // The room that is left bounds the result, so a substitution of
                // a big text with a big replacement stops at the budget instead
                // of building the whole result first (rework point 1).
                substitute(&v, &pat, &repl, ignore_case, self.out_left)
            }
            Action::Chain { mods, value } => {
                let literal = mods.contains(&'l');
                let mut v = if literal {
                    unescape_literal(&value)
                } else if value.contains("#{") {
                    self.run_str(&value)
                } else {
                    (self.facts)(&value).unwrap_or_default()
                };
                for &m in &mods {
                    v = self.apply_single(m, &v);
                }
                v
            }
            Action::Time { form, value } => self.eval_time(form, &value),
            Action::Plain(value) => self.resolve_value(&value),
            Action::Broken => {
                // A broken form ends the text it stands in; the run that
                // called this returns once it sees the flag (rework point 9).
                self.broken = true;
                String::new()
            }
        }
    }

    fn resolve_value(&mut self, value: &str) -> String {
        if value.contains("#{") {
            self.run_str(value)
        } else {
            (self.facts)(value).unwrap_or_default()
        }
    }

    fn eval_condition(&mut self, raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.contains("#{") || trimmed.starts_with('#') {
            return self.run_str(trimmed);
        }
        (self.facts)(trimmed).unwrap_or_default()
    }

    /// One single-letter modifier on a value. `E` expands its value on THIS
    /// context, so it stays usable and nested, and the depth and output caps
    /// apply to it too (fault 1).
    fn apply_single(&mut self, m: char, v: &str) -> String {
        match m {
            'b' => basename(v),
            'd' => dirname(v),
            'q' => quote_shell(v),
            'l' => v.to_string(),
            'n' => v.chars().count().to_string(),
            'w' => display_width(v).to_string(),
            'E' => self.run_str(v),
            _ => v.to_string(),
        }
    }

    /// `t` with its form. `t` takes only a NAME. A value that holds a `#{...}`
    /// run is expanded and the expanded text is the answer, unchanged, with no
    /// date, as tmux does. A plain value is a NAME: it is looked up in the facts
    /// and the fact's text is the epoch; a name the facts do not hold (a literal
    /// number is not a name) gives an empty text. The `p` form shows the age,
    /// `now` minus the time.
    fn eval_time(&mut self, form: TimeForm, value: &str) -> String {
        // A value with a `#{...}` run is expanded; the expanded text is the
        // answer, unchanged, and no date is made from it (real tmux:
        // `#{t:#{@z}}` is the expanded text, `#{t:1700000000}` is empty).
        if value.contains("#{") {
            return self.run_str(value);
        }
        let text = match (self.facts)(value) {
            Some(v) => v,
            None => return String::new(),
        };
        let secs = match text.trim().parse::<i64>() {
            Ok(t) if t != 0 => t,
            _ => return String::new(),
        };
        match form {
            TimeForm::Ctime => ctime_like(secs),
            TimeForm::Custom(fmt) => {
                let t = secs as libc::time_t;
                let mut tm: libc::tm = unsafe { std::mem::zeroed() };
                if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
                    return String::new();
                }
                strftime_tm(&tm, &fmt)
            }
            TimeForm::Pretty => pretty_age(secs, self.now),
        }
    }
}

fn apply_trim(text: &str, limit: i64, marker: Option<&str>) -> String {
    if limit == 0 {
        return text.to_string();
    }
    if limit > 0 {
        let trimmed = trim_left(text, limit as usize);
        if marker.is_some() && trimmed != text {
            return format!("{}{}", trimmed, marker.unwrap_or(""));
        }
        trimmed
    } else {
        let trimmed = trim_right(text, (-limit) as usize);
        if marker.is_some() && trimmed != text {
            return format!("{}{}", marker.unwrap_or(""), trimmed);
        }
        trimmed
    }
}

fn glob_match(pattern: &str, text: &str, ignore_case: bool) -> bool {
    let p: Vec<char> = if ignore_case { pattern.to_lowercase().chars().collect() } else { pattern.chars().collect() };
    let t: Vec<char> = if ignore_case { text.to_lowercase().chars().collect() } else { text.chars().collect() };
    enum Tok {
        Lit(char),
        Any,
        AnyStar,
        Class(Vec<(char, char)>, bool),
    }
    let mut tokens: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            '*' => {
                tokens.push(Tok::AnyStar);
                i += 1;
            }
            '?' => {
                tokens.push(Tok::Any);
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                let mut negate = false;
                if j < p.len() && (p[j] == '!' || p[j] == '^') {
                    negate = true;
                    j += 1;
                }
                let mut ranges: Vec<(char, char)> = Vec::new();
                let mut first = true;
                while j < p.len() {
                    if p[j] == ']' && !first {
                        j += 1;
                        break;
                    }
                    first = false;
                    if j + 2 < p.len() && p[j + 1] == '-' && p[j + 2] != ']' {
                        ranges.push((p[j], p[j + 2]));
                        j += 3;
                    } else {
                        ranges.push((p[j], p[j]));
                        j += 1;
                    }
                }
                tokens.push(Tok::Class(ranges, negate));
                i = j;
            }
            c => {
                tokens.push(Tok::Lit(c));
                i += 1;
            }
        }
    }
    let mut merged: Vec<Tok> = Vec::new();
    for tok in tokens {
        if matches!(tok, Tok::AnyStar) && matches!(merged.last(), Some(Tok::AnyStar)) {
            continue;
        }
        merged.push(tok);
    }
    let tn = t.len();
    let mut prev = vec![false; tn + 1];
    prev[0] = true;
    for tok in &merged {
        let mut cur = vec![false; tn + 1];
        match tok {
            Tok::AnyStar => {
                cur[0] = prev[0];
                for j in 1..=tn {
                    cur[j] = prev[j] || cur[j - 1];
                }
            }
            Tok::Any => {
                cur[1..=tn].copy_from_slice(&prev[..tn]);
            }
            Tok::Lit(c) => {
                for j in 1..=tn {
                    cur[j] = prev[j - 1] && *c == t[j - 1];
                }
            }
            Tok::Class(ranges, negate) => {
                for j in 1..=tn {
                    let c = t[j - 1];
                    let mut ok = ranges.iter().any(|(lo, hi)| *lo <= c && c <= *hi);
                    if *negate {
                        ok = !ok;
                    }
                    cur[j] = prev[j - 1] && ok;
                }
            }
        }
        prev = cur;
    }
    prev[tn]
}

/// Substitute every `pattern` in `text` with `replacement`, writing at most
/// `room` bytes and cutting the last piece at a character boundary when the
/// room runs out. The result is never built in full first: a substitution of a
/// big text with a big replacement stops at the room, so the memory stays
/// bounded (fault 6, and the 3000 x 3000 case of the rework).
fn substitute(text: &str, pattern: &str, replacement: &str, ignore_case: bool, room: usize) -> String {
    if has_regex_meta(pattern) || pattern.is_empty() {
        return cut_at_room(text, room);
    }
    if !ignore_case {
        // The plain branch, written piece by piece so the room is never over-run.
        let mut out = String::new();
        let mut rest = text;
        while !rest.is_empty() && out.len() < room {
            match rest.find(pattern) {
                Some(pos) => {
                    push_cut(&mut out, &rest[..pos], room);
                    if out.len() >= room {
                        break;
                    }
                    push_cut(&mut out, replacement, room);
                    rest = &rest[pos + pattern.len()..];
                }
                None => {
                    push_cut(&mut out, rest, room);
                    break;
                }
            }
        }
        return out;
    }
    // Compare character by character in the ORIGINAL text: two characters are
    // equal when they are the same, or when the lowercase of each is ONE
    // character and those are the same. A byte offset of a lowercased copy is
    // never used in the original (fault 4).
    let pat: Vec<char> = pattern.chars().collect();
    let text_chars: Vec<char> = text.chars().collect();
    let n = text_chars.len();
    let m = pat.len();
    let mut out = String::new();
    let mut i = 0;
    while i < n && out.len() < room {
        if i + m <= n && ci_char_slice_eq(&text_chars[i..i + m], &pat) {
            push_cut(&mut out, replacement, room);
            i += m;
        } else {
            push_cut(&mut out, text_chars[i].encode_utf8([0u8; 4].as_mut()), room);
            i += 1;
        }
    }
    out
}

/// Push `s` into `out`, but only up to `room` bytes in total, cutting the last
/// piece at a character boundary when the room runs out.
fn push_cut(out: &mut String, s: &str, room: usize) {
    let left = room.saturating_sub(out.len());
    if left == 0 {
        return;
    }
    if s.len() <= left {
        out.push_str(s);
    } else {
        let mut end = left;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&s[..end]);
    }
}

/// The first `room` bytes of `s`, cut at a character boundary.
fn cut_at_room(s: &str, room: usize) -> String {
    let mut out = String::new();
    push_cut(&mut out, s, room);
    out
}

/// Whether two same-length character slices are equal, case-insensitively by
/// the card's rule: the same, or each lowercases to ONE character and those
/// are the same.
fn ci_char_slice_eq(a: &[char], b: &[char]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            if x == y {
                return true;
            }
            let lx: Vec<char> = x.to_lowercase().collect();
            let ly: Vec<char> = y.to_lowercase().collect();
            lx.len() == 1 && ly.len() == 1 && lx[0] == ly[0]
        })
}

fn has_regex_meta(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '^' | '$' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'))
}

fn unescape_literal(s: &str) -> String {
    let mut out = String::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut brackets = 0i32;
    while i < bytes.len() {
        if bytes[i] == b'#' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'{' => brackets += 1,
                b'}' => {
                    if brackets > 0 {
                        brackets -= 1;
                    }
                }
                b',' | b'#' | b':' => {
                    if brackets == 0 {
                        out.push(bytes[i + 1] as char);
                        i += 2;
                        continue;
                    }
                    out.push(bytes[i] as char);
                    i += 1;
                }
                _ => {}
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn trim_left(text: &str, n: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= n {
        return text.to_string();
    }
    chars[..n].iter().collect()
}

fn trim_right(text: &str, n: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= n {
        return text.to_string();
    }
    chars[chars.len() - n..].iter().collect()
}

fn pad_right(text: &str, width: usize) -> String {
    let len = display_width(text);
    if len >= width {
        return text.to_string();
    }
    let mut out = text.to_string();
    for _ in len..width {
        out.push(' ');
    }
    out
}

fn pad_left(text: &str, width: usize) -> String {
    let len = display_width(text);
    if len >= width {
        return text.to_string();
    }
    let mut out = String::new();
    for _ in len..width {
        out.push(' ');
    }
    out.push_str(text);
    out
}

fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

fn char_width(ch: char) -> usize {
    let c = ch as u32;
    if (0x0300..=0x036F).contains(&c)
        || (0x0483..=0x0489).contains(&c)
        || (0x1AB0..=0x1AFF).contains(&c)
        || (0x1DC0..=0x1DFF).contains(&c)
        || (0x20D0..=0x20FF).contains(&c)
        || (0xFE20..=0xFE2F).contains(&c)
    {
        return 0;
    }
    if (0x1100..=0x115F).contains(&c)
        || (0x2E80..=0xA4CF).contains(&c)
        || (0xAC00..=0xD7A3).contains(&c)
        || (0xF900..=0xFAFF).contains(&c)
        || (0xFE10..=0xFE1F).contains(&c)
        || (0xFE30..=0xFE6F).contains(&c)
        || (0xFF00..=0xFF60).contains(&c)
        || (0xFFE0..=0xFFE6).contains(&c)
    {
        return 2;
    }
    1
}

fn basename(s: &str) -> String {
    let s = s.trim_end_matches('/');
    if s.is_empty() {
        return String::new();
    }
    match s.rsplit('/').next() {
        Some(x) if !x.is_empty() => x.to_string(),
        _ => String::new(),
    }
}

fn dirname(s: &str) -> String {
    let s = s.trim_end_matches('/');
    if s.is_empty() {
        return String::new();
    }
    match s.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(pos) => s[..pos].to_string(),
    }
}

fn quote_shell(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if "|&;<>()$`\\\"'*?[# =%".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// The ctime form tmux shows for a time: `%a %b %e %H:%M:%S %Y`, in the local
/// time of the machine. The pure part takes a filled `tm`, so a test fills it
/// with `gmtime_r` and reads the same code path.
const CTIME_FMT: &str = "%a %b %e %H:%M:%S %Y";

/// One `strftime` into a buffer that grows up to 4096 bytes. A format with a
/// NUL byte, or a result too long for the buffer, gives an empty text. The
/// format is handed to libc as a NUL-terminated copy: a `&str` pointer is not
/// NUL-terminated and libc would read on into whatever follows it.
fn strftime_tm(tm: &libc::tm, fmt: &str) -> String {
    if fmt.contains('\0') {
        return String::new();
    }
    let mut cfmt: Vec<u8> = fmt.as_bytes().to_vec();
    cfmt.push(0);
    let mut cap = 64usize;
    loop {
        let mut buf = vec![0u8; cap];
        let n = unsafe {
            libc::strftime(
                buf.as_mut_ptr().cast(),
                cap,
                cfmt.as_ptr().cast(),
                tm,
            )
        };
        if n > 0 {
            return String::from_utf8_lossy(&buf[..n]).into_owned();
        }
        if cap >= 4096 {
            // Too long for the buffer, as the card wants: empty.
            return String::new();
        }
        cap = (cap * 2).min(4096);
    }
}

/// The ctime form of a filled `tm`, the pure part of `ctime_like`. A test
/// fills the `tm` with `gmtime_r` and reads this same code path.
fn ctime_from_tm(tm: &libc::tm) -> String {
    strftime_tm(tm, CTIME_FMT)
}

/// The age form tmux shows for `#{t/p:X}`, the pure part of `pretty_age`: it
/// takes the filled `tm` of the time and of `now`, and the age (`now` minus the
/// time, a future time counting as `now`). Under 24 hours `%H:%M`; else the same
/// month of the same year, or under 28 days, `%a%d`; else earlier in the same
/// year, or EXACTLY last year in a later month than now, `%d%b`; else `%h%y`.
fn pretty_age_from_tm(tm: &libc::tm, now_tm: &libc::tm, age: i64) -> String {
    // `%d%b` is only for the same year, or for EXACTLY last year in a later
    // month. An earlier year than last gives `%h%y`, so 2023-12-20 seen on
    // 2026-11-15 is `Dec23`, not `20Dec`.
    let last_year_later_month = tm.tm_year == now_tm.tm_year.saturating_sub(1) && tm.tm_mon > now_tm.tm_mon;
    let fmt = if age < 24 * 3600 {
        "%H:%M"
    } else if (tm.tm_year == now_tm.tm_year && tm.tm_mon == now_tm.tm_mon) || age < 28 * 86400 {
        "%a%d"
    } else if tm.tm_year > now_tm.tm_year
        || (tm.tm_year == now_tm.tm_year && tm.tm_mon < now_tm.tm_mon)
        || last_year_later_month
    {
        "%d%b"
    } else {
        "%h%y"
    };
    strftime_tm(tm, fmt)
}

/// The ctime form of `secs` in the local time of the machine.
fn ctime_like(secs: i64) -> String {
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    ctime_from_tm(&tm)
}

/// The age form of `#{t/p:X}`: the age is `now` minus the time, and a time in
/// the future counts as `now`.
fn pretty_age(secs: i64, now: i64) -> String {
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    let nt = now as libc::time_t;
    let mut ntm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&nt, &mut ntm) }.is_null() {
        return String::new();
    }
    let age = now.saturating_sub(secs).max(0);
    pretty_age_from_tm(&tm, &ntm, age)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Facts for one app: one session `one`, one window, one pane running
    /// `sleep` in `/tmp`. The values match a tmux 3.5a session so the expected
    /// strings are what tmux answers too.
    fn facts() -> impl Fn(&str) -> Option<String> {
        let f = super::super::facts::Facts {
            session_name: "one".into(),
            session_id: "$0".into(),
            session_windows: 1,
            session_created: 1798278903,
            session_activity: 1798278903,
            session_attached: 0,
            session_path: Some("/tmp".into()),
            session_group: String::new(),
            session_grouped: 0,
            session_alerts: String::new(),
            window_id: "@0".into(),
            window_index: 0,
            window_name: "cd".into(),
            window_active: 1,
            window_width: 80,
            window_height: 24,
            window_panes: 1,
            window_activity: 1798278903,
            window_zoomed_flag: 0,
            window_flags: "*".into(),
            window_raw_flags: "*".into(),
            window_last_flag: 0,
            window_bell_flag: 0,
            window_activity_flag: 0,
            window_silence_flag: 0,
            window_layout: Some("b25e,80x24,0,0,1".into()),
            pane_id: "%0".into(),
            pane_index: 0,
            pane_pid: Some(1),
            pane_tty: Some("/dev/pts/0".into()),
            pane_title: "zsh".into(),
            pane_active: 1,
            pane_width: 80,
            pane_height: 24,
            pane_left: 0,
            pane_top: 0,
            pane_current_path: Some("/tmp".into()),
            pane_current_command: Some("sleep".into()),
            pane_start_command: Some("\"cd /tmp && sleep 300\"".into()),
            pane_start_path: Some("/tmp".into()),
            pane_dead: 0,
            pane_dead_status: None,
            pane_in_mode: 0,
            pane_mode: String::new(),
            pane_pipe: 0,
            pane_marked: 0,
            pane_at_left: 1,
            pane_at_right: 1,
            pane_at_top: 1,
            pane_at_bottom: 1,
            cursor_x: Some(0),
            cursor_y: Some(0),
            cursor_flag: Some(1),
            alternate_on: Some(0),
            history_size: Some(0),
            history_limit: Some(2000),
            mouse_any_flag: Some(0),
            mouse_all_flag: Some(0),
            mouse_button_flag: Some(0),
            mouse_standard_flag: Some(0),
            mouse_sgr_flag: Some(0),
            version: "3.5a".into(),
            pid: Some(1),
            start_time: Some(1798278000),
            socket_path: Some("/tmp/tmux-1000/default".into()),
            host: Some("host".into()),
            host_short: Some("host".into()),
            user: Some("user".into()),
            uid: Some(1000),
        };
        move |name| f.value(name)
    }

    fn ex(format: &str) -> String {
        expand(format, &facts(), 0)
    }

    /// Whether the machine's local zone is UTC. The time tests fill `tm` with
    /// `localtime_r`, so their expected strings are only the UTC ones; this lets
    /// them skip when they run directly in another zone. The real run is the
    /// child process with `TZ=UTC0` below (rework point 5).
    fn local_is_utc() -> bool {
        let t: libc::time_t = 1_700_000_000;
        let mut lt: libc::tm = unsafe { std::mem::zeroed() };
        let mut gt: libc::tm = unsafe { std::mem::zeroed() };
        assert!(!unsafe { libc::localtime_r(&t, &mut lt) }.is_null());
        assert!(!unsafe { libc::gmtime_r(&t, &mut gt) }.is_null());
        lt.tm_year == gt.tm_year
            && lt.tm_mon == gt.tm_mon
            && lt.tm_mday == gt.tm_mday
            && lt.tm_hour == gt.tm_hour
            && lt.tm_min == gt.tm_min
            && lt.tm_sec == gt.tm_sec
    }

    /// Run one inner time test in this test program started again with
    /// `TZ=UTC0`, so it does not depend on the zone of the machine. The output
    /// must hold `1 passed`: a name that is misspelled runs no test and would
    /// otherwise pass (rework point 5).
    fn run_time_test_in_utc(inner: &str) {
        let exe = std::env::current_exe().unwrap();
        let name = format!("tmux::format::tests::{inner}");
        let output = std::process::Command::new(exe)
            .args(["--exact", "--nocapture", &name])
            .env("TZ", "UTC0")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("1 passed") || stderr.contains("1 passed"),
            "inner {inner} ran no test: stdout: {stdout} stderr: {stderr}"
        );
        assert!(
            output.status.success(),
            "inner {inner} failed: stdout: {stdout} stderr: {stderr}"
        );
    }

    #[test]
    fn time() {
        run_time_test_in_utc("time_inner");
    }

    #[test]
    fn real_time_forms() {
        run_time_test_in_utc("real_time_forms_inner");
    }

    #[test]
    fn real_time_age_forms() {
        run_time_test_in_utc("real_time_age_forms_inner");
    }

    #[test]
    fn plain_names_and_short_forms() {
        assert_eq!(ex("hello"), "hello");
        assert_eq!(ex("#{session_name}"), "one");
        assert_eq!(ex("#{window_name}"), "cd");
        assert_eq!(ex("#{window_index}"), "0");
        assert_eq!(ex("#{pane_index}"), "0");
        assert_eq!(ex("#{pane_id}"), "%0");
        assert_eq!(ex("#{pane_current_command}"), "sleep");
        assert_eq!(ex("#{window_width}"), "80");
        assert_eq!(ex("#{pane_width}x#{pane_height}"), "80x24");
        assert_eq!(ex("#S"), "one");
        assert_eq!(ex("#W"), "cd");
        assert_eq!(ex("#I"), "0");
        assert_eq!(ex("#P"), "0");
        assert_eq!(ex("#D"), "%0");
        assert_eq!(ex("#T"), "zsh");
        assert_eq!(ex("#F"), "*");
        assert_eq!(ex("#H"), "host");
        assert_eq!(ex("##"), "#");
        assert_eq!(ex("a##b"), "a#b");
    }

    #[test]
    fn unknown_names_print_nothing() {
        assert_eq!(ex("#{nosuch}"), "");
        assert_eq!(ex("#{session_name}:#{nosuch}:#{pane_index}"), "one::0");
    }

    #[test]
    fn conditionals() {
        assert_eq!(ex("#{?session_attached,yes,no}"), "no");
        assert_eq!(ex("#{?session_name,yes,no}"), "yes");
        assert_eq!(ex("#{?0,yes,no}"), "no");
        assert_eq!(ex("#{?#{==:#{pane_dead},1},dead,#{pane_current_command}}"), "sleep");
        let dead = |n: &str| {
            if n == "pane_dead" {
                Some("1".into())
            } else {
                facts()(n)
            }
        };
        assert_eq!(
            expand("#{?#{==:#{pane_dead},1},dead,#{pane_current_command}}", &dead, 0),
            "dead"
        );
        assert_eq!(ex("#{?#{==:1,1},#{?0,bad,ok},no}"), "ok");
        // a real comma and brace in the branches use #, and #}
        assert_eq!(expand("#{?session_name,a#,b,no}", &facts(), 0), "a,b");
        assert_eq!(expand("#{?session_name,a#}b#}c,no}", &facts(), 0), "a}b}c");
    }

    #[test]
    fn comparisons_and_boolean() {
        assert_eq!(ex("#{==:a,a}"), "1");
        assert_eq!(ex("#{!=:a,b}"), "1");
        assert_eq!(ex("#{<:10,9}"), "1");
        assert_eq!(ex("#{>:9,10}"), "1");
        assert_eq!(ex("#{<=:2,2}"), "1");
        assert_eq!(ex("#{>=:3,2}"), "1");
        assert_eq!(ex("#{==:pane_index,0}"), "0"); // halves are literal, not looked up
        assert_eq!(ex("#{==:#{pane_index},0}"), "1"); // a nested #{} expands
        assert_eq!(ex("#{||:0,1}"), "1");
        assert_eq!(ex("#{&&:1,1}"), "1");
        assert_eq!(ex("#{&&:1,0}"), "0");
        assert_eq!(ex("#{||:0,0}"), "0");
    }

    #[test]
    fn match_and_substitution() {
        assert_eq!(ex("#{m:on*,#{session_name}}"), "1");
        assert_eq!(ex("#{m:*e*,#{session_name}}"), "1");
        assert_eq!(ex("#{m:one,#{session_name}}"), "1");
        assert_eq!(ex("#{m:one,#{window_name}}"), "0");
        // m/r gives 0: no regular expressions are bundled
        assert_eq!(ex("#{m/r:^o.*,#{session_name}}"), "0");
        assert_eq!(ex("#{s/o/0/:session_name}"), "0ne");
        assert_eq!(ex("#{s/o/0/i:session_name}"), "0ne");
        assert_eq!(ex("#{s/one/TWO/:session_name}"), "TWO");
        // a pattern with a regular expression character leaves the text alone
        assert_eq!(ex("#{s/s.*./X/:pane_current_command}"), "sleep");
    }

    #[test]
    fn trim_pad_and_modifiers() {
        assert_eq!(ex("#{=2:session_name}"), "on");
        assert_eq!(ex("#{=-2:session_name}"), "ne");
        assert_eq!(ex("#{=/2/...:session_name}"), "on...");
        assert_eq!(ex("#{p5:session_name}"), "one  ");
        assert_eq!(ex("#{p-5:session_name}"), "  one");
        assert_eq!(ex("#{b:pane_current_path}"), "tmp");
        assert_eq!(ex("#{d:pane_current_path}"), "/");
        assert_eq!(ex("#{q:pane_current_path}"), "/tmp");
        assert_eq!(ex("#{l:session_name}"), "session_name");
        assert_eq!(ex("#{l:#{session_name}}"), "#{session_name}");
        assert_eq!(ex("#{n:session_name}"), "3");
        assert_eq!(ex("#{w:session_name}"), "3");
        assert_eq!(ex("#{E:session_name}"), "one");
        assert_eq!(ex("#{E:#{session_name}}"), "one");
        assert_eq!(ex("#{b;d:pane_current_path}"), ".");
        assert_eq!(ex("#{n;w:session_name}"), "1");
    }

    #[test]
    fn time_inner() {
        if !local_is_utc() {
            return;
        }
        assert_eq!(ex("#{t:session_created}"), "Sat Dec 26 09:55:03 2026");
    }

    #[test]
    fn real_tool_shapes() {
        assert_eq!(ex("#{session_name}:#{window_index}.#{pane_index}"), "one:0.0");
        assert_eq!(ex("#{session_name}\t#{pane_id}"), "one\t%0");
        assert_eq!(ex("#{session_name}\u{1f}#{pane_id}"), "one\u{1f}%0");
    }

    #[test]
    fn style_and_command_are_not_run() {
        assert_eq!(ex("#[fg=red]hi"), "#[fg=red]hi");
        assert_eq!(ex("x#(echo hi)y"), "xy");
        assert_eq!(ex("$(echo hi)"), "$(echo hi)");
    }

    #[test]
    fn broken_and_fuzzed_formats_do_not_panic() {
        let f = facts();
        for c in [
            "#{", "#{?a", "#{==:a}", "#{!=:a}", "#{<:a}", "#{m:*,}", "#{s/a/b}",
            "#{p:", "#{=:", "#{=1/x:y}", "#{n", "##", "#", "#(", "#[]", "#{?#,#}",
        ] {
            let _ = expand(c, &f, 0);
        }
        let alphabet = "#{}?:,;=/abc";
        let mut state: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..20000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let len = (state as usize % 24) + 1;
            let mut s = String::new();
            for _ in 0..len {
                let idx = ((state >> 33) as usize) % alphabet.len();
                s.push(alphabet.as_bytes()[idx] as char);
                state = state.wrapping_mul(31).wrapping_add(7);
            }
            // Random values for the facts too, from the same characters, with
            // the title that expands to itself among them (fault 1). The start
            // value above is fixed, so a failure can be repeated.
            let title = if state.is_multiple_of(4) {
                "#{E:pane_title}".to_string()
            } else {
                let n = state as usize % 12;
                let mut v = String::new();
                for _ in 0..n {
                    let idx = ((state >> 17) as usize) % alphabet.len();
                    v.push(alphabet.as_bytes()[idx] as char);
                    state = state.wrapping_mul(31).wrapping_add(7);
                }
                v
            };
            let facts_f = |name: &str| {
                if name == "pane_title" {
                    Some(title.clone())
                } else {
                    f(name)
                }
            };
            let _ = expand(&s, &facts_f, 0);
        }
    }

    #[test]
    fn depth_and_size_limits_stop() {
        let f = facts();
        let deep = format!("{}{}{}", "#{?".repeat(200), "#{?1,a,b}", "}".repeat(200));
        let out = expand(&deep, &f, 0);
        assert!(out.len() < 1000);
        let big = format!("{}{}{}", "#{session_name}", "a".repeat(2_000_000), "");
        assert!(expand(&big, &f, 0).len() <= 1024 * 1024 + 16);
    }

    #[test]
    fn literal_commas_and_braces() {
        assert_eq!(ex("#{?session_name,a,b}"), "a");
        assert_eq!(expand("#{?session_name,a#,b,no}", &facts(), 0), "a,b");
        assert_eq!(expand("#{?session_name,a#}b#}c,no}", &facts(), 0), "a}b}c");
        assert_eq!(expand("#{session_name}##x", &facts(), 0), "one#x");
    }

    /// The same facts, with `pane_title` set to `title`.
    fn ex_title(title: &str, fmt: &str) -> String {
        let base = facts();
        let t = title.to_string();
        expand(
            fmt,
            &move |name| {
                if name == "pane_title" {
                    Some(t.clone())
                } else {
                    base(name)
                }
            },
            0,
        )
    }

    // Fault 3: `E` expands its value, also nested, on the one context.
    #[test]
    fn real_e_expands_its_value_nested() {
        assert_eq!(ex_title("#{E:session_name}", "#{E:pane_title}"), "one");
        assert_eq!(ex_title("zsh", "#{E:#{session_name}}"), "one");
    }

    // Fault 4: a case-insensitive substitution compares characters, not bytes.
    #[test]
    fn real_substitute_is_char_safe() {
        assert_eq!(ex_title("\u{130}", "#{s/i/x/i:pane_title}"), "\u{130}");
        assert_eq!(ex_title("x\u{130}y", "#{s/y/z/i:pane_title}"), "x\u{130}z");
    }

    // Fault 7: text inside a condition or a comparison expands like text outside.
    #[test]
    fn real_condition_and_comparison_text_expands() {
        assert_eq!(ex("#{?pane_active,#S,no}"), "one");
        assert_eq!(ex("#{?pane_active,a#(true)b,no}"), "ab");
        assert_eq!(ex("#{?pane_active,##,no}"), "#");
        assert_eq!(ex("#{?pane_active,#[fg=red]x,no}"), "#[fg=red]x");
        assert_eq!(ex("#{?#S,y,n}"), "y");
        assert_eq!(ex("#{==:#S,one}"), "1");
        assert_eq!(ex("#{s/n/#S/:session_name}"), "oonee");
        // A modifier value without `#{` is a NAME and stays one.
        assert_eq!(ex("#{=2:#S}"), "");
    }

    // Fault 1: `E` on a title that expands to itself ends and gives an empty text.
    #[test]
    fn limits_e_self_title_ends_empty() {
        let title = "#{E:pane_title}";
        assert_eq!(ex_title(title, "#{E:pane_title}"), "");
        assert_eq!(ex_title(title, "a#{E:pane_title}b"), "ab");
    }

    // Fault 2: a doubled title doubles at every level but ends within a second,
    // by steps_left, and the result stays under 1 MB.
    #[test]
    fn limits_e_doubled_title_ends_by_steps() {
        let title = "#{E:pane_title}#{E:pane_title}";
        let start = std::time::Instant::now();
        let out = ex_title(title, "#{E:pane_title}");
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        assert!(out.len() <= 1024 * 1024);
        assert_eq!(out, "");
    }

    // Fault 5: a pad width outside the range of i32 does no padding; a width in
    // the range pads and the result stays under 1 MB.
    #[test]
    fn limits_pad_width_out_of_range_does_no_padding() {
        assert_eq!(ex("#{p99999999999:session_name}"), "one");
        assert_eq!(ex("#{p-99999999999:session_name}"), "one");
        let out = ex("#{p2000000000:session_name}");
        assert!(out.len() <= 1024 * 1024);
        assert_eq!(ex("#{p20:session_name}"), "one                 ");
        assert_eq!(ex("#{p-20:session_name}"), "                 one");
    }

    // Rework point 2: a chain applies a letter once. `#{q;q:@b}` is `#{q:@b}`,
    // so a repeated letter does not double a value again and again.
    #[test]
    fn limits_chain_letter_counts_once() {
        // The title is one backslash. One `q` quotes it to two; twenty-two `q`s
        // quote the same two, they do not double it 22 times.
        let q22 = format!("#{{{}:pane_title}}", "q;".repeat(22));
        assert_eq!(ex_title("\\", &q22), "\\\\");
        // The same letter in a chain counts once: `#{q;q:pane_title}` is
        // `#{q:pane_title}`.
        assert_eq!(ex("#{q;q:pane_title}"), ex("#{q:pane_title}"));
        // The chain on a plain title stays under the output budget.
        let out = ex_title("zsh", &q22);
        assert!(out.len() <= 1024 * 1024);
        // The length `eval_expr` returns is bounded too (rework point 3).
        let f = facts();
        let t = "\\".to_string();
        let facts_title = move |name: &str| {
            if name == "pane_title" {
                Some(t.clone())
            } else {
                f(name)
            }
        };
        let mut ctx = Ctx::new(&facts_title, 0);
        let val = ctx.eval_expr(&q22[2..q22.len() - 1]);
        assert_eq!(val, "\\\\");
    }

    // Rework point 1: a substitution of a big text with a big replacement is
    // bounded by the room that is left, not built in full. 3000 spaces as text
    // and 3000 spaces as replacement made 9 MB before; now it stops at the
    // budget, and the length `eval_expr` returns is bounded too.
    #[test]
    fn limits_substitution_of_big_text_and_replacement_stays_bounded() {
        let text = " ".repeat(3000);
        let repl = " ".repeat(3000);
        // The pattern is a space, so every space in the text becomes the
        // replacement; the old code built 3000 * 3000 bytes. Both branches: as
        // written, and `i`, which ignores case.
        for flag in ["", "/i"] {
            let fmt = format!("#{{s/ /{repl}{}:pane_title}}", if flag.is_empty() { "/" } else { flag });
            let out = ex_title(&text, &fmt);
            assert!(out.len() <= MAX_OUT, "expand returned {}", out.len());

            let f = facts();
            let t = text.clone();
            let facts_title = move |name: &str| {
                if name == "pane_title" {
                    Some(t.clone())
                } else {
                    f(name)
                }
            };
            let mut ctx = Ctx::new(&facts_title, 0);
            let val = ctx.eval_expr(&fmt[2..fmt.len() - 1]);
            assert!(val.len() <= MAX_OUT, "eval_expr returned {}", val.len());
            // It did substitute: the text alone is 3000 bytes.
            assert!(val.len() > MAX_OUT / 2, "nothing was substituted: {}", val.len());
        }
    }

    // Fault 6 / rework point 3: nested substitutions around `a` stay under the
    // output budget, and the length `eval_expr` returns is bounded too, not
    // only the result of `expand` (which is always cut). Three levels give
    // exactly 1000 `a`.
    #[test]
    fn limits_nested_substitutions_stay_under_one_mb() {
        // The old form `{{#s/...` gives `{#s/`, not `#{s/`, so it tested
        // nothing. The form below nests for real: each level is
        // `#{s/a/aaaaaaaaaa/:<inner>}`, so `#{fmt}` holds the level inside.
        let mut fmt = "#{pane_title}".to_string();
        for _ in 0..3 {
            fmt = format!("#{{s/a/aaaaaaaaaa/:{}}}", fmt);
        }
        // Three levels of ten `a` around one `a`: 1 -> 10 -> 100 -> 1000.
        let out = ex_title("a", &fmt);
        assert_eq!(out, "a".repeat(1000));
        assert!(out.len() <= 1024 * 1024);

        // The length `eval_expr` returns is bounded as well: a deep nest does
        // not build a huge text before the budget cuts it.
        let mut deep = "#{pane_title}".to_string();
        for _ in 0..9 {
            deep = format!("#{{s/a/aaaaaaaaaa/:{}}}", deep);
        }
        let f = facts();
        let t = "a".to_string();
        let facts_title = move |name: &str| {
            if name == "pane_title" {
                Some(t.clone())
            } else {
                f(name)
            }
        };
        let mut ctx = Ctx::new(&facts_title, 0);
        let val = ctx.eval_expr(&deep[2..deep.len() - 1]);
        assert!(val.len() <= 1024 * 1024, "eval_expr returned {}", val.len());
    }

    // Rework point 8: `##` is one unit in `parse_braced`, as it already is in
    // `split_top_level_comma_parts`, so `##}` is a hash then the closing brace,
    // not an escaped brace.
    #[test]
    fn real_double_hash_is_one_unit() {
        assert_eq!(ex("#{?session_name,a,##}"), "a");
        assert_eq!(ex("#{==:##,##}"), "1");
    }

    // Rework point 9: a condition with fewer than three parts, and a comparison
    // or `m` without a comma, END the output, as a missing brace does. It ends
    // ONLY the one text it stands in; what is around that text goes on.
    #[test]
    fn real_broken_forms_end_their_text() {
        // A condition with fewer than three parts ends the text.
        assert_eq!(ex("x#{?session_name,a}y"), "x");
        assert_eq!(ex("x#{?#{session_name},a}y"), "x");
        assert_eq!(ex("x#{?0,a}y"), "x");
        // A comparison or `m` without a comma ends the text.
        assert_eq!(ex("x#{==:a}y"), "x");
        assert_eq!(ex("x#{m:a}y"), "x");
        // The broken form ends ONLY its own text; what is around it goes on.
        assert_eq!(ex("x#{?session_name,a#{?b}c,n}y"), "xay");
        assert_eq!(ex("x#{==:a#{?b}c,a}y"), "x1y");
        assert_eq!(ex("x#{?#{?b},t,n}y"), "xny");
        assert_eq!(ex("x#{n:#{?b}zz}y"), "x0y");
        assert_eq!(ex("x#{s/n/#{?b}/:session_name}y"), "xoey");
    }

    // Rework point 9, the `E` line: a title that holds a broken form expands
    // only up to it, and the text around the title goes on.
    #[test]
    fn real_broken_form_in_title_ends_only_the_title() {
        assert_eq!(ex_title("p#{?b}q", "x#{E:pane_title}y"), "xpy");
    }

    // Rework point 10: `=` with something that is no number does not cut; the
    // value is still resolved and printed.
    #[test]
    fn real_trim_with_non_number_limit_does_not_cut() {
        assert_eq!(ex("x#{=a:session_name}y"), "xoney");
    }

    // Fault 8: a matcher pattern of more than 1000 characters gives 0.
    #[test]
    fn limits_match_pattern_over_1000_gives_zero() {
        let long = "*".repeat(1001);
        let fmt = format!("#{{m:{},one}}", long);
        assert_eq!(ex(&fmt), "0");
        let short = "*".repeat(1000);
        let fmt = format!("#{{m:{},one}}", short);
        assert_eq!(ex(&fmt), "1");
    }

    // Point 14: 90 levels of condition give x; 200 levels end without a panic
    // and do not give x.
    #[test]
    fn limits_depth_90_gives_x_200_does_not() {
        let open = "#{?pane_active,";
        let close = ",n}";
        let fmt90 = format!("{}x{}", open.repeat(90), close.repeat(90));
        assert_eq!(ex(&fmt90), "x");
        let fmt200 = format!("{}x{}", open.repeat(200), close.repeat(200));
        let out = ex(&fmt200);
        assert!(!out.contains('x'));
        assert!(out.len() <= 1024 * 1024);
    }

    // Point 13: the condition and comparison lines, with the escaped forms.
    #[test]
    fn real_condition_escaped_forms() {
        assert_eq!(ex("#{?session_name,a}"), "");
        assert_eq!(ex("#{?session_name,a#,b,c}"), "a,b");
        assert_eq!(ex("#{?session_name,a#}b,c}"), "a}b");
        assert_eq!(ex("#{==:a#,b,a#,b}"), "1");
        assert_eq!(ex("#{==:a#,b,ab}"), "0");
    }

    // Point 11: the ctime form in local time. The pure part takes a filled
    // `tm`; a test fills it with `gmtime_r` and reads the same code path.
    #[test]
    fn real_time_ctime_from_filled_tm() {
        let z: i64 = 1700000000;
        let t = z as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        assert!(!unsafe { libc::gmtime_r(&t, &mut tm) }.is_null());
        assert_eq!(ctime_from_tm(&tm), "Tue Nov 14 22:13:20 2023");
    }

    // Point 11, the real way: this test program is started again with TZ=JST-9
    // and the inner test prints `#{t:@z}`; it must contain the JST string. No
    // `set_var` in the test program itself.
    #[test]
    fn real_time_local_zone_is_jst() {
        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                "tmux::format::tests::real_time_local_zone_inner",
                "--nocapture",
            ])
            .env("TZ", "JST-9")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("Wed Nov 15 07:13:20 2023"),
            "stdout: {stdout}"
        );
        assert!(output.status.success());
    }

    #[test]
    fn real_time_local_zone_inner() {
        // `@z` is a fact with the value 1700000000. In JST that is
        // Wed Nov 15 07:13:20 2023.
        let facts = |name: &str| {
            if name == "@z" {
                Some("1700000000".to_string())
            } else {
                super::super::facts::Facts::default().value(name)
            }
        };
        let out = expand("#{t:@z}", &facts, 0);
        println!("t-at-z = {out}");
    }

    // Point 12: the `t` forms. The value is a fact holding an epoch; the pure
    // part is filled with `gmtime_r`, so the expected strings are the UTC ones.
    #[test]
    fn real_time_forms_inner() {
        if !local_is_utc() {
            return;
        }
        let facts = |name: &str| {
            if name == "@z" {
                Some("1700000000".to_string())
            } else {
                super::super::facts::Facts::default().value(name)
            }
        };
        let e = |fmt: &str| expand(fmt, &facts, 0);
        assert_eq!(e("#{t:@z}"), "Tue Nov 14 22:13:20 2023");
        assert_eq!(e("#{t/f/%Y:@z}"), "2023");
        assert_eq!(e("#{t/f/%%Y:@z}"), "%Y");
        assert_eq!(e("#{t/f/%Y-%m-%d %H#:%M:@z}"), "2023-11-14 22:13");
        assert_eq!(e("#{t/f/:@z}"), "Tue Nov 14 22:13:20 2023");
        assert_eq!(e("#{t/x:@z}"), "Tue Nov 14 22:13:20 2023");
        // A name the facts do not hold, and the value 0, give an empty text.
        assert_eq!(e("#{t:session_name}"), "");
        assert_eq!(e("#{t:nothing}"), "");
        assert_eq!(e("#{t:0}"), "");
    }

    // Point 12: the age form, `now` minus the time. Measured at 2026-12-27
    // 03:50 UTC (epoch 1798343400).
    #[test]
    fn real_time_age_forms_inner() {
        if !local_is_utc() {
            return;
        }
        let now: i64 = 1798343400;
        let facts = |name: &str| {
            match name {
                "one_hour" => Some("1798339800".to_string()),
                "d26" => Some("1798243200".to_string()),
                "d17" => Some("1797465600".to_string()),
                "d1130" => Some("1795996800".to_string()),
                "d1117" => Some("1794873600".to_string()),
                "d302" => Some("1772409600".to_string()),
                "d1228" => Some("1766880000".to_string()),
                "d1222" => Some("1766361600".to_string()),
                "tomorrow" => Some("1798433400".to_string()),
                // Rework point 6: 2023-12-20 seen on 2026-11-15.
                "d2023" => Some("1703030400".to_string()),
                _ => super::super::facts::Facts::default().value(name),
            }
        };
        let e = |fmt: &str| expand(fmt, &facts, now);
        let e_with_now = |fmt: &str, n: i64| expand(fmt, &facts, n);
        // Rework point 6: `%d%b` is only for the same year, or for EXACTLY last
        // year in a later month. 2023-12-20 seen on 2026-11-15 is an earlier
        // year than last, so it gives `%h%y`, `Dec23`, not `20Dec`.
        assert_eq!(e_with_now("#{t/p:d2023}", 1794700800), "Dec23");
        assert_eq!(e("#{t/p:one_hour}"), "02:50");
        assert_eq!(e("#{t/p:d26}"), "Sat26");
        assert_eq!(e("#{t/p:d17}"), "Thu17");
        assert_eq!(e("#{t/p:d1130}"), "Mon30");
        assert_eq!(e("#{t/p:d1117}"), "17Nov");
        assert_eq!(e("#{t/p:d302}"), "02Mar");
        assert_eq!(e("#{t/p:d1228}"), "Dec25");
        assert_eq!(e("#{t/p:d1222}"), "Dec25");
        assert_eq!(e("#{t/p:tomorrow}"), "04:50");
    }
}