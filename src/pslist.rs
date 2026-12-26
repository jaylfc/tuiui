//! `tuiui ps --json`: the machine-readable list of hosted apps (used by the
//! Prism Android app to show tuiui and its individual apps). Built from the
//! apphost's `ListApps` reply, decoding the desktop's window metadata for the
//! dock group / label. Keep keys stable — external clients parse them.
//!
//! ```json
//! {"proto":5,"instance":"/run/user/1000/tuiui-jay","apps":[{"id":3,"pid":4100,"cmd":"claude","args":[],"alive":true,
//!   "age_secs":620,"cols":120,"rows":40,"group":"Claude Code","launch_name":"Claude Code",
//!   "label":"Prism bugs","app_title":"✳ Prism bugs","user_renamed":false,
//!   "on_desktop":true,"minimized":false,
//!   "claude":{"session_id":"ffad21dc-…","name":"Prism bugs"},
//!   "name":"Prism bugs","cwd":"/home/me/src/prism","started":812345,
//!   "tool":"claude","tool_pid":4100,"tool_started":812345,"tool_cwd":"/home/me/src/prism"}]}
//! ```

use crate::apphost::AppListEntry;
use crate::agentstate::State;
use crate::claude::SessionRef;
use crate::codetool::ToolRun;
use crate::procs::Proc;
use serde::Serialize;
use std::path::PathBuf;

/// What the CLI prints when the apphost never answers: before protocol v3 it
/// served one frontend at a time, and the desktop daemon stays connected for
/// its whole life (attached client or not), so every other connection queued.
pub const BUSY_HINT: &str = "tuiui: the app server did not answer within 3s. It is probably an older \
(pre-v3) apphost that serves one connection at a time and is busy with the desktop daemon. \
On a busy machine, just try again. An older one stays like this until you restart it: `tuiui kill`, \
then `tuiui`. That CLOSES ALL APPS, so it asks first.";

/// Longest title, label and name in a row, in bytes. A program can set a title
/// of any length, and every change of it is printed again.
const TITLE_MAX: usize = 1024;

/// One app row.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct PsRow {
    /// The apphost app id (what `tuiui view <id>` / `kill-app <id>` take).
    pub id: u64,
    pub pid: Option<u32>,
    pub cmd: String,
    /// Launch arguments; left out of `ps --watch`, whose lines are passed on
    /// to other machines: they can hold secrets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    pub alive: bool,
    pub age_secs: u64,
    pub cols: i32,
    pub rows: i32,
    /// Dock group (the immutable launch name the dock groups windows by);
    /// falls back to the command's basename when no desktop window exists.
    pub group: String,
    /// The app's permanent address: the same value as `group`, under the name
    /// `tuiui launch --name` gives it.
    pub launch_name: String,
    /// Window label: the user's rename, else the label the desktop derived
    /// from the app's title, else the app's title (Claude glyph stripped),
    /// else the group.
    pub label: String,
    /// The app's raw OSC 0/2 title, if it set one.
    pub app_title: Option<String>,
    pub user_renamed: bool,
    /// A desktop window exists for the app (it stored window metadata).
    pub on_desktop: bool,
    pub minimized: bool,
    /// The Claude Code session running in the app's process tree, if any.
    pub claude: Option<PsClaude>,
    /// What the window is called now: the window label, else the dock group,
    /// else the command basename. Never empty.
    pub name: String,
    /// The working directory the app was spawned in (`null` = unknown, e.g.
    /// an apphost older than protocol v5).
    pub cwd: Option<String>,
    /// Agent state: `working`, `idle`, `blocked`, `exited` or `unknown`
    /// (from the app's Claude session, never a screen-text guess), or
    /// `paused` when the system says that `tool` is stopped.
    pub state: State,
    /// When the state was last established: the session's `statusUpdatedAt`
    /// in ms, or 0 when unknown.
    pub state_since: u64,
    /// What a `waiting` Claude session is waiting for (e.g. `"input needed"`).
    pub waiting_for: Option<String>,
    /// `tuiui launch --answer` rules that ended without matching (timed out
    /// or cancelled by the person); empty for every other app.
    pub answers_unmatched: Vec<String>,
    /// Start time of the app's process, in the system's own unit; compare it
    /// for equality only. Like the four fields below `null` = unknown.
    pub started: Option<u64>,
    /// The coding tool running in the app's terminal now, however it was
    /// started (see [`crate::codetool`]); `null` when there is none.
    pub tool: Option<&'static str>,
    /// `tool_pid` and `tool_started` name one run of the tool.
    pub tool_pid: Option<u32>,
    pub tool_started: Option<u64>,
    /// The tool's own working directory; `cwd` is where the APP started, which
    /// for a tool typed into a shell is often another folder.
    pub tool_cwd: Option<String>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct PsClaude {
    pub session_id: String,
    pub name: Option<String>,
}

