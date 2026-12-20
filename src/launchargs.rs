//! Argument parsing for `tuiui launch`, kept pure so it can be tested without
//! a daemon.

use std::path::{Path, PathBuf};

pub const USAGE: &str = "usage: tuiui launch [--place <id>] [--cwd DIR] [--name NAME] [--max] [--json] <command> [args...]";

/// Parsed `tuiui launch` command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchArgs {
    pub place: Option<String>,
    /// Absolute, existing directory.
    pub cwd: Option<PathBuf>,
    pub name: Option<String>,
    pub json: bool,
    /// Open the window maximized (`--max`).
    pub maximized: bool,
    pub command: String,
    pub args: Vec<String>,
}

/// Parse the arguments after `launch`. Flags are recognised only BEFORE the
/// command; everything from the command on is passed through untouched.
/// A relative `--cwd` is resolved against `cur_dir`. Every error is a usage
/// error (the CLI exits 2).
pub fn parse_launch_args(args: &[String], cur_dir: &Path) -> Result<LaunchArgs, String> {
    let mut out = LaunchArgs {
        place: None,
        cwd: None,
        name: None,
        json: false,
        maximized: false,
        command: String::new(),
        args: Vec::new(),
    };
    let mut i = 0;
    let value = |i: &mut usize, flag: &str| -> Result<String, String> {
        *i += 1;
        args.get(*i).cloned().ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
    };
    while let Some(a) = args.get(i) {
        match a.as_str() {
            "--json" => out.json = true,
            "--max" => out.maximized = true,
            "--place" => out.place = Some(value(&mut i, "--place")?),
            "--name" => {
                let name = value(&mut i, "--name")?;
                // Neither could ever be used as an app target.
                if name.trim().is_empty() {
                    return Err("--name must not be empty".to_string());
                }
                if crate::target::reads_as_id(&name) {
                    return Err(format!("--name {name}: a number is always read as an app id"));
                }
                out.name = Some(name);
            }
            "--cwd" => {
                let raw = value(&mut i, "--cwd")?;
                let path = cur_dir.join(&raw);
                if !path.is_dir() {
                    return Err(format!("--cwd {raw}: not an existing directory"));
                }
                out.cwd = Some(path);
            }
            "--" => {
                i += 1;
                break;
            }
            f if f.starts_with("--") => return Err(format!("unknown flag {f}\n{USAGE}")),
            _ => break,
        }
        i += 1;
    }
    let Some(command) = args.get(i) else {
        return Err(USAGE.to_string());
    };
    out.command = command.clone();
    out.args = args[i + 1..].to_vec();
    Ok(out)
}
