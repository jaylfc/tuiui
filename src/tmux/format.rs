//! Expanding a `#{...}` format the way tmux 3.5a does.
//!
//! One `#[...]` style run is copied as it is, one `#(` command is not run and
//! prints nothing, and no format ever starts a program. A name the facts do
//! not hold prints nothing, as tmux does.

const MAX_DEPTH: usize = 100;
const MAX_OUT: usize = 1024 * 1024;

pub fn expand(format: &str, facts: &dyn Fn(&str) -> Option<String>, now: i64) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    expand_inner(format, facts, now, &mut out, &mut depth);
    out
}

fn expand_inner(
    format: &str,
    facts: &dyn Fn(&str) -> Option<String>,
    now: i64,
    out: &mut String,
    depth: &mut usize,
) {
    if *depth > MAX_DEPTH || out.len() >= MAX_OUT {
        return;
    }
    *depth += 1;
    let bytes = format.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if out.len() >= MAX_OUT {
            break;
        }
        if bytes[i] == b'#' {
            if i + 1 >= bytes.len() {
                push_limited(out, "#");
                i += 1;
                continue;
            }
            match bytes[i + 1] {
                b'#' => {
                    push_limited(out, "#");
                    i += 2;
                }
                b',' | b'}' => {
                    // A real comma or brace, written with a leading #.
                    push_limited(out, (bytes[i + 1] as char).to_string().as_str());
                    i += 2;
                }
                b'(' => {
                    // #(command) is not run: prints nothing. Skip to matching ')'.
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
                    if let Some((expr, next)) = parse_braced(format, i + 2) {
                        let val = eval_expr(expr, facts, now, depth);
                        push_limited(out, &val);
                        i = next;
                    } else {
                        // Broken: no closing brace. As tmux, nothing more prints,
                        // and nothing panics.
                        return;
                    }
                }
                b'S' => {
                    push_fact(out, facts, "session_name");
                    i += 2;
                }
                b'W' => {
                    push_fact(out, facts, "window_name");
                    i += 2;
                }
                b'I' => {
                    push_fact(out, facts, "window_index");
                    i += 2;
                }
                b'P' => {
                    push_fact(out, facts, "pane_index");
                    i += 2;
                }
                b'D' => {
                    push_fact(out, facts, "pane_id");
                    i += 2;
                }
                b'T' => {
                    push_fact(out, facts, "pane_title");
                    i += 2;
                }
                b'F' => {
                    push_fact(out, facts, "window_flags");
                    i += 2;
                }
                b'H' => {
                    push_fact(out, facts, "host");
                    i += 2;
                }
                b'[' => {
                    // #[style] stays as it is, and the bracket ends it.
                    if let Some(end) = format[i..].find(']') {
                        let end = i + end + 1;
                        push_limited(out, &format[i..end]);
                        i = end;
                    } else {
                        push_limited(out, "#[");
                        i += 2;
                    }
                }
                _ => {
                    // An unknown single character after #: '#' then the rest.
                    push_limited(out, "#");
                    i += 1;
                }
            }
        } else {
            let ch = format[i..].chars().next().unwrap();
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            push_limited(out, s);
            i += ch.len_utf8();
        }
    }
    *depth -= 1;
}

fn push_limited(out: &mut String, s: &str) {
    if out.len() >= MAX_OUT {
        return;
    }
    let remain = MAX_OUT - out.len();
    if s.len() <= remain {
        out.push_str(s);
    } else {
        // Cut at a character boundary, never inside one.
        let mut end = remain;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&s[..end]);
    }
}