/// The whole `ps --json` document.
#[derive(Serialize, Debug)]
pub struct PsList {
    /// The apphost protocol version that answered (0 = too old to say).
    pub proto: u32,
    /// The socket dir this `ps` talks to (`$XDG_RUNTIME_DIR/tuiui-<user>`),
    /// so scripts can match an instance's processes for cleanup.
    pub instance: PathBuf,
    /// Why the saved seats were not opened after this start of the machine
    /// ([`crate::atstart`]), or null.
    pub seats_closed: Option<String>,
    pub apps: Vec<PsRow>,
}

/// What the system says about one app's processes, beside the app server's list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Seen {
    /// The Claude session of `tool`, or without a tool the first in the app's tree.
    pub session: Option<SessionRef>,
    pub started: Option<u64>,
    pub tool: Option<ToolRun>,
    pub tool_cwd: Option<String>,
}

impl Seen {
    /// The app's agent state, since when (ms, 0 = unknown), and what it waits for.
    pub fn state(&self, alive: bool) -> (State, u64, Option<String>) {
        // Another tool's state is not Claude's, even with Claude in the tree.
        let session = self.session.as_ref().filter(|_| self.tool.is_none_or(|t| t.tool == "claude"));
        if alive && self.tool.is_some_and(|t| t.paused) {
            // Claude's file still says what it did before it was stopped.
            return (State::Paused, 0, None);
        }
        (
            crate::agentstate::state_of(session, alive),
            crate::agentstate::state_since(session, alive),
            // A dead app waits for nothing, whatever its last session record says.
            session.filter(|_| alive).and_then(|s| s.waiting_for.clone()),
        )
    }
}

/// The first [`TITLE_MAX`] bytes, without half a letter at the end.
fn cut(mut s: String) -> String {
    s.truncate(s.floor_char_boundary(TITLE_MAX));
    s
}

