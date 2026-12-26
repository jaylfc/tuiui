//! `tuiui ps --watch --json`: the app list as a live stream, one JSON object
//! per line. This module decides what counts as news; it reads no socket and
//! no clock, so tests drive it directly.
//!
//! ```json
//! {"event":"hello","proto":12,"mode":"poll","instance":"/run/user/1000/tuiui-jay","server":{"pid":410,"started":88123}}
//! {"event":"seats","closed":null}
//! {"event":"app","app":{"id":3,"cmd":"bash", ...the `ps --json` row without `args`}}
//! {"event":"ready"}
//! {"event":"gone","id":3,"pid":4100,"started":90210}
//! {"event":"ping"}
//! {"event":"server_gone"}
//! ```

use crate::pslist::PsRow;
use serde::Serialize;
use std::path::Path;
use std::time::{Duration, Instant};

/// Shortest pause between two lines of one app that differ only in its title.
/// Several tools animate a spinner there.
pub const TITLE_EVERY: Duration = Duration::from_secs(2);

/// One run of the app server. App ids start from 1 again in the next one.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Server {
    pub pid: Option<u32>,
    /// See [`crate::procs::Proc::started`].
    pub started: Option<u64>,
}

/// One line of the stream.
#[derive(Serialize, Debug)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event<'a> {
    /// First line. A reader forgets every row it had of this instance.
    Hello { proto: u32, mode: &'static str, instance: &'a Path, server: Server },
    /// Why saved seats were left closed at the start of the machine, or null:
    /// see [`crate::atstart::reason`]. After `Hello`, and when it changes.
    Seats { closed: Option<String> },
    /// A new or changed app: always the whole row, but for its launch
    /// arguments, which can hold secrets.
    App { app: Box<PsRow> },
    /// Every app that existed at the start has been listed.
    Ready,
    /// The app left the list.
    Gone { id: u64, pid: Option<u32>, started: Option<u64> },
    /// Nothing happened for a while; the stream is alive.
    Ping,
    /// The app server ended, and every app with it. Last line.
    ServerGone,
}

struct Sent {
    row: PsRow,
    /// When a line last went out for a new title alone.
    title_at: Option<Instant>,
}

/// What the reader has been told so far.
#[derive(Default)]
pub struct Watch {
    sent: Vec<Sent>,
    closed: Option<Option<String>>,
}

impl Watch {
    /// The line for the saved seats, if it is news.
    pub fn seats(&mut self, closed: Option<String>) -> Option<Event<'static>> {
        if self.closed.as_ref() == Some(&closed) {
            return None;
        }
        self.closed = Some(closed.clone());
        Some(Event::Seats { closed })
    }

    /// Compare the list as it is `now` with what was sent; returns the lines
    /// to send. A change held back here is found again by the next call.
    pub fn step(&mut self, rows: Vec<PsRow>, now: Instant) -> Vec<Event<'static>> {
        let mut out = Vec::new();
        self.sent.retain(|s| {
            let stays = rows.iter().any(|r| r.id == s.row.id);
            if !stays {
                out.push(Event::Gone { id: s.row.id, pid: s.row.pid, started: s.row.started });
            }
            stays
        });
        for mut row in rows {
            row.args = None;
            let Some(s) = self.sent.iter_mut().find(|s| s.row.id == row.id) else {
                out.push(Event::App { app: Box::new(row.clone()) });
                self.sent.push(Sent { row, title_at: None });
                continue;
            };
            // Always different, and no news.
            let age = std::mem::replace(&mut row.age_secs, s.row.age_secs);
            if row == s.row {
                continue;
            }
            if only_title(&s.row, &row) {
                if s.title_at.is_some_and(|t| now.saturating_duration_since(t) < TITLE_EVERY) {
                    continue;
                }
                s.title_at = Some(now);
            }
            row.age_secs = age;
            out.push(Event::App { app: Box::new(row.clone()) });
            s.row = row;
        }
        out
    }
}

