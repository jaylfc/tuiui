//! Every command of the `tuiui` command line with its usage, and whether a
//! command line asks for help. Pure: no sockets, no files. `main` looks a
//! command up here before it does anything, so a command that is not in this
//! table does not exist, and `--help` can never run one.

/// One command.
pub struct Cmd {
    /// The first word, e.g. `kill`.
    pub name: &'static str,
    /// The whole usage text, `usage: tuiui ...`.
    pub usage: &'static str,
    /// What it does, in one line.
    pub what: &'static str,
}

const fn cmd(name: &'static str, usage: &'static str, what: &'static str) -> Cmd {
    Cmd { name, usage, what }
}

pub const SEAT_USAGE: &str = "usage: tuiui seat add <name> [--cwd DIR] [--max] [--answer 'TEXT=KEYS'] [--answer-timeout SECS] -- <command> [args...]
       tuiui seat list [--json]
       tuiui seat remove <name>
       tuiui seat start <name>|--all
       tuiui seat stop [--confirm CODE] [--json] <name>|--all";

pub const STORE_USAGE: &str = "usage: tuiui store list [--json] [--category NAME] [--allow-root]
       tuiui store install <id> [--json] [--allow-root]";

pub const SERVICE_USAGE: &str = "usage: tuiui service [status]
       tuiui service install [--confirm CODE]
       tuiui service uninstall [--confirm CODE]";

/// All commands, in the order the help lists them.
pub const ALL: &[Cmd] = &[
    cmd("open", "usage: tuiui open", "open the desktop here, taking over from a client elsewhere"),
    cmd("attach", "usage: tuiui attach [--takeover|-d]", "attach to a running desktop"),
    cmd("start", "usage: tuiui start [--size COLSxROWS] [--json]", "start the desktop without a terminal, and the saved seats"),
    cmd("ps", "usage: tuiui ps [--json] | tuiui ps --watch --json", "list the running apps"),
    cmd("launch", crate::launchargs::USAGE, "open an app"),
    cmd("send", crate::sendargs::USAGE, "type into an app"),
    cmd("text", "usage: tuiui text <app> [--from N] [--count N]", "print an app's scrollback"),
    cmd("capture", "usage: tuiui capture <app> [--lines N] [--json]", "print the last lines of an app's screen"),
    cmd(
        "wait",
        "usage: tuiui wait <app> --for STATE[,STATE...]|change [--after MS] [--timeout SECS] [--json]",
        "wait for a coding session's state",
    ),
    cmd("view", "usage: tuiui view [--resize|--force-resize] [--read-only] <app>", "show one app full-screen"),
    cmd("restart", crate::restartargs::USAGE, "replace the program in an app's window (asks first)"),
    cmd("kill-app", "usage: tuiui kill-app [--confirm CODE] [--json] <app|all>", "end one app (asks first); `all` clears ended ones away"),
    cmd("kill", "usage: tuiui kill [--confirm CODE] [--json]", "end the desktop and EVERY app in it (asks first)"),
    cmd("reload", "usage: tuiui reload", "restart the desktop only; the apps keep running"),
    cmd("seat", SEAT_USAGE, "save apps that start with the desktop"),
    cmd("store", STORE_USAGE, "list and install apps from the store"),
    cmd("service", SERVICE_USAGE, "start tuiui with this machine"),
    cmd("places", "usage: tuiui places [--json]", "list the configured remote places"),
    cmd("tile", "usage: tuiui tile", "tile all windows"),
    cmd("theme", "usage: tuiui theme <name>", "switch the theme"),
    cmd("msg", "usage: tuiui msg '<ClientMsg JSON>'", "send a raw message to the desktop"),
    cmd("tmux", "usage: tuiui tmux [options] [command [flags]]", "answer a tmux command line"),
    cmd("version", "usage: tuiui version [--json]", "print the version (also --version, -V)"),
    cmd("--daemon", "usage: tuiui --daemon [--instance DIR]", "run the desktop process (started by tuiui itself)"),
    cmd("--apphost", "usage: tuiui --apphost [--instance DIR]", "run the app server (started by tuiui itself)"),
];

/// The command called `name`. `None`: there is no such command.
pub fn find(name: &str) -> Option<&'static Cmd> {
    let name = if matches!(name, "--version" | "-V") { "version" } else { name };
    ALL.iter().find(|c| c.name == name)
}

fn is_help(a: &str) -> bool {
    matches!(a, "--help" | "-h")
}

