//! Which coding tool runs in an app's terminal right now, whether tuiui
//! started it or a person typed its name into a shell.
//!
//! It asks the system which programs are in front in that terminal and
//! compares their names with a fixed list. Screen text is never read, and a
//! program that is not on the list is no tool. Only names from the list are
//! ever reported, never a raw process name.

use crate::procs::Proc;

/// Tool name, the program names it runs under, and where its script lies when
/// that script has a general name: npm packages, and install folders with their
/// parent, so that a source folder of the same name does not count. One that
/// ends in `.js` is the script itself.
const TOOLS: &[(&str, &[&str], &[&str])] = &[
    ("claude", &["claude"], &["node_modules/@anthropic-ai/claude-code"]),
    ("kilo", &["kilo", "kilocode"], &["node_modules/@kilocode/cli"]),
    ("grok", &["grok"], &["node_modules/@xai-official/grok"]),
    ("antigravity", &["agy"], &[]),
    ("hermes", &["hermes", "hermes-agent"], &["hermes-agent/ui-tui/dist/entry.js"]),
    ("codex", &["codex"], &["node_modules/@openai/codex"]),
    // Cursor also installs itself as `agent`, too general a name on its own.
    ("cursor", &["cursor-agent"], &["cursor-agent/versions"]),
    ("opencode", &["opencode"], &["node_modules/opencode-ai"]),
    (
        "pi",
        &["pi"],
        &["node_modules/@mariozechner/pi-coding-agent", "node_modules/@earendil-works/pi-coding-agent"],
    ),
    // Also installed as `cmd`, too general a name on its own.
    ("command-code", &["command-code", "commandcode", "cmdc"], &["node_modules/command-code"]),
    ("devin", &["devin"], &[]),
    ("muse-code", &["muse"], &[]),
    ("amp", &["amp"], &["node_modules/@ampcode/cli", "node_modules/@sourcegraph/amp"]),
    ("copilot", &["copilot"], &["node_modules/@github/copilot"]),
];

/// Programs that run a script, so the script is what counts.
const INTERPRETERS: &[&str] = &["node", "nodejs", "bun", "deno", "python"];
const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh", "fish", "ash"];

/// Interpreter options whose value is the next argument.
const WITH_VALUE: &[&str] = &["-r", "--require", "--import", "--loader", "--experimental-loader", "-W", "-X", "-o", "--env-file"];

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn by_name(name: &str) -> Option<&'static str> {
    TOOLS.iter().find(|(_, names, _)| names.contains(&name)).map(|t| t.0)
}

fn by_folder(path: &str) -> Option<&'static str> {
    TOOLS.iter().find(|(_, _, dirs)| dirs.iter().any(|d| if d.ends_with(".js") { path == *d || path.ends_with(&format!("/{d}")) } else { path.contains(&format!("/{d}/")) })).map(|t| t.0)
}

/// The tool a command line runs, if it is a known one. A tool's name as a
/// plain argument (`vim claude`, `node other.js claude`) does not count.
pub fn tool_of(argv: &[String]) -> Option<&'static str> {
    let program = argv.first()?;
    // A login shell's name starts with a dash.
    let name = base(program.strip_prefix('-').unwrap_or(program));
    if let Some(t) = by_name(name).or_else(|| by_folder(program)) {
        return Some(t);
    }
    let shell = SHELLS.contains(&name);
    // python3, python3.12, and `Python`, as which macOS starts it.
    let plain = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.').to_ascii_lowercase();
    if !shell && !INTERPRETERS.contains(&plain.as_str()) {
        return None;
    }
    let mut args = argv[1..].iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            // The one tool that is started this way.
            "-m" if !shell => {
                return (args.next()?.split('.').next() == Some("hermes_cli")).then_some("hermes");
            }
            // A command text, not a file. What it starts is a process of its own.
            "-c" | "-e" | "--eval" | "-p" | "--print" if !shell => return None,
            a if shell && a.starts_with('-') && !a.starts_with("--") && a.contains('c') => return None,
            a if WITH_VALUE.contains(&a) => {
                args.next();
            }
            a if a.starts_with('-') => {}
            // The whole name: anybody's `pi.py` is not `pi`.
            script => return by_name(base(script)).or_else(|| by_folder(script)),
        }
    }
    None
}

