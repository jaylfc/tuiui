//! The question before a command ends the app server or a running app: what
//! would stop, and a short code that confirms exactly that. Pure: `main` looks
//! at the processes and carries the answer out.
//!
//! The code is made from the command and from the processes it would end (pid
//! and start time), so it is refused once they are not the same any more. It
//! guards against a mistake, not against a person: whoever may run the command
//! may also read the code.

use serde::Serialize;

/// Exit code of a command that stopped nothing because nobody confirmed it.
pub const EXIT_ASK: i32 = 6;

/// A process: its id and when it started (`procs::Proc::started`).
pub type Run = (Option<u32>, Option<u64>);

/// One running app that would end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Session {
    pub id: u64,
    /// The name it was launched under.
    pub name: String,
    pub cmd: String,
    pub pid: Option<u32>,
    pub started: Option<u64>,
    /// As in `tuiui ps --json`.
    pub state: &'static str,
    /// Whether the command that asks runs inside this one.
    pub caller: bool,
}

/// Where the command that asks runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// Inside the app with this id, of this app server.
    App(u64),
    /// Inside some tuiui app, but none of this app server's list.
    OtherApp,
    /// In no tuiui app, as far as the process list shows.
    Outside,
}

/// What a command would end.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The command without its arguments: `kill`, `seat stop`, ...
    pub cmd: &'static str,
    /// Its other arguments, without `--confirm` and `--json`.
    pub args: Vec<String>,
    /// How the program was called, for the command to print.
    pub program: String,
    /// The instance directory.
    pub instance: String,
    /// The command takes `--instance` (`service` does not).
    pub names_instance: bool,
    /// The whole app server ends, not only the sessions listed.
    pub server: bool,
    /// The process whose sessions these are: the app server.
    pub run: Run,
    /// The desktop process, when the whole app server ends: it ends too.
    pub daemon: Run,
    /// The running apps that would end, or why they cannot be listed.
    pub sessions: Result<Vec<Session>, String>,
    pub caller: Caller,
}

impl Plan {
    /// Eight hex digits (FNV-1a, folded) over everything that must still be the
    /// same when the confirmation comes. Titles and states are not in it: they
    /// change all the time.
    pub fn code(&self) -> String {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut add = |s: &str| {
            for b in s.bytes().chain([0]) {
                h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            }
        };
        add(self.cmd);
        self.args.iter().for_each(|a| add(a));
        add(&self.instance);
        add(&format!("{:?} {:?}", self.run, self.daemon));
        match &self.sessions {
            Ok(all) => {
                let mut all: Vec<&Session> = all.iter().collect();
                all.sort_by_key(|s| s.id);
                all.iter().for_each(|s| add(&format!("{} {:?} {:?}", s.id, s.pid, s.started)));
            }
            Err(_) => add("not listed"),
        }
        format!("{:08x}", (h >> 32) as u32 ^ h as u32)
    }

    /// The servers that end, for the note that lets them ([`crate::stopnote`]).
    pub fn servers(&self) -> Vec<crate::stopnote::Run> {
        let run = |(pid, started): Run| Some(crate::stopnote::Run { pid: pid?, started: started? });
        [self.daemon, self.run].into_iter().filter(|_| self.server).filter_map(run).collect()
    }

    /// The exact command that confirms this plan.
    pub fn confirm_command(&self) -> String {
        let mut words = vec![quote(&self.program)];
        if self.names_instance {
            words.extend(["--instance".into(), quote(&self.instance)]);
        }
        words.extend([self.cmd.to_string(), "--confirm".into(), self.code()]);
        words.extend(self.args.iter().map(|a| quote(a)));
        words.join(" ")
    }

    /// What would end, one line each.
    fn listing(&self) -> Vec<String> {
        let mut out = Vec::new();
        let server = format!("the app server of {}", plain(&self.instance));
        match &self.sessions {
            Err(why) => {
                out.push(format!("This would end {} and EVERY session in it.", if self.server { server } else { "running sessions".into() }));
                out.push(format!("The sessions cannot be listed: {}", plain(why)));
            }
            Ok(all) => {
                let n = match all.len() {
                    0 => "no running session".to_string(),
                    1 => "1 running session".to_string(),
                    n => format!("{n} running sessions"),
                };
                out.push(match (self.server, all.is_empty()) {
                    (true, true) => format!("This would end {server}. It has {n}."),
                    (true, false) => format!("This would end {server} and {n}:"),
                    (false, _) => format!("This would end {n}:"),
                });
                for s in all {
                    let me = if s.caller { "  <- THIS COMMAND RUNS INSIDE IT" } else { "" };
                    out.push(format!("  app {}  {}  ({}, {}){me}", s.id, plain(&s.name), plain(&s.cmd), s.state));
                }
            }
        }
        let among = self.sessions.iter().flatten().any(|s| s.caller);
        out.push(
            match self.caller {
                _ if among => "Your own session is one of them: it would end too.",
                Caller::App(_) => "You run inside another app of this tuiui, which is not one of them.",
                Caller::OtherApp => "You run inside a tuiui app, but it is not in this list.",
                Caller::Outside => "You do not run inside one of them, as far as the process list shows.",
            }
            .to_string(),
        );
        out
    }

