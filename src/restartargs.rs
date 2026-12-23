//! Argument parsing and output text for `tuiui restart`, kept pure so it can
//! be tested without an apphost.

pub const USAGE: &str = "usage: tuiui restart [--confirm CODE] <app> [--cwd DIR] [--json] [-- <cmd> [args...]]";

/// The apphost protocol that introduced `Respawn`.
pub const MIN_PROTO: u32 = 7;

/// Parsed `tuiui restart` command line. `None` means "reuse the app's
/// previous launch value".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartArgs {
    /// The app target: an id or a name, resolved by `target::resolve_app`.
    pub app: String,
    pub json: bool,
    pub cwd: Option<String>,
    pub cmd: Option<String>,
    pub args: Option<Vec<String>>,
}

/// Parse the arguments after `restart`. `--json` and `--cwd` are recognised
/// only BEFORE `--`; everything after `--` is the replacement command and is
/// passed through untouched. A bare `--` with nothing after it means "reuse
/// the stored launch" (cmd and args both `None`). Errors are usage errors.
pub fn parse(args: &[String]) -> Result<RestartArgs, String> {
    let mut out = RestartArgs { app: String::new(), json: false, cwd: None, cmd: None, args: None };
    let mut app: Option<String> = None;
    let mut i = 0;
    while let Some(a) = args.get(i) {
        match a.as_str() {
            "--json" => out.json = true,
            "--cwd" => {
                i += 1;
                out.cwd = Some(args.get(i).cloned().ok_or_else(|| format!("--cwd needs a value\n{USAGE}"))?);
            }
            "--" => {
                if let Some(cmd) = args.get(i + 1) {
                    out.cmd = Some(cmd.clone());
                    out.args = Some(args[i + 2..].to_vec());
                }
                break;
            }
            v if v.starts_with('-') => return Err(format!("unknown option {v}\n{USAGE}")),
            v => {
                if app.is_some() {
                    return Err(format!("only one app target allowed\n{USAGE}"));
                }
                app = Some(v.to_string());
            }
        }
        i += 1;
    }
    out.app = app.ok_or_else(|| USAGE.to_string())?;
    Ok(out)
}

/// The success line: `restarted app <id> (pid <pid>)`, `-` when no pid.
pub fn plain_line(app: u64, pid: Option<u32>) -> String {
    let pid = pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into());
    format!("restarted app {app} (pid {pid})")
}

/// The `--json` success line: `{"app":ID,"pid":PID|null}`.
pub fn json_line(app: u64, pid: Option<u32>) -> String {
    serde_json::json!({ "app": app, "pid": pid }).to_string()
}

/// What to print when the running apphost predates `Respawn`.
pub fn too_old_message(proto: u32) -> String {
    format!(
        "tuiui: the running app server is too old for restart (proto {proto}, needs {MIN_PROTO}). \
         It updates the next time the app server starts, for example after `tuiui kill`, which closes ALL apps and asks first."
    )
}