/// Build the rows; `look` says what runs in an app (pure callers/tests pass a
/// stub, the real one is [`Probe::look`]).
pub fn rows(apps: &[AppListEntry], look: impl Fn(&AppListEntry) -> Seen) -> Vec<PsRow> {
    apps.iter()
        .map(|a| {
            let meta = crate::session::decode_window_meta(&a.meta);
            let base = a.cmd.rsplit('/').next().unwrap_or(&a.cmd).to_string();
            let group = meta.as_ref().map(|m| m.group.clone()).filter(|g| !g.is_empty()).unwrap_or_else(|| base.clone());
            let from_title = a.title.as_deref().and_then(|t| {
                if crate::claude::is_claude_app(&a.cmd, &group) {
                    crate::claude::label_from_title(t)
                } else {
                    Some(t.trim().to_string()).filter(|t| !t.is_empty())
                }
            });
            let label = meta
                .as_ref()
                .map(|m| m.label.clone())
                .filter(|l| !l.is_empty())
                .or(from_title)
                .unwrap_or_else(|| group.clone());
            let label = cut(label);
            let name = [&label, &group, &base]
                .into_iter()
                .find(|s| !s.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| format!("app-{}", a.app));
            let seen = look(a);
            let (state, state_since, waiting_for) = seen.state(a.alive);
            let tool = seen.tool.filter(|_| a.alive);
            PsRow {
                id: a.app,
                pid: a.pid,
                answers_unmatched: meta.as_ref().map(|m| m.answers_unmatched.clone()).unwrap_or_default(),
                cmd: a.cmd.clone(),
                args: Some(a.args.clone()),
                alive: a.alive,
                age_secs: a.age_secs,
                cols: a.cols,
                rows: a.rows,
                launch_name: group.clone(),
                group,
                label,
                app_title: a.title.clone().map(cut),
                user_renamed: meta.as_ref().map(|m| m.user_renamed).unwrap_or(false),
                on_desktop: meta.is_some(),
                minimized: meta.as_ref().map(|m| m.minimized).unwrap_or(false),
                claude: seen.session.as_ref().map(|s| PsClaude { session_id: s.session_id.clone(), name: s.name.clone() }),
                name,
                cwd: a.cwd.clone(),
                state,
                state_since,
                waiting_for,
                started: seen.started,
                tool: tool.map(|t| t.tool),
                tool_pid: tool.map(|t| t.pid),
                tool_started: tool.map(|t| t.started),
                tool_cwd: tool.and(seen.tool_cwd),
            }
        })
        .collect()
}

/// Each app as a target: exactly the `launch_name` and `name` `ps --json`
/// reports, so a target can never disagree with what `ps` printed. Neither
/// depends on the Claude lookup, so none is made.
pub fn app_targets(apps: &[AppListEntry]) -> Vec<crate::target::AppRef> {
    rows(apps, |_| Seen::default())
        .into_iter()
        .map(|r| crate::target::AppRef { id: r.id, launch_name: r.launch_name, name: r.name, alive: r.alive })
        .collect()
}

/// One look at the process table, asked about many apps.
pub struct Probe {
    procs: Vec<Proc>,
    edges: Vec<(u32, u32)>,
    cfg: Option<PathBuf>,
}

impl Probe {
    pub fn new() -> Probe {
        let procs = crate::procs::all();
        // Where `procs` knows nothing the tree still finds Claude's session.
        let edges = if procs.is_empty() {
            crate::claude::process_edges()
        } else {
            procs.iter().map(|p| (p.ppid, p.pid)).collect()
        };
        Probe { procs, edges, cfg: crate::claude::config_dir() }
    }

    /// Claude's session files and the tool's command line are read anew on
    /// every call; only the table itself is as old as the probe.
    pub fn look(&self, a: &AppListEntry) -> Seen {
        let Some(pid) = a.pid else { return Seen::default() };
        let tool = crate::codetool::find(pid, &self.procs, crate::procs::argv);
        let from = tool.filter(|t| t.tool == "claude").map_or(pid, |t| t.pid);
        Seen {
            session: self
                .cfg
                .as_ref()
                .and_then(|c| crate::claude::find_session_in(c, &crate::claude::descendants(from, &self.edges))),
            // The pid of an app that has exited may belong to a stranger by now.
            started: self.procs.iter().find(|p| a.alive && p.pid == pid).map(|p| p.started),
            tool,
            tool_cwd: tool.and_then(|t| crate::procs::cwd(t.pid)),
        }
    }
}

impl Default for Probe {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(app: u64, cmd: &str, meta: &str, title: Option<&str>) -> AppListEntry {
        AppListEntry {
            app,
            cmd: cmd.into(),
            args: vec![],
            pid: Some(100 + app as u32),
            cols: 80,
            rows: 24,
            age_secs: 5,
            alive: true,
            meta: meta.as_bytes().to_vec(),
            title: title.map(str::to_string),
            cwd: Some("/work/x".into()),
            viewers: 0,
        }
    }

