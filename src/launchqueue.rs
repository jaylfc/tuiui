//! Apps that were launched while no app server could take them, and the lines
//! that say so.

use crate::buffer::CellBuffer;
use crate::compositor::Layer;
use crate::geometry::Point;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How long "Could not start ..." stays.
const FAILED_FOR: Duration = Duration::from_secs(8);

pub const ASSISTANT: &str = "Assistant";

/// An app to open, with everything already resolved.
pub struct Launch {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub maximized: bool,
    pub answers: Vec<crate::autoanswer::AnswerSpec>,
    pub answer_timeout: u64,
    /// The token `tuiui launch` sent, kept so the window's `WinMeta` carries it
    /// and the desktop can answer `LaunchResult` with this app's number/pid.
    /// `None` for launches that do not ask (the desktop, seats, the assistant).
    pub token: Option<String>,
}

pub enum Waiting {
    App(Launch),
    Assistant { command: String, args: Vec<String>, dir: PathBuf },
}

impl Waiting {
    fn name(&self) -> &str {
        match self {
            Waiting::App(l) => &l.name,
            Waiting::Assistant { .. } => ASSISTANT,
        }
    }
}

#[derive(Default)]
pub struct LaunchQueue {
    waiting: Vec<Waiting>,
    failed: Vec<(String, Instant)>,
}

impl LaunchQueue {
    /// Keep a launch for the next app server. There is one assistant, however
    /// often its button is used.
    pub fn push(&mut self, launch: Waiting) {
        let again = matches!(launch, Waiting::Assistant { .. })
            && self.waiting.iter().any(|w| matches!(w, Waiting::Assistant { .. }));
        if !again {
            self.waiting.push(launch);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    /// Everything that waits, in the order it was asked for.
    pub fn take(&mut self) -> Vec<Waiting> {
        std::mem::take(&mut self.waiting)
    }

    pub fn note_failed(&mut self, name: &str) {
        self.failed.retain(|(_, at)| at.elapsed() < FAILED_FOR);
        self.failed.push((name.to_string(), Instant::now()));
    }

    fn lines(&self) -> Vec<String> {
        let failed: Vec<&str> =
            self.failed.iter().filter(|(_, at)| at.elapsed() < FAILED_FOR).map(|(n, _)| n.as_str()).collect();
        let starting: Vec<&str> = self.waiting.iter().map(Waiting::name).collect();
        let mut lines = Vec::new();
        if !failed.is_empty() {
            lines.push(format!(" Could not start {} ", names(&failed)));
        }
        if !starting.is_empty() {
            lines.push(format!(" Starting {}\u{2026} ", names(&starting)));
        }
        lines
    }

    /// The lines, centred right above the dock of a `w` by `h` screen.
    pub fn render(&self, w: i32, h: i32) -> Vec<Layer> {
        let t = crate::theme::current();
        let lines = self.lines();
        let top = h - 1 - lines.len() as i32;
        let mut layers = Vec::new();
        for (line, y) in lines.iter().zip(top..) {
            let width = (line.chars().count() as i32).min(w);
            if width < 1 || y < 1 {
                continue;
            }
            let mut buf = CellBuffer::new(width, 1);
            buf.write_str(0, 0, line, t.desktop_bg, t.accent);
            layers.push(Layer { z: 1500, origin: Point::new((w - width) / 2, y), buf, opacity: 1.0, scissor: None });
        }
        layers
    }
}

/// "a", "a and b", "a, b and 2 more".
fn names(all: &[&str]) -> String {
    match all {
        [] => String::new(),
        [a] => a.to_string(),
        [a, b] => format!("{a} and {b}"),
        [a, b, c] => format!("{a}, {b} and {c}"),
        [a, b, rest @ ..] => format!("{a}, {b} and {} more", rest.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_names_stay_short() {
        assert_eq!(names(&["a"]), "a");
        assert_eq!(names(&["a", "b"]), "a and b");
        assert_eq!(names(&["a", "b", "c"]), "a, b and c");
        assert_eq!(names(&["a", "b", "c", "d"]), "a, b and 2 more");
    }

    #[test]
    fn the_lines_stay_on_a_small_screen() {
        let mut q = LaunchQueue::default();
        q.note_failed("a-rather-long-name");
        q.push(Waiting::Assistant { command: "x".into(), args: vec![], dir: PathBuf::new() });
        for (w, h) in [(1, 1), (10, 3), (100, 30)] {
            for l in q.render(w, h) {
                assert!(l.origin.x >= 0 && l.origin.x + l.buf.width() <= w, "{w}x{h}");
                assert!(l.origin.y >= 1 && l.origin.y < h - 1, "{w}x{h}");
            }
        }
        assert_eq!(q.render(100, 30).len(), 2);
    }
}