/// A tool found in an app's terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolRun {
    pub tool: &'static str,
    pub pid: u32,
    /// See [`Proc::started`].
    pub started: u64,
    /// Stopped by the system, e.g. with `Ctrl+Z`.
    pub paused: bool,
}

/// The tool in the terminal of the app whose first process is `root`: the one
/// in front, or the one that started what is in front. With none there, one
/// that is stopped. A tool that only runs in the background is not reported.
/// When tools run inside each other the outermost one counts.
pub fn find(root: u32, procs: &[Proc], argv: impl Fn(u32) -> Vec<String>) -> Option<ToolRun> {
    let by_pid = |pid: u32| procs.iter().find(|p| p.pid == pid && !p.zombie);
    let app = by_pid(root)?;
    // The terminal's number alone is not enough: a container counts from 0
    // again. A terminal belongs to one session, so that must be the same too.
    let ours = |p: &Proc| app.tty != 0 && p.tty == app.tty && app.sid != 0 && p.sid == app.sid;
    let here = |p: &&Proc| !p.zombie && (p.pid == root || ours(p));
    // From a process up to the app's first one; itself first.
    let line = |p: &Proc| -> Vec<Proc> {
        let mut out = vec![*p];
        while let Some(up) = out.last().filter(|l| l.pid != root).and_then(|l| by_pid(l.ppid)).filter(|p| here(p)) {
            if out.iter().any(|o| o.pid == up.pid) {
                break;
            }
            out.push(*up);
        }
        out
    };
    // How far below the app's first process; far away if it lost its parents.
    let depth = |p: &Proc| {
        let l = line(p);
        if l.last().is_some_and(|l| l.pid == root) { l.len() } else { usize::MAX }
    };
    let run = |p: &Proc| {
        tool_of(&argv(p.pid)).map(|tool| ToolRun { tool, pid: p.pid, started: p.started, paused: p.stopped })
    };

    let mut front: Vec<Proc> = Vec::new();
    for p in procs.iter().filter(here).filter(|p| p.pgid == app.front || app.tty == 0) {
        for (i, q) in line(p).into_iter().enumerate() {
            // A stopped parent did not start what is in front now: it waits.
            if (i == 0 || !q.stopped) && !front.contains(&q) {
                front.push(q);
            }
        }
    }
    front.sort_by_key(|p| (depth(p), p.pid));
    if let Some(t) = front.iter().find_map(run) {
        return Some(t);
    }
    let mut stopped: Vec<&Proc> = procs.iter().filter(here).filter(|p| p.stopped).collect();
    // The newest job first, and in it the outermost process.
    let job = |p: &Proc| procs.iter().filter(|q| q.pgid == p.pgid).map(|q| q.started).min();
    stopped.sort_by_key(|p| (std::cmp::Reverse(job(p)), depth(p), p.pid));
    stopped.into_iter().find_map(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(line: &str) -> Option<&'static str> {
        tool_of(&line.split(' ').map(str::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn command_lines_name_their_tool() {
        for (line, want) in [
            ("claude", Some("claude")),
            ("/home/u/.local/bin/claude --resume x", Some("claude")),
            ("agy", Some("antigravity")),
            ("muse", Some("muse-code")),
            ("node /usr/local/bin/kilo", Some("kilo")),
            ("/usr/local/lib/node_modules/@kilocode/cli/node_modules/@kilocode/cli-linux-x64/bin/kilo run", Some("kilo")),
            ("/usr/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe", Some("claude")),
            ("/home/u/.local/bin/grok", Some("grok")),
            ("/usr/bin/node --max-old-space-size=8192 /usr/local/bin/codex", Some("codex")),
            ("node -r ts-node/register /opt/x/grok", Some("grok")),
            ("node /usr/lib/node_modules/@github/copilot/npm-loader.js", Some("copilot")),
            ("node /home/u/.local/share/cursor-agent/versions/1/index.js", Some("cursor")),
            ("/home/u/.local/share/cursor-agent/versions/1/agent", Some("cursor")),
            ("node /x/node_modules/command-code/dist/index.mjs", Some("command-code")),
            ("python3 /home/u/.local/bin/hermes", Some("hermes")),
            ("python3.12 -m hermes_cli.main", Some("hermes")),
            ("/opt/x/Python.app/Contents/MacOS/Python /Users/u/bin/hermes", Some("hermes")),
            // Hermes starts itself as a Python command text, and that starts this.
            ("node --expose-gc /home/u/.hermes/hermes-agent/ui-tui/dist/entry.js", Some("hermes")),
            // Not a tool: shells, other programs, a tool's name as an argument.
            ("-bash", None),
            ("vim claude", None),
            ("node /srv/other.js claude", None),
            ("sh -c claude", None),
            ("bash -lc claude", None),
            ("sh -e /x/kilo", Some("kilo")),
            ("python3 -c claude", None),
            // A script that only begins like a tool, or lies in a folder of that name.
            ("python3 pi.py", None),
            ("python3 /home/u/muse.py", None),
            ("python3 -m pi", None),
            ("python3 -m muse.train", None),
            ("bash /home/u/bin/devin.sh", None),
            ("python3 /home/u/src/command-code/x/build.py", None),
            ("node /home/u/src/cursor-agent/index.js", None),
            ("node /home/u/src/hermes-agent/scripts/build.js", None),
            ("node --expose-gc /home/u/src/hermes-agent/ui-tui/build.js", None),
            ("node /home/u/.hermes/hermes-agent/ui-tui/dist/maintenance.js", None),
            ("node hermes-agent/ui-tui/dist/entry.js", Some("hermes")),
            ("node my-hermes-agent/ui-tui/dist/entry.js", None),
            ("node --expose-gc /home/u/src/other/ui-tui/dist/entry.js", None),
            ("agent", None),
            ("cmd", None),
            ("claudette", None),
            ("tail -f /home/u/claude.log", None),
            ("", None),
        ] {
            assert_eq!(tool(line), want, "{line:?}");
        }
        assert_eq!(tool_of(&[]), None);
    }

    /// The app's shell is process 10 and its own group.
    fn p(pid: u32, ppid: u32, pgid: u32, front: u32) -> Proc {
        Proc { pid, ppid, pgid, sid: 10, tty: 5, front, stopped: false, zombie: false, started: pid as u64 }
    }

    fn stop(p: Proc) -> Proc {
        Proc { stopped: true, ..p }
    }

    fn found(procs: &[Proc], names: &[(u32, &str)]) -> Option<(&'static str, u32, bool)> {
        let argv = |pid: u32| {
            let line = names.iter().find(|n| n.0 == pid).map_or("bash", |n| n.1);
            line.split(' ').map(str::to_string).collect()
        };
        find(10, procs, argv).map(|t| (t.tool, t.pid, t.paused))
    }

    #[test]
    fn a_tool_counts_while_it_is_in_front() {
        // Typed into the shell, then ended.
        assert_eq!(found(&[p(10, 1, 10, 20), p(20, 10, 20, 20)], &[(20, "claude")]), Some(("claude", 20, false)));
        assert_eq!(found(&[p(10, 1, 10, 10)], &[]), None);
        // The app itself is the tool.
        assert_eq!(found(&[p(10, 1, 10, 10)], &[(10, "claude")]), Some(("claude", 10, false)));
        // In the background, or in another terminal: not seen.
        assert_eq!(found(&[p(10, 1, 10, 10), p(20, 10, 20, 10)], &[(20, "claude")]), None);
        let elsewhere = Proc { tty: 6, ..p(20, 10, 20, 20) };
        assert_eq!(found(&[p(10, 1, 10, 20), elsewhere], &[(20, "claude")]), None);
        // Killed, not yet collected by the shell.
        let dead = Proc { zombie: true, ..p(20, 10, 20, 20) };
        assert_eq!(found(&[p(10, 1, 10, 20), dead], &[(20, "claude")]), None);
        // The app is gone.
        assert_eq!(found(&[], &[]), None);
    }

    #[test]
    fn the_outermost_tool_counts() {
        // A wrapper with another name, then the tool under node.
        let procs = [p(10, 1, 10, 20), p(20, 10, 20, 20), p(21, 20, 20, 20)];
        assert_eq!(found(&procs, &[(20, "sh /x/work"), (21, "node /x/grok")]), Some(("grok", 21, false)));
        // Hermes: Python with a command text, which says nothing, then its screen.
        let names = [(20, "python3 -I -c import"), (21, "node --expose-gc /home/u/.hermes/hermes-agent/ui-tui/dist/entry.js")];
        assert_eq!(found(&procs, &names), Some(("hermes", 21, false)));
        // One tool runs another. The order in the list does not matter.
        let mut procs = [p(10, 1, 10, 30), p(30, 10, 30, 30), p(21, 30, 30, 30)];
        let names = [(30, "claude"), (21, "codex")];
        assert_eq!(found(&procs, &names), Some(("claude", 30, false)));
        procs.reverse();
        assert_eq!(found(&procs, &names), Some(("claude", 30, false)));
        // A tool put an editor in front, in a group of its own.
        let procs = [p(10, 1, 10, 21), p(20, 10, 20, 21), p(21, 20, 21, 21)];
        assert_eq!(found(&procs, &[(20, "claude"), (21, "vim")]), Some(("claude", 20, false)));
    }

    #[test]
    fn a_stopped_tool_is_paused_unless_another_is_in_front() {
        let shell = |front| p(10, 1, 10, front);
        let claude = stop(p(20, 10, 20, 10));
        assert_eq!(found(&[shell(10), claude], &[(20, "claude")]), Some(("claude", 20, true)));
        let names = [(20, "claude"), (30, "grok")];
        assert_eq!(found(&[shell(30), claude, p(30, 10, 30, 30)], &names), Some(("grok", 30, false)));
        // Two are stopped: the one started last.
        assert_eq!(found(&[shell(10), claude, stop(p(30, 10, 30, 10))], &names), Some(("grok", 30, true)));
        // A stopped tool that is the app itself.
        assert_eq!(found(&[stop(shell(10))], &[(10, "claude")]), Some(("claude", 10, true)));
        // Another program in front, the tool still waits.
        assert_eq!(found(&[shell(40), claude, p(40, 10, 40, 40)], &[(20, "claude"), (40, "vim")]), Some(("claude", 20, true)));
    }

    /// A container counts its terminals from 0 again, and the host sees its
    /// processes: the same terminal number, another terminal.
    #[test]
    fn a_tool_in_another_session_with_the_same_terminal_number_is_not_ours() {
        let shell = p(10, 1, 10, 10);
        let names = [(20, "claude"), (54, "grok")];
        let stranger = Proc { sid: 54, ..p(54, 1, 54, 54) };
        assert_eq!(found(&[shell, stranger], &names), None);
        assert_eq!(found(&[shell, stop(stranger)], &names), None);
        // Nor instead of our own, though it started later.
        let ours = stop(p(20, 10, 20, 10));
        assert_eq!(found(&[shell, ours, stop(stranger)], &names), Some(("claude", 20, true)));
        // Same group number, seen from two process namespaces.
        let mirror = Proc { sid: 54, ..p(54, 1, 10, 10) };
        assert_eq!(found(&[shell, mirror], &names), None);
        // A session that is not known matches nothing but the app itself.
        let blind = |p: Proc| Proc { sid: 0, ..p };
        assert_eq!(found(&[blind(shell), blind(stop(stranger))], &names), None);
        assert_eq!(found(&[blind(shell)], &[(10, "claude")]), Some(("claude", 10, false)));
    }
}