    #[test]
    fn name_and_cwd_fill_with_fallbacks() {
        // Label wins.
        let r = &rows(&[entry(3, "claude", META, Some("t"))], |_| Seen::default())[0];
        assert_eq!((r.name.as_str(), r.cwd.as_deref()), ("Renamed", Some("/work/x")));
        // No meta, no title: the group, which is the command basename.
        let r = &rows(&[entry(2, "/usr/bin/btop", "", None)], |_| Seen::default())[0];
        assert_eq!(r.name, "btop");
        // Even an empty cmd never yields an empty name.
        let r = &rows(&[entry(5, "", "", None)], |_| Seen::default())[0];
        assert!(!r.name.is_empty());
        // Old entries without cwd parse.
        let old = r#"{"app":1,"cmd":"sh","args":[],"pid":null,"cols":1,"rows":1,"age_secs":0,"alive":true}"#;
        let e: AppListEntry = serde_json::from_str(old).unwrap();
        assert_eq!(e.cwd, None);
        let v = serde_json::to_value(&rows(&[e], |_| Seen::default())[0]).unwrap();
        assert!(v["cwd"].is_null() && v["name"] == "sh");
    }

    #[test]
    fn a_huge_title_is_cut() {
        // Two bytes per letter, and one before them: the limit falls inside a letter.
        let title = format!("x{}", "é".repeat(1_500_000));
        let e = entry(1, "sh", "", Some(&title));
        let r = &rows(std::slice::from_ref(&e), |_| Seen::default())[0];
        for s in [r.app_title.as_ref().unwrap(), &r.label, &r.name] {
            assert!(title.starts_with(s.as_str()) && (1000..=TITLE_MAX).contains(&s.len()), "{} bytes", s.len());
        }
        assert_eq!(app_targets(&[e])[0].name, r.name, "a target is what `ps` printed");
        // The same when the desktop passed it on as the window's label.
        let meta = format!(r#"{{"rect":{{"x":0,"y":0,"w":1,"h":1}},"title":"{title}","z":1,"minimized":false}}"#);
        let r = &rows(&[entry(1, "sh", &meta, None)], |_| Seen::default())[0];
        assert!(r.label.len() <= TITLE_MAX && r.name.len() <= TITLE_MAX);
    }

    const META: &str = r#"{"rect":{"x":1,"y":2,"w":40,"h":12},"title":"Renamed","z":3,"minimized":true,"app_key":"Claude Code","user_renamed":true}"#;

    #[test]
    fn row_shape_from_desktop_meta() {
        let rows = rows(&[entry(3, "claude", META, Some("✳ Session x"))], |a| {
            assert_eq!(a.app, 3);
            Seen { session: Some(session("busy")), ..Default::default() }
        });
        let v = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(v["id"], 3);
        assert_eq!(v["pid"], 103);
        assert_eq!(v["cmd"], "claude");
        assert_eq!(v["alive"], true);
        assert_eq!(v["group"], "Claude Code");
        assert_eq!(v["launch_name"], v["group"]);
        assert_eq!(v["label"], "Renamed");
        assert_eq!(v["app_title"], "✳ Session x");
        assert_eq!(v["user_renamed"], true);
        assert_eq!(v["on_desktop"], true);
        assert_eq!(v["minimized"], true);
        assert_eq!(v["claude"]["session_id"], "sid");
        assert_eq!(v["claude"]["name"], "Session x");
        for key in ["args", "age_secs", "cols", "rows"] {
            assert!(v.get(key).is_some(), "missing {key}");
        }
    }

    #[test]
    fn a_dead_app_does_not_take_the_start_time_of_whoever_has_its_pid() {
        let me = AppListEntry { pid: Some(std::process::id()), ..entry(1, "sh", "", None) };
        let probe = Probe::new();
        if crate::procs::all().is_empty() {
            return; // a system `procs` cannot read
        }
        assert!(probe.look(&me).started.is_some());
        assert_eq!(probe.look(&AppListEntry { alive: false, ..me }).started, None);
    }

    fn session(status: &str) -> SessionRef {
        SessionRef {
            pid: 9,
            session_id: "sid".into(),
            name: Some("Session x".into()),
            status: Some(status.into()),
            waiting_for: Some("input needed".into()),
            status_at: 77,
        }
    }

    #[test]
    fn the_state_is_that_of_the_tool_in_front() {
        let seen = |tool: Option<&'static str>, paused| Seen {
            session: Some(session("waiting")),
            started: Some(1),
            tool: tool.map(|tool| ToolRun { tool, pid: 9, started: 2, paused }),
            tool_cwd: Some("/work/y".into()),
        };
        let row = |s: Seen, alive| rows(&[AppListEntry { alive, ..entry(1, "bash", "", None) }], |_| s.clone()).remove(0);
        let short = |r: &PsRow| (r.tool, r.state, r.state_since, r.waiting_for.is_some());

        let r = row(seen(Some("claude"), false), true);
        assert_eq!(short(&r), (Some("claude"), State::Blocked, 77, true));
        assert_eq!((r.tool_pid, r.tool_started, r.tool_cwd.as_deref()), (Some(9), Some(2), Some("/work/y")));
        assert_eq!(r.cwd.as_deref(), Some("/work/x"), "where the app started");
        // Stopped: Claude's file still holds the state from before.
        assert_eq!(short(&row(seen(Some("claude"), true), true)), (Some("claude"), State::Paused, 0, false));
        // Another tool in front of a Claude in the same tree.
        let r = row(seen(Some("grok"), false), true);
        assert_eq!(short(&r), (Some("grok"), State::Unknown, 0, false));
        assert!(r.claude.is_some(), "the session itself is still reported");
        // No known tool in front: as before this field existed.
        let r = row(seen(None, false), true);
        assert_eq!(short(&r), (None, State::Blocked, 77, true));
        assert_eq!(r.tool_cwd, None);
        let r = row(seen(Some("claude"), true), false);
        assert_eq!(short(&r), (None, State::Exited, 0, false));
        assert_eq!((r.tool_pid, r.tool_started, r.tool_cwd), (None, None, None));
    }

