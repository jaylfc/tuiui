//! Argument parsing and output text for `tuiui send`, kept pure so it can be
//! tested without an apphost.

pub const USAGE: &str = "usage: tuiui send <app> [--enter] [--keys] [--json] [--] <text...>";

/// Parsed `tuiui send` command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendArgs {
    /// The app target: an id or a name, resolved by `target::resolve_app`.
    pub app: String,
    /// Append `\r` (Enter) after the text.
    pub enter: bool,
    /// Read the text as space-separated key names (`Enter`, `C-c`, `Up`).
    pub keys: bool,
    pub json: bool,
    /// The text words joined with single spaces.
    pub text: String,
}

/// Parse the arguments after `send`. `--enter`, `--keys` and `--json` are
/// recognised only BEFORE `--`; everything after it is text, so
/// `send 5 -- --json` sends the literal `--json`. The first bare word is the
/// app target and the rest are text words. Errors are usage errors.
pub fn parse(args: &[String]) -> Result<SendArgs, String> {
    let (mut enter, mut keys, mut json) = (false, false, false);
    let mut app: Option<String> = None;
    let mut words: Vec<&str> = Vec::new();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        i += 1;
        match a.as_str() {
            "--enter" => enter = true,
            "--keys" => keys = true,
            "--json" => json = true,
            "--" => {
                words.extend(args[i..].iter().map(String::as_str));
                break;
            }
            v if v.starts_with("--") => return Err(format!("unknown option {v}\n{USAGE}")),
            v if app.is_none() && v.starts_with('-') => return Err(format!("unknown option {v}\n{USAGE}")),
            v if app.is_none() => {
                app = Some(v.to_string());
            }
            v => words.push(v),
        }
    }
    let app = app.ok_or_else(|| USAGE.to_string())?;
    if words.is_empty() {
        return Err(USAGE.to_string());
    }
    Ok(SendArgs { app, enter, keys, json, text: words.join(" ") })
}

/// The `--json` success line: `{"app":ID,"bytes":N}`.
pub fn json_line(app: u64, bytes: usize) -> String {
    serde_json::json!({ "app": app, "bytes": bytes }).to_string()
}