    /// The text for a caller that cannot be asked on screen. `given` is a code
    /// that does not fit.
    pub fn refusal(&self, given: Option<&str>) -> String {
        let mut out = vec![match given {
            None => format!("tuiui {}: nothing was stopped, this needs a confirmation.", self.cmd),
            Some(c) => format!(
                "tuiui {}: nothing was stopped. The code {} is not for what runs now: the sessions changed, or it was made for another command.",
                self.cmd,
                plain(c)
            ),
        }];
        out.extend(self.listing());
        out.push("If all of this is meant to end, run exactly:".into());
        out.push(format!("  {}", self.confirm_command()));
        out.push("The code is only for this list. If it changes, tuiui asks again.".into());
        out.join("\n")
    }

    /// The question in a terminal; the answer is typed behind it.
    pub fn question(&self) -> String {
        format!("{}\nEnd it? Enter keeps everything running. [y/N] ", self.listing().join("\n"))
    }

    /// The refusal for programs, one line of JSON.
    pub fn refusal_json(&self, given: Option<&str>) -> String {
        serde_json::json!({
            "stopped": false,
            "reason": if given.is_some() { "changed" } else { "confirm" },
            "command": self.cmd,
            "instance": self.instance,
            "app_server": self.server,
            "sessions": self.sessions.as_ref().ok(),
            "caller_inside": self.caller != Caller::Outside,
            "confirm": self.code(),
            "confirm_command": self.confirm_command(),
        })
        .to_string()
    }

    /// The log line of a stop that was confirmed `how`.
    pub fn log_line(&self, by: &str, how: &str) -> String {
        let what = match &self.sessions {
            Ok(all) => all.iter().map(|s| format!("{}:{}", s.id, plain(&s.name))).collect::<Vec<_>>().join(" "),
            Err(_) => "not listed".into(),
        };
        let server = if self.server { "the app server and " } else { "" };
        format!("stop: `tuiui {}` by {by}, confirmed by {how}: {server}apps [{what}] of {}", self.cmd, plain(&self.instance))
    }
}

/// A name another program chose, without anything a terminal would act on, and
/// not longer than a line.
pub fn plain(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).take(200).collect()
}

/// `s` as one word of a POSIX shell.
fn quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+,@%=:".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// `--confirm CODE` and `--json` taken out of `args`, wherever they stand before
/// a `--`; every other word is left for the command.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Taken {
    pub confirm: Option<String>,
    pub json: bool,
    pub rest: Vec<String>,
}