/// Whether two different rows of one app differ in nothing but its title.
fn only_title(old: &PsRow, new: &PsRow) -> bool {
    let mut old = old.clone();
    old.app_title.clone_from(&new.app_title);
    old.label.clone_from(&new.label);
    old.name.clone_from(&new.name);
    old == *new
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentstate::State;
    use crate::apphost::AppListEntry;
    use crate::pslist::{rows, Seen};

    fn row(id: u64) -> PsRow {
        let e = AppListEntry {
            app: id,
            cmd: "bash".into(),
            args: vec!["--token".into(), "s3cret".into()],
            pid: Some(100 + id as u32),
            cols: 80,
            rows: 24,
            age_secs: 5,
            alive: true,
            meta: vec![],
            title: Some("t".into()),
            cwd: None,
            viewers: 0,
        };
        rows(&[e], |_| Seen { started: Some(7), ..Default::default() }).remove(0)
    }

    fn lines(ev: Vec<Event>) -> Vec<String> {
        ev.iter()
            .map(|e| match e {
                Event::App { app } => format!("app {} {} {}", app.id, app.state.as_str(), app.app_title.as_deref().unwrap_or("")),
                e => serde_json::to_string(e).unwrap(),
            })
            .collect()
    }

    #[test]
    fn only_news_is_sent() {
        let (mut w, t) = (Watch::default(), Instant::now());
        assert_eq!(lines(w.step(vec![row(1), row(2)], t)), ["app 1 unknown t", "app 2 unknown t"]);
        let older = PsRow { age_secs: 9, ..row(1) };
        assert!(w.step(vec![older, row(2)], t).is_empty(), "the age alone is no news");
        let busy = PsRow { state: State::Working, age_secs: 9, ..row(1) };
        let ev = w.step(vec![busy.clone()], t);
        let busy = PsRow { args: None, ..busy };
        assert!(matches!(&ev[1], Event::App { app } if **app == busy), "the whole row, with its present age: {ev:?}");
        assert_eq!(lines(ev), [r#"{"event":"gone","id":2,"pid":102,"started":7}"#, "app 1 working t"]);
        // A restarted app keeps its id and is another run.
        let ev = w.step(vec![PsRow { pid: Some(999), ..busy }], t);
        assert_eq!(lines(ev), ["app 1 working t"]);
        assert_eq!(lines(w.step(vec![], t)), [r#"{"event":"gone","id":1,"pid":999,"started":7}"#]);
    }

    #[test]
    fn a_spinning_title_is_held_back_but_nothing_else() {
        let (mut w, t) = (Watch::default(), Instant::now());
        let title = |s: &str| PsRow { app_title: Some(s.into()), label: s.into(), name: s.into(), ..row(1) };
        let at = |ms: u64| t + Duration::from_millis(ms);
        w.step(vec![title("a")], t);
        assert_eq!(lines(w.step(vec![title("b")], at(100))), ["app 1 unknown b"]);
        for ms in (200..2100).step_by(100) {
            assert!(w.step(vec![title(&ms.to_string())], at(ms)).is_empty(), "{ms}");
        }
        // A state change goes out at once, with the newest title.
        let busy = |s| PsRow { state: State::Working, ..title(s) };
        assert_eq!(lines(w.step(vec![busy("c")], at(1500))), ["app 1 working c"]);
        // The last title is never lost: it goes out when the pause is over.
        assert!(w.step(vec![busy("d")], at(1600)).is_empty());
        assert_eq!(lines(w.step(vec![busy("d")], at(2100))), ["app 1 working d"]);
    }

    #[test]
    fn the_other_lines_have_their_documented_shape() {
        let server = Server { pid: Some(4), started: Some(5) };
        let hello = Event::Hello { proto: 12, mode: "poll", instance: Path::new("/i"), server };
        assert_eq!(
            lines(vec![hello, Event::Seats { closed: None }, Event::Ready, Event::Ping, Event::ServerGone]),
            [
                r#"{"event":"hello","proto":12,"mode":"poll","instance":"/i","server":{"pid":4,"started":5}}"#,
                r#"{"event":"seats","closed":null}"#,
                r#"{"event":"ready"}"#,
                r#"{"event":"ping"}"#,
                r#"{"event":"server_gone"}"#,
            ]
        );
        let ev = Watch::default().step(vec![row(3)], Instant::now()).remove(0);
        let v = serde_json::to_value(ev).unwrap();
        assert!(v["app"].get("args").is_none(), "launch arguments can hold secrets: {v}");
        assert_eq!((&v["event"], &v["app"]["id"], &v["app"]["tool"]), (&"app".into(), &3.into(), &serde_json::Value::Null));
    }
}
