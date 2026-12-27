//! Parsing a tmux command line into a name, flags and arguments.
//!
//! The line is the one tmux 3.5a accepts: global options, then one or more
//! commands. Built commands are recognised here. [`run`] refuses every one of
//! them until a later change carries it out, and a refusal stops the line.

use std::ffi::OsStr;
use std::path::Path;

/// One global option block, the words before the first command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Global {
    /// `-L`, the last socket name. Not opened.
    pub socket_name: Option<String>,
    /// `-S`, the last socket path. Not opened.
    pub socket_path: Option<String>,
    /// `-f`, in the order they were given. Not read.
    pub files: Vec<String>,
    /// `-T`, in the order they were given. Not used.
    pub features: Vec<String>,
    /// `-2`. Accepted, not used.
    pub force256: bool,
    /// `-l`. Accepted, not used.
    pub login: bool,
    /// `-N`. Accepted, not used.
    pub no_start: bool,
    /// `-D`. Accepted, not used.
    pub no_fork: bool,
    /// `-u`. Accepted, not used.
    pub utf8: bool,
    /// `-v`, once per occurrence. Accepted, not used.
    pub verbose: u32,
    /// `-V`. [`run`] prints the version and nothing else is done.
    pub version: bool,
}

/// One command after the global options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// The full name, never a short form.
    pub name: &'static str,
    /// Flags in the order they were written. A flag with no value has `None`.
    pub flags: Vec<(char, Option<String>)>,
    /// Words after the flags. `--` is not one of them.
    pub words: Vec<String>,
}

/// A whole command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub global: Global,
    pub commands: Vec<Call>,
}

/// A line tmux 3.5a would refuse, or a command this build does not carry out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// The whole message for stderr, with its final newline.
    pub text: String,
    pub code: i32,
}

/// What [`run`] prints, and the status it exits with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub out: String,
    pub err: String,
    pub code: i32,
}

const USAGE: &str = "\
usage: tmux [-2CDlNuVv] [-c shell-command] [-f file] [-L socket-name]
            [-S socket-path] [-T features] [command [flags]]";

/// Read `argv` the way tmux 3.5a reads the words after its program name.
///
/// An empty `argv` is `new-session`. `-V` is a line with no commands.
pub fn parse(argv: &[String]) -> Result<Line, Failure> {
    let (global, at) = globals(argv)?;
    if global.version {
        return Ok(Line {
            global,
            commands: Vec::new(),
        });
    }
    Ok(Line {
        global,
        commands: commands(&argv[at..])?,
    })
}

/// Print the answer for `argv`. No socket is opened.
///
/// `-V` prints `tmux 3.5a` and the rest of the line is ignored. Any other
/// line refuses its first command, so the commands after that one do not run.
pub fn run(argv: &[String]) -> Outcome {
    let line = match parse(argv) {
        Ok(line) => line,
        Err(failure) => {
            return Outcome {
                out: String::new(),
                err: failure.text,
                code: failure.code,
            };
        }
    };
    if line.global.version {
        return Outcome {
            out: "tmux 3.5a\n".to_string(),
            err: String::new(),
            code: 0,
        };
    }
    // The first command is refused. Stopping here is what leaves the rest unrun.
    if let Some(cmd) = line.commands.first() {
        return Outcome {
            out: String::new(),
            err: format!("tuiui: {} is not built yet\n", cmd.name),
            code: 1,
        };
    }
    Outcome {
        out: String::new(),
        err: String::new(),
        code: 0,
    }
}

/// Whether this process was started under the name `tmux`.
pub fn program_is_tmux(argv0: &OsStr) -> bool {
    Path::new(argv0)
        .file_name()
        .is_some_and(|name| name == "tmux")
}

fn fail(text: impl Into<String>) -> Failure {
    let mut text = text.into();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    Failure { text, code: 1 }
}

fn usage_only() -> Failure {
    fail(USAGE)
}

fn unknown_option(flag: char) -> Failure {
    fail(format!("tmux: unknown option -- {flag}\n{USAGE}"))
}

fn needs_argument(flag: char) -> Failure {
    fail(format!(
        "tmux: option requires an argument -- {flag}\n{USAGE}"
    ))
}