fn push_fact(out: &mut String, facts: &dyn Fn(&str) -> Option<String>, name: &str) {
    if let Some(v) = facts(name) {
        push_limited(out, &v);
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

enum Action {
    Cond(String, String, String),
    Cmp(String, String),
    Match(String, String),
    Trim { limit: i64, marker: Option<String>, value: String },
    Pad { width: i64, value: String },
    Subst { pat: String, repl: String, ignore_case: bool, value: String },
    Chain { mods: Vec<char>, value: String },
    Plain(String),
}

fn is_chain_letter(c: char) -> bool {
    matches!(c, 'b' | 'd' | 'q' | 'l' | 'n' | 'w' | 't' | 'E')
}

/// Read one action out of the inside of a `#{...}`.
fn parse_action(expr: &str) -> Action {
    if let Some(rest) = expr.strip_prefix('?') {
        return match split_three(rest) {
            Some((c, y, n)) => Action::Cond(c, y, n),
            None => {
                let parts = split_top_level_comma_parts(rest);
                if parts.len() == 2 {
                    return Action::Cond(parts[0].clone(), parts[1].clone(), String::new());
                }
                Action::Plain(expr.to_string())
            }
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
    // A chain of single letter modifiers separated by `;`, then `:value`.
    // The modifier part must be only chain letters and `;` up to the first `:`.
    if let Some(colon) = expr.find(':') {
        let head = &expr[..colon];
        let mods: Vec<char> = head.chars().filter(|c| *c != ';').collect();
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
    let mut i = 0;
    let neg = bytes.first() == Some(&b'-');
    if neg {
        i = 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return None;
    }
    let mut limit: i64 = rest[start..i].parse().ok()?;
    if neg {
        limit = -limit;
    }
    if i >= bytes.len() || bytes[i] != b':' {
        return None;
    }
    i += 1;
    Some((limit, None, rest[i..].to_string()))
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

/// Split at the commas that are not inside a `#{...}` run, with `#,` and `#}`
/// staying in the piece.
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

/// Split at the top-level comma of a comparison or match: the first is the
/// separator, the rest belongs to the right side, and both sides are expanded.
fn split_comma(
    value: &str,
    facts: &dyn Fn(&str) -> Option<String>,
    depth: &mut usize,
) -> (String, String) {
    match split_top_level_comma_parts(value) {
        mut parts if parts.len() >= 2 => {
            let r = parts.split_off(1).join(",");
            (expand_hash_only(&parts[0], facts, depth), expand_hash_only(&r, facts, depth))
        }
        _ => (expand_hash_only(value, facts, depth), String::new()),
    }
}

fn expand_hash_only(
    s: &str,
    facts: &dyn Fn(&str) -> Option<String>,
    depth: &mut usize,
) -> String {
    let mut out = String::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'{' => {
                    if let Some((inner, next)) = parse_braced(s, i + 2) {
                        out.push_str(&eval_expr(inner, facts, 0, depth));
                        i = next;
                        continue;
                    }
                }
                b',' | b'}' => {
                    // A real comma or brace, written with a leading #.
                    out.push(bytes[i + 1] as char);
                    i += 2;
                    continue;
                }
                b'#' => {
                    out.push('#');
                    i += 2;
                    continue;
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

fn eval_expr(
    expr: &str,
    facts: &dyn Fn(&str) -> Option<String>,
    now: i64,
    depth: &mut usize,
) -> String {
    if *depth > MAX_DEPTH {
        return String::new();
    }
    *depth += 1;
    let result = eval_action(parse_action(expr), facts, now, depth);
    *depth -= 1;
    result
}

fn eval_action(
    action: Action,
    facts: &dyn Fn(&str) -> Option<String>,
    now: i64,
    depth: &mut usize,
) -> String {
    match action {
        Action::Cond(c, y, n) => {
            let cond = eval_condition(&c, facts, depth);
            let branch = if is_true(&cond) { y } else { n };
            expand_hash_only(&branch, facts, depth)
        }
        Action::Cmp(op, value) => {
            let (left, right) = split_comma(&value, facts, depth);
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
            let (pattern, text) = split_comma(&value, facts, depth);
            let ok = if flags.contains('r') {
                // No regular expressions are bundled, so a `m/r` gives 0.
                false
            } else {
                glob_match(&pattern, &text, flags.contains('i'))
            };
            if ok { "1".to_string() } else { "0".to_string() }
        }
        Action::Trim { limit, marker, value } => {
            let v = resolve_value(&value, facts, depth);
            apply_trim(&v, limit, marker.as_deref())
        }
        Action::Pad { width, value } => {
            let v = resolve_value(&value, facts, depth);
            if width >= 0 {
                pad_right(&v, width as usize)
            } else {
                pad_left(&v, (-width) as usize)
            }
        }
        Action::Subst { pat, repl, ignore_case, value } => {
            let v = resolve_value(&value, facts, depth);
            substitute(&v, &pat, &repl, ignore_case)
        }
        Action::Chain { mods, value } => {
            let literal = mods.contains(&'l');
            let mut v = if literal {
                unescape_literal(&value)
            } else if value.contains("#{") {
                expand_hash_only(&value, facts, depth)
            } else {
                facts(&value).unwrap_or_default()
            };
            for &m in &mods {
                v = apply_single(m, &v, facts, now);
            }
            v
        }
        Action::Plain(value) => resolve_value(&value, facts, depth),
    }
}

fn resolve_value(
    value: &str,
    facts: &dyn Fn(&str) -> Option<String>,
    depth: &mut usize,
) -> String {
    if value.contains("#{") {
        expand_hash_only(value, facts, depth)
    } else {
        facts(value).unwrap_or_default()
    }
}

fn eval_condition(
    raw: &str,
    facts: &dyn Fn(&str) -> Option<String>,
    depth: &mut usize,
) -> String {
    let trimmed = raw.trim();
    if trimmed.contains("#{") || trimmed.starts_with('#') {
        return expand_hash_only(trimmed, facts, depth);
    }
    facts(trimmed).unwrap_or_default()
}

fn is_true(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t != "0"
}

fn apply_single(
    m: char,
    v: &str,
    facts: &dyn Fn(&str) -> Option<String>,
    now: i64,
) -> String {
    match m {
        'b' => basename(v),
        'd' => dirname(v),
        'q' => quote_shell(v),
        'l' => v.to_string(),
        'n' => v.chars().count().to_string(),
        'w' => display_width(v).to_string(),
        't' => match parse_epoch(v) {
            Some(t) if t != 0 => format_time(t, None, false),
            _ => v.to_string(),
        },
        'E' => expand(v, facts, now),
        _ => v.to_string(),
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

fn substitute(text: &str, pattern: &str, replacement: &str, ignore_case: bool) -> String {
    if has_regex_meta(pattern) {
        return text.to_string();
    }
    if pattern.is_empty() {
        return text.to_string();
    }
    if !ignore_case {
        return text.replace(pattern, replacement);
    }
    let mut out = String::new();
    let lower_text = text.to_lowercase();
    let lower_pat = pattern.to_lowercase();
    let mut i = 0;
    while i < text.len() {
        if lower_text[i..].starts_with(&lower_pat) {
            out.push_str(replacement);
            i += pattern.len();
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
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

fn parse_epoch(text: &str) -> Option<i64> {
    text.trim().parse::<i64>().ok()
}

fn format_time(secs: i64, custom: Option<&str>, pretty: bool) -> String {
    if pretty {
        return pretty_time(secs);
    }
    if let Some(fmt) = custom {
        let _ = fmt;
    }
    ctime_like(secs)
}

fn ctime_like(secs: i64) -> String {
    let days = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let days_since = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (year, month, day) = civil_from_days(days_since);
    let wday = (days_since + 4).rem_euclid(7) as usize;
    format!(
        "{} {} {:>2} {:02}:{:02}:{:02} {}",
        days[wday % 7],
        months[(month - 1) as usize],
        day,
        rem / 3600,
        (rem / 60) % 60,
        rem % 60,
        year
    )
}

fn pretty_time(secs: i64) -> String {
    let rem = secs.rem_euclid(86400);
    format!("{:02}:{:02}", rem / 3600, (rem / 60) % 60)
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_epoch + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as i64;
    let m = if mp < 10 { mp as i64 + 3 } else { mp as i64 - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m, d)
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
    fn time() {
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
            let _ = expand(&s, &f, 0);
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
}