/// Whether the words after command `name` ask for its help. Only words that are
/// tuiui's own count: what follows `--`, or the program of `launch` and `seat
/// add`, belongs to that program, and `-h` inside a text to send is text.
pub fn wants_help(name: &str, rest: &[String]) -> bool {
    let own = |words: &[String]| words.iter().take_while(|a| *a != "--").any(|a| is_help(a));
    match name {
        "launch" => before_program(rest),
        "seat" if rest.first().is_some_and(|a| a == "add") => {
            rest.get(1).is_some_and(|a| is_help(a)) || before_program(rest.get(2..).unwrap_or_default())
        }
        "send" => {
            let own: Vec<&String> = rest.iter().take_while(|a| *a != "--").collect();
            // What follows the app and is no option of `send` is the text.
            let app = own.iter().position(|a| !a.starts_with('-')).unwrap_or(own.len());
            let option = |a: &str| is_help(a) || matches!(a, "--enter" | "--keys" | "--json");
            let text = (app + 1..own.len()).find(|&i| !option(own[i])).unwrap_or(own.len());
            own.iter().any(|a| *a == "--help") || own[..text].iter().any(|a| *a == "-h")
        }
        _ => own(rest),
    }
}

/// Whether help is asked for among the flags of `tuiui launch`, which end where
/// the program begins.
fn before_program(words: &[String]) -> bool {
    let mut i = 0;
    while let Some(a) = words.get(i) {
        if is_help(a) {
            return true;
        }
        if a == "--" || !a.starts_with('-') {
            return false;
        }
        if matches!(a.as_str(), "--place" | "--cwd" | "--name" | "--answer" | "--answer-timeout") {
            i += 1;
            // Asked for rather than taken as the flag's value: help does nothing.
            if words.get(i).is_some_and(|v| is_help(v)) {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// What `tuiui <command> --help` prints.
pub fn text(c: &Cmd) -> String {
    format!("{}\n\n{}", c.usage, c.what)
}

/// What `tuiui --help` prints.
pub fn overview() -> String {
    let mut out = String::from("usage: tuiui [--instance DIR] [command]\n\nWithout a command: open the desktop, starting it if needed.\n\nCommands:\n");
    for c in ALL.iter().filter(|c| !c.name.starts_with('-')) {
        out.push_str(&format!("  {:<9} {}\n", c.name, c.what));
    }
    out.push_str("\n`tuiui <command> --help` shows how to use one. Help never runs a command.");
    out
}

/// All names, for the line about an unknown command.
pub fn names() -> String {
    ALL.iter().map(|c| c.name).collect::<Vec<_>>().join(", ")
}

/// The line for a word or flag a command does not take.
pub fn unexpected(name: &str, word: &str) -> String {
    let usage = find(name).map_or("", |c| c.usage);
    format!("tuiui {name}: unexpected argument {word:?}, nothing was done\n{usage}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asks(line: &str) -> bool {
        let w: Vec<String> = line.split(' ').map(String::from).collect();
        wants_help(&w[0], &w[1..])
    }

    #[test]
    fn help_is_seen_wherever_a_flag_may_stand() {
        for c in ALL {
            assert!(asks(&format!("{} --help", c.name)), "{}", c.name);
            assert!(asks(&format!("{} -h", c.name)), "{}", c.name);
        }
        for line in [
            "kill --confirm --help", "kill-app one -h", "kill-app one --help", "restart one --help", "seat stop one -h",
            "seat add --help", "seat add one --help", "seat add one --cwd / -h", "service uninstall --help", "launch --max -h",
            "launch --name -h", "send one --help", "send -h", "send one -h", "send one some text --help", "store install -h",
        ] {
            assert!(asks(line), "{line}");
        }
    }

    #[test]
    fn help_for_another_program_is_passed_on() {
        for line in [
            "launch claude --help", "launch --max claude -h", "launch --cwd /x -- claude --help", "launch -- --help",
            "restart one -- claude --help", "seat add one -- claude --help", "seat add one --cwd /x claude -h",
            "send one -- --help", "send one ls -h", "send one -n -h", "send --enter one -n -h", "send one --enter -n -h", "msg {\"SendText\":\"--help\"}",
        ] {
            assert!(!asks(line), "{line}");
        }
    }

    #[test]
    fn the_overview_names_every_command_a_person_can_use() {
        let all = overview();
        for c in ALL.iter().filter(|c| !c.name.starts_with('-')) {
            assert!(all.contains(&format!("\n  {} ", c.name)), "{}", c.name);
            assert!(c.usage.starts_with(&format!("usage: tuiui {}", c.name)), "{}", c.usage);
        }
    }
}