enum Refuse {
    Control,
    Shell,
}

fn refuse_text(kind: Refuse) -> Failure {
    match kind {
        Refuse::Control => fail("tuiui: control mode is not built yet"),
        Refuse::Shell => fail("tuiui: -c is not built yet"),
    }
}

fn note(pending: &mut Option<Refuse>, kind: Refuse) {
    if pending.is_none() {
        *pending = Some(kind);
    }
}

/// Global options, and the index of the first word that belongs to a command.
fn globals(argv: &[String]) -> Result<(Global, usize), Failure> {
    let mut global = Global::default();
    let mut pending: Option<Refuse> = None;
    let mut index = 0;
    // Next flag byte inside `argv[index]`, while a cluster such as `-vN` is open.
    let mut inside: Option<usize> = None;

    loop {
        if inside.is_none() {
            if index >= argv.len() {
                break;
            }
            let word = argv[index].as_str();
            if word == "-" || !word.starts_with('-') {
                break;
            }
            if word == "--" {
                index += 1;
                break;
            }
            if word.starts_with("--") {
                return Err(usage_only());
            }
            inside = Some(1);
        }

        let word = argv[index].as_str();
        let pos = match inside {
            Some(pos) => pos,
            None => continue,
        };
        if pos >= word.len() {
            inside = None;
            index += 1;
            continue;
        }
        let flag = word.as_bytes()[pos] as char;
        let after = pos + 1;
        if !known_global(flag) {
            return Err(unknown_option(flag));
        }
        if global_takes_value(flag) {
            let value = if after < word.len() {
                let value = word[after..].to_string();
                inside = None;
                index += 1;
                value
            } else if index + 1 < argv.len() {
                inside = None;
                index += 1;
                let value = argv[index].clone();
                index += 1;
                value
            } else {
                return Err(needs_argument(flag));
            };
            match flag {
                'c' => note(&mut pending, Refuse::Shell),
                'f' => global.files.push(value),
                'L' => global.socket_name = Some(value),
                'S' => global.socket_path = Some(value),
                'T' => global.features.push(value),
                _ => unreachable!("value flag was checked"),
            }
            continue;
        }
        if flag == 'V' {
            global.version = true;
            return Ok((global, argv.len()));
        }
        match flag {
            '2' => global.force256 = true,
            'C' => note(&mut pending, Refuse::Control),
            'D' => global.no_fork = true,
            'l' => global.login = true,
            'N' => global.no_start = true,
            'u' => global.utf8 = true,
            'v' => global.verbose = global.verbose.saturating_add(1),
            _ => unreachable!("switch flag was checked"),
        }
        if after >= word.len() {
            inside = None;
            index += 1;
        } else {
            inside = Some(after);
        }
    }

    match pending {
        Some(kind) => Err(refuse_text(kind)),
        None => Ok((global, index)),
    }
}

fn known_global(flag: char) -> bool {
    matches!(
        flag,
        '2' | 'C' | 'D' | 'l' | 'N' | 'u' | 'V' | 'v' | 'c' | 'f' | 'L' | 'S' | 'T'
    )
}

fn global_takes_value(flag: char) -> bool {
    matches!(flag, 'c' | 'f' | 'L' | 'S' | 'T')
}

fn commands(words: &[String]) -> Result<Vec<Call>, Failure> {
    if words.is_empty() {
        return Ok(vec![Call {
            name: "new-session",
            flags: Vec::new(),
            words: Vec::new(),
        }]);
    }
    let mut calls = Vec::new();
    for group in split_commands(words) {
        if group.is_empty() {
            continue;
        }
        calls.push(one_command(&group)?);
    }
    Ok(calls)
}