/// See [`Taken`]. The error is a usage error.
pub fn take(args: &[String]) -> Result<Taken, String> {
    let mut out = Taken::default();
    let mut words = args.iter();
    while let Some(a) = words.next() {
        match a.as_str() {
            "--" => {
                out.rest.push(a.clone());
                out.rest.extend(words.by_ref().cloned());
            }
            "--json" => out.json = true,
            "--confirm" => {
                let code = words.next().filter(|c| !c.starts_with('-')).ok_or("--confirm needs the code the question gave, nothing was done")?;
                out.confirm = Some(code.clone());
            }
            _ => out.rest.push(a.clone()),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: u64, name: &str) -> Session {
        Session { id, name: name.into(), cmd: "claude".into(), pid: Some(100 + id as u32), started: Some(7), state: "working", caller: false }
    }

    fn plan(sessions: Vec<Session>) -> Plan {
        Plan {
            cmd: "kill",
            args: vec![],
            program: "tuiui".into(),
            instance: "/run/x/tuiui-me".into(),
            names_instance: true,
            server: true,
            run: (Some(9), Some(1)),
            daemon: (Some(8), Some(1)),
            sessions: Ok(sessions),
            caller: Caller::Outside,
        }
    }

    #[test]
    fn the_code_holds_for_the_same_sessions_only() {
        let base = plan(vec![session(1, "one"), session(2, "two")]);
        let code = base.code();
        assert!(code.len() == 8 && code.bytes().all(|b| b.is_ascii_hexdigit()), "{code}");
        let mut same = plan(vec![session(2, "two"), session(1, "one")]);
        same.sessions.as_mut().unwrap()[0].state = "idle";
        same.sessions.as_mut().unwrap()[1].caller = true;
        same.caller = Caller::App(1);
        assert_eq!(same.code(), code, "order, state and caller are no change");

        let mut others = vec![plan(vec![session(1, "one")]), plan(vec![session(1, "one"), session(2, "two"), session(3, "three")])];
        let mut p = plan(vec![session(1, "one"), session(2, "two")]);
        p.sessions.as_mut().unwrap()[1].pid = Some(999);
        others.push(p);
        let mut p = plan(vec![session(1, "one"), session(2, "two")]);
        p.sessions.as_mut().unwrap()[1].started = Some(8);
        others.push(p);
        others.push(Plan { cmd: "kill-app", ..base.clone() });
        others.push(Plan { args: vec!["one".into()], ..base.clone() });
        others.push(Plan { instance: "/run/x/other".into(), ..base.clone() });
        others.push(Plan { run: (Some(10), Some(1)), ..base.clone() });
        others.push(Plan { sessions: Err("busy".into()), ..base.clone() });
        for o in others {
            assert_ne!(o.code(), code, "{o:?}");
        }
    }

    #[test]
    fn the_refusal_says_what_an_agent_has_to_know() {
        let mut p = plan(vec![session(1, "one"), session(2, "two")]);
        p.sessions.as_mut().unwrap()[1].caller = true;
        p.caller = Caller::App(2);
        let want = format!(
            "tuiui kill: nothing was stopped, this needs a confirmation.\n\
             This would end the app server of /run/x/tuiui-me and 2 running sessions:\n  \
             app 1  one  (claude, working)\n  \
             app 2  two  (claude, working)  <- THIS COMMAND RUNS INSIDE IT\n\
             Your own session is one of them: it would end too.\n\
             If all of this is meant to end, run exactly:\n  \
             tuiui --instance /run/x/tuiui-me kill --confirm {}\n\
             The code is only for this list. If it changes, tuiui asks again.",
            p.code()
        );
        assert_eq!(p.refusal(None), want);
        assert!(p.refusal(Some("0000")).starts_with("tuiui kill: nothing was stopped. The code 0000 is not for what runs now"));
        let v: serde_json::Value = serde_json::from_str(&p.refusal_json(None)).unwrap();
        assert_eq!((v["stopped"].as_bool(), v["reason"].as_str()), (Some(false), Some("confirm")));
        assert_eq!(v["confirm"], p.code());
        assert_eq!(v["sessions"][1]["name"], "two");
        assert_eq!(v["sessions"][1]["caller"], true);
    }

    #[test]
    fn sessions_that_cannot_be_listed_are_not_called_none() {
        let p = Plan { sessions: Err("it does not answer".into()), ..plan(vec![]) };
        let text = p.refusal(None);
        assert!(text.contains("EVERY session in it") && text.contains("cannot be listed: it does not answer"), "{text}");
        assert!(serde_json::from_str::<serde_json::Value>(&p.refusal_json(None)).unwrap()["sessions"].is_null());
    }

    #[test]
    fn names_cannot_write_to_the_terminal_and_words_are_quoted() {
        let mut p = plan(vec![session(1, "a\x1b[2J\nb")]);
        p.cmd = "restart";
        p.args = vec!["it's".into(), "--".into(), "sh".into(), "-c".into(), "echo $x".into()];
        assert!(!p.refusal(None).contains('\x1b'));
        let c = p.confirm_command();
        assert!(c.ends_with(r"'it'\''s' -- sh -c 'echo $x'"), "{c}");
        assert!(!p.log_line("pid 1", "code").contains('\n'));
    }

    #[test]
    fn confirm_and_json_are_taken_out_before_two_dashes() {
        let w = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let t = take(&w("--confirm ab12 one --json -- x --json --confirm y")).unwrap();
        assert_eq!((t.confirm.as_deref(), t.json), (Some("ab12"), true));
        assert_eq!(t.rest, w("one -- x --json --confirm y"));
        assert!(take(&w("one --confirm")).is_err());
        assert!(take(&w("--confirm --json")).is_err());
    }
}
