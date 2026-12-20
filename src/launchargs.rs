//! Argument parsing for `tuiui launch`, kept pure so it can be tested without
//! a daemon.

use std::path::{Path, PathBuf};

pub const USAGE: &str = "usage: tuiui launch [--place <id>] [--cwd DIR] [--name NAME] [--max] [--json] [--answer 'TEXT=KEYS'] [--answer-timeout SECS] <command> [args...]";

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
    /// `--answer 'TEXT=KEYS'` rules, in the order given (repeatable).
    pub answers: Vec<crate::autoanswer::AnswerSpec>,
    /// `--answer-timeout` seconds (default 60, accepted range 1 to 600).
    pub answer_timeout: u64,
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
        answers: Vec::new(),
        answer_timeout: 60,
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
            "--answer" => {
                let raw = value(&mut i, "--answer")?;
                out.answers.push(parse_answer(&raw)?);
            }
            "--answer-timeout" => {
                let raw = value(&mut i, "--answer-timeout")?;
                let secs: u64 = raw.parse().map_err(|_| {
                    format!("--answer-timeout {raw}: not a number of seconds\n{USAGE}")
                })?;
                if !(1..=600).contains(&secs) {
                    return Err(format!("--answer-timeout {raw}: must be between 1 and 600 seconds\n{USAGE}"));
                }
                out.answer_timeout = secs;
            }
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

/// Parse one `--answer 'TEXT=KEYS'` rule. The split is on the LAST `=`, so a
/// key list may contain `=` (it does not today, but TEXT may). An empty TEXT
/// or an unknown key name is a usage error (the CLI exits 2).
pub(crate) fn parse_answer(raw: &str) -> Result<crate::autoanswer::AnswerSpec, String> {
    let Some((text, keys)) = raw.rsplit_once('=') else {
        return Err(format!("--answer {raw:?}: expected TEXT=KEYS\n{USAGE}"));
    };
    if text.is_empty() {
        return Err(format!("--answer {raw:?}: TEXT must not be empty\n{USAGE}"));
    }
    let bytes = crate::sendkeys::encode_keys(keys)
        .map_err(|e| format!("--answer {raw:?}: {e}\n{USAGE}"))?;
    Ok(crate::autoanswer::AnswerSpec { text: text.to_string(), keys: bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answer_splits_on_the_last_equals() {
        let a = parse_answer("❯ 1. Yes=Enter").unwrap();
        assert_eq!(a.text, "❯ 1. Yes");
        assert_eq!(a.keys, b"\r");
    }

    #[test]
    fn answer_accepts_key_lists() {
        let a = parse_answer("Yes=Down Enter").unwrap();
        assert_eq!(a.text, "Yes");
        assert_eq!(a.keys, b"\x1b[B\r");
    }

    #[test]
    fn answer_rejects_empty_text_and_unknown_keys() {
        assert!(parse_answer("=Enter").is_err());
        assert!(parse_answer("Yes").is_err(), "no = at all");
        assert!(parse_answer("Yes=Wobble").is_err(), "unknown key name");
    }

    #[test]
    fn launch_accepts_answer_flags() {
        let la = parse_launch_args(
            &["--answer".into(), "Yes=Enter".into(), "--answer-timeout".into(), "5".into(), "sh".into()],
            Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(la.answers.len(), 1);
        assert_eq!(la.answers[0].text, "Yes");
        assert_eq!(la.answer_timeout, 5);
        assert_eq!(la.command, "sh");
    }

    #[test]
    fn launch_rejects_bad_answer_timeout() {
        assert!(parse_launch_args(&["--answer-timeout".into(), "0".into(), "sh".into()], Path::new("/tmp")).is_err());
        assert!(parse_launch_args(&["--answer-timeout".into(), "601".into(), "sh".into()], Path::new("/tmp")).is_err());
        assert!(parse_launch_args(&["--answer-timeout".into(), "x".into(), "sh".into()], Path::new("/tmp")).is_err());
    }
}