/// A word that is `;`, or that ends in `;` and not `\;`, ends a command.
/// `\;` at the end of a word is a real `;`.
fn split_commands(words: &[String]) -> Vec<Vec<String>> {
    let mut all = Vec::new();
    let mut cur = Vec::new();
    for word in words {
        let (kept, end) = bare_semicolon(word);
        if !end || !kept.is_empty() {
            cur.push(kept);
        }
        if end {
            all.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        all.push(cur);
    }
    all
}

fn bare_semicolon(word: &str) -> (String, bool) {
    let Some(body) = word.strip_suffix(';') else {
        return (word.to_string(), false);
    };
    if let Some(stripped) = body.strip_suffix('\\') {
        return (format!("{stripped};"), false);
    }
    (body.to_string(), true)
}

fn one_command(words: &[String]) -> Result<Call, Failure> {
    let spec = find(&words[0])?;
    if !spec.built {
        return Err(fail(format!("tuiui: {} is not built yet", spec.name)));
    }
    let (flags, rest) = arguments(spec, &words[1..])?;
    Ok(Call {
        name: spec.name,
        flags,
        words: rest,
    })
}

type Flags = Vec<(char, Option<String>)>;

fn arguments(spec: &Spec, args: &[String]) -> Result<(Flags, Vec<String>), Failure> {
    let mut flags = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_str();
        if word == "--" {
            i += 1;
            break;
        }
        if word == "-" || !word.starts_with('-') {
            break;
        }
        let cluster = &word[1..];
        i += 1;
        let bytes = cluster.as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            let flag = bytes[at] as char;
            at += 1;
            if flag == '?' {
                return Err(fail(format!("usage: {} {}", spec.name, spec.usage)));
            }
            if !flag.is_ascii_alphanumeric() {
                return Err(fail(format!("command {}: invalid flag -{flag}", spec.name)));
            }
            let Some(pos) = spec.flags.find(flag) else {
                return Err(fail(format!("command {}: unknown flag -{flag}", spec.name)));
            };
            let takes = spec.flags.as_bytes().get(pos + 1) == Some(&b':');
            if !takes {
                flags.push((flag, None));
                continue;
            }
            if at < bytes.len() {
                flags.push((flag, Some(cluster[at..].to_string())));
                break;
            }
            if i >= args.len() {
                return Err(fail(format!(
                    "command {}: -{flag} expects an argument",
                    spec.name
                )));
            }
            flags.push((flag, Some(args[i].clone())));
            i += 1;
            break;
        }
    }
    let words = args[i..].to_vec();
    if let Some(max) = spec.max_words {
        if words.len() > max as usize {
            return Err(fail(format!(
                "command {}: too many arguments (need at most {max})",
                spec.name
            )));
        }
    }
    Ok((flags, words))
}

struct Spec {
    name: &'static str,
    alias: Option<&'static str>,
    /// Flag letters. A `:` after a letter means that flag takes a value.
    flags: &'static str,
    max_words: Option<u8>,
    usage: &'static str,
    built: bool,
}

const fn plain(name: &'static str, alias: Option<&'static str>) -> Spec {
    Spec {
        name,
        alias,
        flags: "",
        max_words: None,
        usage: "",
        built: false,
    }
}

const fn built(
    name: &'static str,
    alias: Option<&'static str>,
    flags: &'static str,
    max_words: Option<u8>,
    usage: &'static str,
) -> Spec {
    Spec {
        name,
        alias,
        flags,
        max_words,
        usage,
        built: true,
    }
}