    #[test]
    fn falls_back_without_meta() {
        // Claude title → stripped label; group = command basename.
        let r = &rows(&[entry(1, "/usr/bin/claude", "", Some("✻ Busy one"))], |_| Seen::default())[0];
        assert_eq!((r.group.as_str(), r.label.as_str(), r.on_desktop), ("claude", "Busy one", false));
        assert!(r.claude.is_none());
        // Other app, no title → the group.
        let r = &rows(&[entry(2, "btop", "", None)], |_| Seen::default())[0];
        assert_eq!((r.group.as_str(), r.label.as_str()), ("btop", "btop"));
        // Old-style meta (no app_key / user_renamed) still decodes.
        let old = r#"{"rect":{"x":0,"y":0,"w":10,"h":5},"title":"htop","z":1,"minimized":false}"#;
        let r = &rows(&[entry(4, "htop", old, None)], |_| Seen::default())[0];
        assert_eq!((r.group.as_str(), r.label.as_str(), r.user_renamed), ("htop", "htop", false));
    }

    #[test]
    fn document_is_an_object_with_apps() {
        let doc = PsList {
            proto: 3,
            instance: PathBuf::from("/run/user/1000/tuiui-jay"),
            seats_closed: None,
            apps: rows(&[entry(1, "sh", "", None)], |_| Seen::default()),
        };
        let v = serde_json::to_value(&doc).unwrap();
        assert_eq!(v["proto"], 3);
        assert_eq!(v["instance"], "/run/user/1000/tuiui-jay");
        assert!(v["apps"].is_array());
        assert!(v.as_object().unwrap().get("seats_closed").unwrap().is_null());
    }
}