/// Every command, in the order a short name is judged. `built` ones have flags.
const COMMANDS: &[Spec] = &[
    built(
        "attach-session",
        Some("attach"),
        "c:dEf:rt:x",
        Some(0),
        "[-dErx] [-c working-directory] [-f flags] [-t target-session]",
    ),
    plain("bind-key", Some("bind")),
    plain("break-pane", Some("breakp")),
    built(
        "capture-pane",
        Some("capturep"),
        "ab:CeE:JNpPqS:Tt:",
        Some(0),
        "[-aCeJNpPqT] [-b buffer-name] [-E end-line] [-S start-line] [-t target-pane]",
    ),
    plain("choose-buffer", None),
    plain("choose-client", None),
    plain("choose-tree", None),
    plain("clear-history", Some("clearhist")),
    plain("clear-prompt-history", Some("clearphist")),
    plain("clock-mode", None),
    plain("command-prompt", None),
    plain("confirm-before", Some("confirm")),
    plain("copy-mode", None),
    plain("customize-mode", None),
    plain("delete-buffer", Some("deleteb")),
    plain("detach-client", Some("detach")),
    plain("display-menu", Some("menu")),
    built(
        "display-message",
        Some("display"),
        "ac:d:lINpt:F:v",
        Some(1),
        "[-aIlNpv] [-c target-client] [-d delay] [-F format] [-t target-pane] [message]",
    ),
    plain("display-popup", Some("popup")),
    plain("display-panes", Some("displayp")),
    plain("find-window", Some("findw")),
    built("has-session", Some("has"), "t:", Some(0), "[-t target-session]"),
    plain("if-shell", Some("if")),
    plain("join-pane", Some("joinp")),
    built("kill-pane", Some("killp"), "at:", Some(0), "[-a] [-t target-pane]"),
    built("kill-server", None, "", Some(0), ""),
    built("kill-session", None, "aCt:", Some(0), "[-aC] [-t target-session]"),
    plain("kill-window", Some("killw")),
    plain("last-pane", Some("lastp")),
    plain("last-window", Some("last")),
    plain("link-window", Some("linkw")),
    plain("list-buffers", Some("lsb")),
    plain("list-clients", Some("lsc")),
    plain("list-commands", Some("lscm")),
    plain("list-keys", Some("lsk")),
    built("list-panes", Some("lsp"), "asF:f:t:", Some(0), "[-as] [-F format] [-f filter] [-t target-window]"),
    built("list-sessions", Some("ls"), "F:f:", Some(0), "[-F format] [-f filter]"),
    built(
        "list-windows",
        Some("lsw"),
        "F:f:at:",
        Some(0),
        "[-a] [-F format] [-f filter] [-t target-session]",
    ),
    plain("load-buffer", Some("loadb")),
    plain("lock-client", Some("lockc")),
    plain("lock-server", Some("lock")),
    plain("lock-session", Some("locks")),
    plain("move-pane", Some("movep")),
    plain("move-window", Some("movew")),
    built(
        "new-session",
        Some("new"),
        "Ac:dDe:EF:f:n:Ps:t:x:Xy:",
        None,
        "[-AdDEPX] [-c start-directory] [-e environment] [-F format] [-f flags] [-n window-name] [-s session-name] [-t target-session] [-x width] [-y height] [shell-command]",
    ),
    plain("new-window", Some("neww")),
    plain("next-layout", Some("nextl")),
    plain("next-window", Some("next")),
    plain("paste-buffer", Some("pasteb")),
    plain("pipe-pane", Some("pipep")),
    plain("previous-layout", Some("prevl")),
    plain("previous-window", Some("prev")),
    plain("refresh-client", Some("refresh")),
    plain("rename-session", Some("rename")),
    plain("rename-window", Some("renamew")),
    plain("resize-pane", Some("resizep")),
    plain("resize-window", Some("resizew")),
    plain("respawn-pane", Some("respawnp")),
    plain("respawn-window", Some("respawnw")),
    plain("rotate-window", Some("rotatew")),
    plain("run-shell", Some("run")),
    plain("save-buffer", Some("saveb")),
    plain("select-layout", Some("selectl")),
    plain("select-pane", Some("selectp")),
    plain("select-window", Some("selectw")),
    built(
        "send-keys",
        Some("send"),
        "c:FHKlMN:Rt:X",
        None,
        "[-FHKlMRX] [-c target-client] [-N repeat-count] [-t target-pane] key ...",
    ),
    plain("send-prefix", None),
    plain("server-access", None),
    plain("set-buffer", Some("setb")),
    plain("set-environment", Some("setenv")),
    plain("set-hook", None),
    plain("set-option", Some("set")),
    plain("set-window-option", Some("setw")),
    plain("show-buffer", Some("showb")),
    plain("show-environment", Some("showenv")),
    plain("show-hooks", None),
    plain("show-messages", Some("showmsgs")),
    plain("show-options", Some("show")),
    plain("show-prompt-history", Some("showphist")),
    plain("show-window-options", Some("showw")),
    plain("source-file", Some("source")),
    plain("split-window", Some("splitw")),
    built("start-server", Some("start"), "", Some(0), ""),
    plain("suspend-client", Some("suspendc")),
    plain("swap-pane", Some("swapp")),
    plain("swap-window", Some("swapw")),
    plain("switch-client", Some("switchc")),
    plain("unbind-key", Some("unbind")),
    plain("unlink-window", Some("unlinkw")),
    plain("wait-for", Some("wait")),
];

/// A short name that is one command, or the text tmux 3.5a prints when it is several.
fn find(typed: &str) -> Result<&'static Spec, Failure> {
    let mut found: Option<&'static Spec> = None;
    let mut ambiguous = false;
    for spec in COMMANDS {
        if spec.alias == Some(typed) {
            found = Some(spec);
            ambiguous = false;
            break;
        }
        if !spec.name.starts_with(typed) {
            continue;
        }
        if found.is_some() {
            ambiguous = true;
        }
        found = Some(spec);
        if spec.name == typed {
            break;
        }
    }
    if ambiguous {
        let mut list = String::new();
        for spec in COMMANDS {
            if !spec.name.starts_with(typed) {
                continue;
            }
            if !list.is_empty() {
                list.push_str(", ");
            }
            list.push_str(spec.name);
        }
        return Err(fail(format!(
            "ambiguous command: {typed}, could be: {list}"
        )));
    }
    match found {
        Some(spec) => Ok(spec),
        None => Err(fail(format!("unknown command: {typed}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    fn refused(line: &str) -> String {
        parse(&words(line)).unwrap_err().text
    }

    #[test]
    fn the_table_lists_every_command_name() {
        assert_eq!(COMMANDS.len(), 90);
        assert!(COMMANDS.iter().filter(|c| c.built).count() >= 13);
    }

    #[test]
    fn a_real_new_session_line_keeps_globals_flags_and_the_command_word() {
        let line = parse(&words(
            "-L x -f /dev/null new-session -d -s a -x 80 -y 24 -P -F #{pane_id} -e A=b cmd",
        ))
        .unwrap();
        assert_eq!(line.global.socket_name.as_deref(), Some("x"));
        assert_eq!(line.global.files, vec!["/dev/null".to_string()]);
        assert!(!line.global.version);
        assert_eq!(line.commands.len(), 1);
        let call = &line.commands[0];
        assert_eq!(call.name, "new-session");
        assert_eq!(
            call.flags,
            vec![
                ('d', None),
                ('s', Some("a".to_string())),
                ('x', Some("80".to_string())),
                ('y', Some("24".to_string())),
                ('P', None),
                ('F', Some("#{pane_id}".to_string())),
                ('e', Some("A=b".to_string())),
            ]
        );
        assert_eq!(call.words, vec!["cmd".to_string()]);
    }

    #[test]
    fn list_panes_send_keys_and_has_keep_their_flags() {
        let panes = parse(&words("list-panes -a -F #{pane_id}")).unwrap();
        assert_eq!(panes.commands[0].name, "list-panes");
        assert_eq!(
            panes.commands[0].flags,
            vec![('a', None), ('F', Some("#{pane_id}".to_string()))]
        );

        let keys = parse(&words("send-keys -t %1 -l -- -x")).unwrap();
        assert_eq!(keys.commands[0].name, "send-keys");
        assert_eq!(
            keys.commands[0].flags,
            vec![('t', Some("%1".to_string())), ('l', None)]
        );
        assert_eq!(keys.commands[0].words, vec!["-x".to_string()]);

        let has = parse(&words("has -tfoo")).unwrap();
        assert_eq!(has.commands[0].name, "has-session");
        assert_eq!(has.commands[0].flags, vec![('t', Some("foo".to_string()))]);
        assert!(has.commands[0].words.is_empty());
    }

    #[test]
    fn flags_can_share_a_word_repeat_and_stop_at_a_double_dash() {
        let glued = parse(&words("new-session -dsfoo")).unwrap();
        assert_eq!(
            glued.commands[0].flags,
            vec![('d', None), ('s', Some("foo".to_string()))]
        );
        let pair = parse(&words("new-session -dP")).unwrap();
        assert_eq!(pair.commands[0].flags, vec![('d', None), ('P', None)]);
        let again = parse(&words("display-message -t one -t two")).unwrap();
        assert_eq!(
            again.commands[0].flags,
            vec![
                ('t', Some("one".to_string())),
                ('t', Some("two".to_string()))
            ]
        );
        let stopped = parse(&words("new-session -- -d")).unwrap();
        assert!(stopped.commands[0].flags.is_empty());
        assert_eq!(stopped.commands[0].words, vec!["-d".to_string()]);
        let value = parse(&words("has-session -t foo")).unwrap();
        assert_eq!(
            value.commands[0].flags,
            vec![('t', Some("foo".to_string()))]
        );
    }

    #[test]
    fn an_unknown_global_option_prints_the_usage_and_exits_1() {
        let err = parse(&words("-z")).unwrap_err();
        assert_eq!(err.code, 1);
        assert_eq!(
            err.text,
            "tmux: unknown option -- z\nusage: tmux [-2CDlNuVv] [-c shell-command] [-f file] [-L socket-name]\n            [-S socket-path] [-T features] [command [flags]]\n"
        );
        assert_eq!(
            refused("--help"),
            "usage: tmux [-2CDlNuVv] [-c shell-command] [-f file] [-L socket-name]\n            [-S socket-path] [-T features] [command [flags]]\n"
        );
        assert_eq!(
            refused("-L"),
            "tmux: option requires an argument -- L\nusage: tmux [-2CDlNuVv] [-c shell-command] [-f file] [-L socket-name]\n            [-S socket-path] [-T features] [command [flags]]\n"
        );
    }

    #[test]
    fn version_prints_tmux_3_5a_and_has_no_command_to_run() {
        let line = parse(&words("-C -V")).unwrap();
        assert!(line.global.version);
        assert!(line.commands.is_empty());
        let out = run(&words("-L name -V new-session"));
        assert_eq!(out.code, 0);
        assert_eq!(out.out, "tmux 3.5a\n");
        assert_eq!(out.err, "");
        assert_eq!(run(&words("-V -c true")).out, "tmux 3.5a\n");
    }

    #[test]
    fn ignored_global_flags_do_not_change_the_answer() {
        let plain = run(&words("has"));
        let flagged = run(&words(
            "-2 -u -l -N -D -v -v -f /dev/null -T 256 -L x -S /tmp/sock.sock has",
        ));
        assert_eq!(plain, flagged);
        assert_eq!(plain.err, "tuiui: has-session is not built yet\n");
        assert_eq!(plain.code, 1);
        let line = parse(&words(
            "-2 -u -l -N -D -v -f /dev/null -T 256 -L a -L b -S /tmp/s has",
        ))
        .unwrap();
        assert!(line.global.force256);
        assert!(line.global.utf8);
        assert!(line.global.login);
        assert!(line.global.no_start);
        assert!(line.global.no_fork);
        assert_eq!(line.global.verbose, 1);
        assert_eq!(line.global.files, vec!["/dev/null".to_string()]);
        assert_eq!(line.global.features, vec!["256".to_string()]);
        assert_eq!(line.global.socket_name.as_deref(), Some("b"));
        assert_eq!(line.global.socket_path.as_deref(), Some("/tmp/s"));
    }

    #[test]
    fn control_mode_and_shell_are_refused() {
        assert_eq!(refused("-C"), "tuiui: control mode is not built yet\n");
        assert_eq!(
            refused("-C new-session"),
            "tuiui: control mode is not built yet\n"
        );
        assert_eq!(refused("-c true"), "tuiui: -c is not built yet\n");
        assert_eq!(
            refused("-c true new-session"),
            "tuiui: -c is not built yet\n"
        );
        assert_eq!(parse(&words("-C")).unwrap_err().code, 1);
        assert_eq!(refused("-c -V"), "tuiui: -c is not built yet\n");
        assert_eq!(refused("-z -V"), refused("-z"));
    }

    #[test]
    fn a_unique_short_name_is_that_command_and_several_are_ambiguous() {
        assert_eq!(
            parse(&words("list-s")).unwrap().commands[0].name,
            "list-sessions"
        );
        assert_eq!(
            parse(&words("ls")).unwrap().commands[0].name,
            "list-sessions"
        );
        assert_eq!(
            parse(&words("a")).unwrap().commands[0].name,
            "attach-session"
        );
        assert_eq!(
            refused("list"),
            "ambiguous command: list, could be: list-buffers, list-clients, list-commands, list-keys, list-panes, list-sessions, list-windows\n"
        );
        assert_eq!(
            refused("select"),
            "ambiguous command: select, could be: select-layout, select-pane, select-window\n"
        );
        assert_eq!(refused("foo"), "unknown command: foo\n");
        assert_eq!(refused("show"), "tuiui: show-options is not built yet\n");
        assert_eq!(refused("set"), "tuiui: set-option is not built yet\n");
    }

    #[test]
    fn a_command_that_is_not_built_stops_at_once() {
        assert_eq!(
            refused("select-window -Q"),
            "tuiui: select-window is not built yet\n"
        );
        assert_eq!(
            refused("selectw"),
            "tuiui: select-window is not built yet\n"
        );
        assert_eq!(
            refused("select-w"),
            "tuiui: select-window is not built yet\n"
        );
        assert_eq!(
            refused("select-window -t @1 ; new-session -Q"),
            "tuiui: select-window is not built yet\n"
        );
        assert_eq!(
            refused("new-session -Q"),
            "command new-session: unknown flag -Q\n"
        );
        assert_eq!(
            refused("has-session -t"),
            "command has-session: -t expects an argument\n"
        );
        assert_eq!(
            refused("has-session extra"),
            "command has-session: too many arguments (need at most 0)\n"
        );
        assert_eq!(
            refused("has-session -?"),
            "usage: has-session [-t target-session]\n"
        );
        assert_eq!(refused("kill-server -?"), "usage: kill-server \n");
        assert_eq!(
            refused("new-session -."),
            "command new-session: invalid flag -.\n"
        );
    }

    #[test]
    fn semicolons_separate_commands_and_a_backslash_keeps_one() {
        let err = run(&words("select-window -t @1 ; select-pane -t %1"));
        assert_eq!(err.code, 1);
        assert_eq!(err.err, "tuiui: select-window is not built yet\n");
        assert!(!err.err.contains("select-pane"));

        let kept = parse(&words("new-session -d cmd\\;")).unwrap();
        assert_eq!(kept.commands.len(), 1);
        assert_eq!(kept.commands[0].words, vec!["cmd;".to_string()]);

        let two = parse(&words("new-session -d cmd; list-sessions")).unwrap();
        assert_eq!(two.commands.len(), 2);
        assert_eq!(two.commands[0].name, "new-session");
        assert_eq!(two.commands[0].words, vec!["cmd".to_string()]);
        assert_eq!(two.commands[1].name, "list-sessions");

        let first = run(&words("new-session -d ; list-sessions"));
        assert_eq!(first.err, "tuiui: new-session is not built yet\n");
        assert!(!first.err.contains("list-sessions"));
        assert_eq!(first.code, 1);
    }

    #[test]
    fn no_command_at_all_means_new_session() {
        let line = parse(&[]).unwrap();
        assert_eq!(line.commands.len(), 1);
        assert_eq!(line.commands[0].name, "new-session");
        assert!(line.commands[0].flags.is_empty());
        assert!(line.commands[0].words.is_empty());
        let out = run(&[]);
        assert_eq!(out.code, 1);
        assert_eq!(out.err, "tuiui: new-session is not built yet\n");
        assert_eq!(out.out, "");

        let empty = parse(&words(";")).unwrap();
        assert!(empty.commands.is_empty());
        let quiet = run(&words(";"));
        assert_eq!(quiet.code, 0);
        assert_eq!(quiet.out, "");
        assert_eq!(quiet.err, "");
    }

    #[test]
    fn the_program_name_tmux_is_only_the_last_part() {
        assert!(program_is_tmux(OsStr::new("tmux")));
        assert!(program_is_tmux(OsStr::new("/usr/bin/tmux")));
        assert!(program_is_tmux(OsStr::new("./tmux")));
        assert!(!program_is_tmux(OsStr::new("tuiui")));
        assert!(!program_is_tmux(OsStr::new("/usr/bin/tuiui")));
        assert!(!program_is_tmux(OsStr::new("tmux-3.5")));
        assert!(!program_is_tmux(OsStr::new("nottmux")));
    }
}
