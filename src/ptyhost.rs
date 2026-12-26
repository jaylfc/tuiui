use crate::buffer::CellBuffer;
use crate::cell::{Cell, CellAttrs, Rgba};
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::Config;
use alacritty_terminal::vte::ansi::{Color as AColor, NamedColor, Processor, StdSyncHandler};
use alacritty_terminal::Term;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::io::{Read, Write};
use crate::apphost::wake::Wakers;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Default foreground/background used for cells that reference the terminal's
/// "default" colors (and as a fallback for unresolved named colors).
const DEFAULT_FG: Rgba = Rgba { r: 200, g: 208, b: 220, a: 255 };
// Matches the window panel color (wm::WIN_BG) so an app's default-background
// cells blend seamlessly into the window rather than showing a mismatched fill.
const DEFAULT_BG: Rgba = Rgba { r: 17, g: 20, b: 29, a: 255 };

/// Most input bytes waiting for one app that is not reading them. Over it, new
/// input is dropped whole. Room for several full pastes.
const MAX_PENDING_INPUT: usize = 1 << 20;

/// Shortest gap between a longer input and an Enter sent on its own. Apps take
/// a `\r` in the same read as a burst of text as a pasted new line, so an Enter
/// that queued up behind a slow write must not follow it at once.
const ENTER_GAP: std::time::Duration = std::time::Duration::from_millis(100);

/// Input on its way to one app. A PTY write blocks for as long as the app does
/// not read, and callers hold a lock (the host's, which every app shares, or
/// the emulator's), so they only queue; a thread per app does the writing. The
/// thread ends, and closes its side of the PTY, once every clone is dropped and
/// any write in progress has returned.
#[derive(Clone)]
struct PtyWriter {
    queue: std::sync::mpsc::Sender<Vec<u8>>,
    /// Bytes queued or being written.
    pending: Arc<std::sync::atomic::AtomicUsize>,
}

impl PtyWriter {
    fn new(mut pty: Box<dyn Write + Send>) -> PtyWriter {
        let (queue, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let pending = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let left = pending.clone();
        std::thread::spawn(move || {
            let mut burst_end: Option<Instant> = None;
            for bytes in rx {
                if let (b"\r", Some(end)) = (&bytes[..], burst_end) {
                    std::thread::sleep(ENTER_GAP.saturating_sub(end.elapsed()));
                }
                // A failed write means the app is gone; keep draining so the
                // count stays true until the clones are dropped.
                let _ = pty.write_all(&bytes);
                let _ = pty.flush();
                burst_end = (bytes[..] != b"\r"[..]).then(Instant::now);
                left.fetch_sub(bytes.len(), std::sync::atomic::Ordering::Relaxed);
            }
        });
        PtyWriter { queue, pending }
    }

    /// Queue `bytes`. Never blocks, and never delivers part of a message.
    /// False when they were dropped because the queue is full.
    fn push(&self, bytes: Vec<u8>) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let n = bytes.len();
        if n == 0 {
            return true;
        }
        // One step, so a message that is refused never takes room another needs.
        let mut now = self.pending.load(Relaxed);
        loop {
            if n > MAX_PENDING_INPUT.saturating_sub(now) {
                return false;
            }
            match self.pending.compare_exchange_weak(now, now + n, Relaxed, Relaxed) {
                Ok(_) => break,
                Err(other) => now = other,
            }
        }
        let _ = self.queue.send(bytes);
        true
    }
}

/// Forwards the embedded terminal's replies back to the child over the PTY.
///
/// Apps that probe the terminal — e.g. `tetris` moving the cursor to `999;999`
/// and sending `ESC[6n` to learn the screen size, or a primary device-attributes
/// query — expect an answer on their stdin. The emulator generates those replies
/// as [`Event::PtyWrite`]; without forwarding them the app sees silence (tetris
/// concluded "terminal too small" and exited). Tuiui still polls the grid via
/// [`AppInstance::snapshot`]; this only handles the write-back replies.
#[derive(Clone)]
struct PtyResponder {
    writer: PtyWriter,
    /// Bell rings since last drain (surfaced as dock/tray notifications).
    bells: Arc<std::sync::atomic::AtomicU32>,
    /// Last OSC-52 clipboard store from the app (forwarded to the host terminal).
    clip: Arc<Mutex<Option<String>>>,
    /// Non-draining views of the same events, for the multi-frontend apphost:
    /// each connection keeps its own "last seen" so one frontend draining a bell
    /// or clipboard store can never steal it from another.
    shared: Arc<SharedEvents>,
}

/// Monotonic (never-drained) app events: a running bell total, the latest
/// OSC-52 store with a sequence number, and the app's OSC 0/2 window title.
#[derive(Default)]
pub struct SharedEvents {
    bell_total: std::sync::atomic::AtomicU64,
    clip: Mutex<(u64, Option<String>)>,
    title: Mutex<Option<String>>,
}

impl EventListener for PtyResponder {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) => {
                self.writer.push(text.into_bytes());
            }
            Event::Bell => {
                self.bells.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.shared.bell_total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Event::ClipboardStore(_, text) => {
                if let Ok(mut c) = self.shared.clip.lock() {
                    c.0 += 1;
                    c.1 = Some(text.clone());
                }
                if let Ok(mut c) = self.clip.lock() {
                    *c = Some(text);
                }
            }
            // OSC 0/2: the app's own window title (Claude Code puts its
            // session name here). Surfaced to the frontend, which decides
            // whether a window label follows it.
            Event::Title(t) => {
                if let Ok(mut cur) = self.shared.title.lock() {
                    *cur = Some(t);
                }
            }
            Event::ResetTitle => {
                if let Ok(mut cur) = self.shared.title.lock() {
                    *cur = None;
                }
            }
            _ => {}
        }
    }
}

/// Wake `wakers` when the child `pid` has exited. The end of its output does not
/// tell: another program may hold the terminal open. This only waits, the exit
/// code stays for [`AppInstance::is_alive`] to collect.
fn wake_at_exit(pid: u32, wakers: Wakers) {
    let wait = move || {
        loop {
            // SAFETY: `info` is a valid siginfo_t to write to, and unused.
            let done = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT)
            };
            // Any other error: it was collected already, which is an exit too.
            if done == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                break;
            }
        }
        wakers.wake_all();
    };
    // Without the thread the exit is still seen, up to a second later.
    if let Err(e) = std::thread::Builder::new().name("exit".into()).stack_size(64 * 1024).spawn(wait) {
        crate::dbg_log(&format!("ptyhost: no thread to wait for pid {pid}: {e}"));
    }
}

/// Says whether anything that a frame shows has changed since a look at it.
///
/// Each change stores a number never used before in this process, so a new
/// program in the same slot cannot repeat one of the old program. Whoever
/// changes something calls [`mark`](Self::mark) AFTER the change; whoever
/// copies reads [`get`](Self::get) BEFORE the copy. A change in between is then
/// at worst copied twice, never missed.
#[derive(Clone)]
struct ChangeStamp {
    number: Arc<AtomicU64>,
    /// The connection threads to wake after each change.
    wakers: Wakers,
}

impl ChangeStamp {
    fn new(wakers: Wakers) -> ChangeStamp {
        let stamp = ChangeStamp { number: Arc::new(AtomicU64::new(0)), wakers };
        stamp.mark();
        stamp
    }

    fn mark(&self) {
        self.mark_output(0);
    }

    /// [`mark`](Self::mark) after the app wrote `bytes`.
    fn mark_output(&self, bytes: usize) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.number.store(NEXT.fetch_add(1, Ordering::Relaxed), Ordering::Release);
        self.wakers.wake_for_output(bytes);
    }

    fn get(&self) -> u64 {
        self.number.load(Ordering::Acquire)
    }
}

/// The child's exit code, captured exactly once at the first reap (tsk-cednkh
/// round-2 item 9). `exit_code` alone is not a safe "already captured" flag:
/// after a consumer drains it with [`take`](Self::take) it is `None` again, so a
/// backend that ever yields the wait status twice would re-capture a code that
/// was already reported. `closed` records that a capture already happened (or a
/// deliberate stop discarded it), so no later reap writes one.
#[derive(Default)]
struct ExitCodeOnce {
    /// The captured code, `None` until the first reap captures one.
    code: Option<u32>,
    /// `true` once a code was captured or deliberately discarded.
    closed: bool,
    /// `true` once `kill` was called: a deliberate stop reports no code.
    killed: bool,
}

impl ExitCodeOnce {
    /// The first reap of a child that exited by itself captures the code. A
    /// later reap, even after [`take`](Self::take) drained the code, never
    /// writes one, so a code is reported to exactly one consumer.
    fn reap(&mut self, code: u32) {
        if !self.killed && !self.closed {
            self.code = Some(code);
        }
        self.closed = true;
    }

    /// A deliberate stop: it is never a crash to restart, and any code captured
    /// before the kill is discarded.
    fn kill(&mut self) {
        self.killed = true;
        self.code = None;
        self.closed = true;
    }

    /// The captured code, or `None` while running / after a deliberate stop /
    /// once drained.
    fn get(&self) -> Option<u32> {
        self.code
    }

    /// Read and clear the captured code (drains: a second read returns `None`).
    fn take(&mut self) -> Option<u32> {
        self.code.take()
    }
}

/// Hosts a child process running inside a pseudo-terminal.
///
/// The child's output is parsed by a full [`alacritty_terminal`] emulator on a
/// dedicated reader thread (chosen over a minimal parser because the desktop must
/// faithfully render demanding TUIs such as `btop`). [`snapshot`](Self::snapshot)
/// converts the current emulator grid into a Tuiui [`CellBuffer`].
pub struct AppInstance {
    term: Arc<Mutex<Term<PtyResponder>>>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: PtyWriter,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    /// Kitty-graphics state captured from the child's output by the reader thread.
    graphics: Arc<Mutex<crate::kittygfx::GraphicsState>>,
    /// Bell rings + OSC-52 clipboard stores captured by the emulator's events.
    bells: Arc<std::sync::atomic::AtomicU32>,
    clip: Arc<Mutex<Option<String>>>,
    shared: Arc<SharedEvents>,
    changes: ChangeStamp,
    cols: u16,
    rows: u16,
    /// Wall-clock instant the child was spawned. Used by the activity monitor to
    /// show how long each app has been running.
    spawned_at: Instant,
    /// The child's exit code, captured exactly once at the first reap by
    /// [`ExitCodeOnce`] (a deliberate stop or a drained code is never captured
    /// again; see [`kill`](Self::kill) and [`take_exit_code`](Self::take_exit_code)).
    exit: ExitCodeOnce,
    /// How often [`snapshot`](Self::snapshot) copied the screen.
    #[cfg(test)]
    copies: std::sync::atomic::AtomicU64,
}

impl AppInstance {
    /// Spawn `cmd` with `args` inside a PTY of size `cols × rows`.
    ///
    /// Returns `Err` if the PTY or the child process could not be created.
    pub fn spawn(
        cmd: &str,
        args: &[String],
        cols: i32,
        rows: i32,
        cwd: Option<&std::path::Path>,
        env: Option<Vec<(String, String)>>,
        tmux: Option<String>,
    ) -> std::io::Result<AppInstance> {
        AppInstance::spawn_waking(cmd, args, cols, rows, cwd, env, tmux, Wakers::default())
    }

    /// Like [`spawn`](Self::spawn); every change to the app also wakes `wakers`.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_waking(
        cmd: &str,
        args: &[String],
        cols: i32,
        rows: i32,
        cwd: Option<&std::path::Path>,
        env: Option<Vec<(String, String)>>,
        _tmux: Option<String>,
        wakers: Wakers,
    ) -> std::io::Result<AppInstance> {
        let (cols, rows) = (cols.max(1) as u16, rows.max(1) as u16);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        // Resolve a bare command name to an absolute path ourselves. portable-pty's
        // own PATH search is unreliable here (a binary on $PATH still failed to
        // launch by bare name), so we hand it the resolved path.
        let program = resolve_program(cmd);
        let mut builder = CommandBuilder::new(&program);
        for a in args {
            builder.arg(a);
        }
        // Inherit the parent environment so apps on the user's PATH (e.g.
        // Homebrew binaries in /opt/homebrew/bin) launch and get HOME/LANG.
        for (key, val) in std::env::vars() {
            builder.env(key, val);
        }
        // Apply spawn-time env vars, but ignore TERM, COLORTERM, TMUX, TMUX_PANE
        // as they are managed by tuiui itself and must not leak into apps.
        if let Some(env_vars) = env {
            for (key, val) in env_vars {
                match key.as_str() {
                    "TERM" | "COLORTERM" | "TMUX" | "TMUX_PANE" => {},
                    _ => builder.env(&key, &val),
                }
            }
        }
        // Pin TERM/COLORTERM to what the embedded emulator implements, letting
        // apps emit 24-bit color (captured here, re-emitted per the real terminal).
        // TERM stays `xterm-256color` (universally present in terminfo) — using
        // `xterm-kitty` would break ncurses apps on hosts lacking that entry. Kitty
        // graphics support is instead advertised at runtime: the reader thread's tap
        // answers the graphics query (`a=q`) with OK, which graphics-capable apps
        // (yazi, timg) probe for and treat as the authoritative capability signal.
        builder.env("TERM", "xterm-256color");
        // The client's missing-terminfo fallback marker must not leak into
        // apps: a nested `tuiui` would otherwise detect the outer terminal.
        builder.env_remove("TUIUI_ORIG_TERM");
        // The tmux that tuiui itself was started from must not leak into an
        // app: a tool in the app would talk to that session, and some refuse
        // to run. Respawn builds the new child here too.
        builder.env_remove("TMUX");
        builder.env_remove("TMUX_PANE");
        builder.env("COLORTERM", "truecolor");
        // Start in the requested working directory, else the user's home.
        match cwd {
            Some(d) => builder.cwd(d),
            None => {
                if let Some(home) = dirs::home_dir() {
                    builder.cwd(home);
                }
            }
        }

        let child = pair
            .slave
            .spawn_command(builder)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let writer = PtyWriter::new(
            pair.master
                .take_writer()
                .map_err(|e| std::io::Error::other(e.to_string()))?,
        );

        // The emulator's reply events (DSR/DA responses) are written back to the
        // child over the same PTY writer.
        let bells = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let clip: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let shared = Arc::new(SharedEvents::default());
        let term = Arc::new(Mutex::new(Term::new(
            Config::default(),
            &TermSize::new(cols as usize, rows as usize),
            PtyResponder { writer: writer.clone(), bells: bells.clone(), clip: clip.clone(), shared: shared.clone() },
        )));

        // Captured Kitty-graphics state, shared with the reader thread.
        let graphics = Arc::new(Mutex::new(crate::kittygfx::GraphicsState::new()));

        // Reader thread: pump PTY bytes through a graphics tap, then the emulator.
        // The tap pulls Kitty-graphics APC sequences out of the stream (so the
        // emulator never sees them) and records image transmissions/placements at
        // the cursor. The `Processor` and `GraphicsTap` persist across reads so
        // partial escape/APC sequences are handled.
        let tclone = term.clone();
        let gclone = graphics.clone();
        let wclone = writer.clone();
        let changes = ChangeStamp::new(wakers);
        let changed = changes.clone();
        if let Some(pid) = child.process_id() {
            wake_at_exit(pid, changes.wakers.clone());
        }
        std::thread::spawn(move || {
            let mut parser = Processor::<StdSyncHandler>::new();
            let mut tap = crate::kittygfx::GraphicsTap::new();
            let mut buf = [0u8; 8192];
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let split = tap.feed(&buf[..n]);
                if let Ok(mut t) = tclone.lock() {
                    parser.advance(&mut *t, &split.passthrough);
                    if !split.commands.is_empty() {
                        let (col, row) = cursor_cell(&t);
                        if let Ok(mut g) = gclone.lock() {
                            for cmd in &split.commands {
                                g.apply(cmd, col, row);
                            }
                            // Answer any `a=q` support queries on the PTY so apps
                            // proceed to actually transmit graphics.
                            if !g.queries.is_empty() {
                                for q in g.queries.drain(..) {
                                    wclone.push(q);
                                }
                            }
                        }
                    }
                }
                // Covers all that output can change: the screen, cursor, modes
                // and images, and the title, bell and clipboard events.
                changed.mark_output(n);
            }
        });

        Ok(AppInstance { term, master: pair.master, writer, child, graphics, bells, clip, shared, changes, cols, rows, spawned_at: Instant::now(), exit: ExitCodeOnce::default(), #[cfg(test)] copies: Default::default() })
    }

    /// A number that is another one after every change to what a frame shows.
    /// Read it before [`snapshot`](Self::snapshot) and the other values.
    pub fn change_stamp(&self) -> u64 {
        self.changes.get()
    }

    /// Bell rings since the last call (drained).
    pub fn take_bells(&self) -> u32 {
        self.bells.swap(0, std::sync::atomic::Ordering::Relaxed)
    }

    /// The app's latest OSC-52 clipboard store, if any (drained).
    pub fn take_clipboard(&self) -> Option<String> {
        self.clip.lock().ok().and_then(|mut c| c.take())
    }

    /// Total bell rings since spawn (never drained; see [`SharedEvents`]).
    pub fn bell_total(&self) -> u64 {
        self.shared.bell_total.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The latest OSC-52 store and its sequence number (0 = none yet). Not
    /// drained: callers compare the sequence against what they last forwarded.
    pub fn clipboard_latest(&self) -> (u64, Option<String>) {
        self.shared.clip.lock().map(|c| c.clone()).unwrap_or((0, None))
    }

    /// The app's current OSC 0/2 window title, if it set one.
    pub fn title(&self) -> Option<String> {
        self.shared.title.lock().ok().and_then(|t| t.clone())
    }

    /// The emulator cursor `(col, row)` on the live screen, or `None` while
    /// the app hides it (DECTCEM off) or the view is scrolled back.
    pub fn cursor(&self) -> Option<(u16, u16)> {
        use alacritty_terminal::term::TermMode;
        let t = self.term.lock().ok()?;
        if !t.mode().contains(TermMode::SHOW_CURSOR) || t.grid().display_offset() != 0 {
            return None;
        }
        Some(cursor_cell(&t))
    }

    /// Convert the current emulator grid into a Tuiui [`CellBuffer`].
    pub fn snapshot(&self) -> CellBuffer {
        #[cfg(test)]
        self.copies.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let t = self.term.lock().unwrap();
        let grid = t.grid();
        // `Line(0)` is the top of the LIVE screen; history is at negative
        // lines. Shift by the display offset so a wheel scroll is visible.
        let offset = grid.display_offset() as i32;
        let mut buf = CellBuffer::new(self.cols as i32, self.rows as i32);
        for y in 0..self.rows as i32 {
            for x in 0..self.cols as usize {
                let cell = &grid[Line(y - offset)][Column(x)];
                let ch = if cell.c == '\0' { ' ' } else { cell.c };
                let flags = cell.flags;
                buf.set(
                    x as i32,
                    y,
                    Cell {
                        ch,
                        fg: resolve_color(cell.fg, DEFAULT_FG),
                        bg: resolve_color(cell.bg, DEFAULT_BG),
                        attrs: CellAttrs {
                            bold: flags.contains(Flags::BOLD),
                            dim: flags.contains(Flags::DIM),
                            italic: flags.contains(Flags::ITALIC),
                            underline: flags.contains(Flags::UNDERLINE),
                            blink: false,
                            reverse: flags.contains(Flags::INVERSE),
                            hidden: flags.contains(Flags::HIDDEN),
                            strike: flags.contains(Flags::STRIKEOUT),
                        },
                    },
                );
                // tsk-cwqmjh item 2: mark the wide-char spacer cells (the second
                // column of a wide char, which the app never wrote) so a reader
                // skips them instead of reading them as spaces. The same flag
                // pair `read_text` skips; a real char cell never carries it.
                if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    buf.mark_spacer(x as i32, y);
                }
            }
        }
        buf
    }

    #[cfg(test)]
    pub(crate) fn copies(&self) -> u64 {
        self.copies.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Plain text of lines `from..from+count`, numbered from the oldest
    /// retained scrollback line (0) through the last screen row, plus the
    /// total line count. Independent of the display offset. Trailing spaces
    /// are trimmed and wide-char spacer cells skipped. `from` past the end
    /// yields no lines (never an error).
    pub fn read_text(&self, from: u32, count: u32) -> (Vec<String>, u32) {
        use alacritty_terminal::grid::Dimensions;
        let t = self.term.lock().unwrap();
        let grid = t.grid();
        let total = grid.total_lines();
        let top = grid.topmost_line().0;
        let end = (from as usize).saturating_add(count as usize).min(total);
        let mut lines = Vec::new();
        for n in (from as usize)..end {
            let line = &grid[Line(top + n as i32)];
            let mut s = String::new();
            for x in 0..grid.columns() {
                let cell = &line[Column(x)];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                // A tab leaves '\t' in its first cell and blanks after it:
                // write a space so the text keeps the screen's columns.
                s.push(if cell.c == '\0' || cell.c == '\t' { ' ' } else { cell.c });
            }
            s.truncate(s.trim_end_matches(' ').len());
            lines.push(s);
        }
        (lines, total as u32)
    }

    /// Cell rows with runs of identical attributes and wrapping info, reply to
    /// `HostReq::ReadCells`.
    pub fn read_cells(&self, from: u32, count: u32) -> (Vec<crate::apphost::proto::CellRow>, u32, u32) {
        use alacritty_terminal::grid::Dimensions;
        let t = self.term.lock().unwrap();
        let grid = t.grid();
        let total = grid.total_lines();
        let top = grid.topmost_line().0;
        let screen_top = top.max(0) as u32;
        let end = (from as usize).saturating_add(count as usize).min(total);
        let mut rows = Vec::new();
        for n in (from as usize)..end {
            let line = &grid[Line(top + n as i32)];
            let mut runs: Vec<crate::apphost::proto::CellRun> = Vec::new();
            let mut cur_text = String::new();
            let mut cur_fg: Option<crate::apphost::proto::CellColor> = None;
            let mut cur_bg: Option<crate::apphost::proto::CellColor> = None;
            let mut cur_attrs: Option<CellAttrs> = None;
            for x in 0..grid.columns() {
                let cell = &line[Column(x)];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                let ch = if cell.c == '\0' { ' ' } else { cell.c };
                let fg = cell_color(cell.fg);
                let bg = cell_color(cell.bg);
                let attrs = CellAttrs {
                    bold: cell.flags.contains(Flags::BOLD),
                    dim: cell.flags.contains(Flags::DIM),
                    italic: cell.flags.contains(Flags::ITALIC),
                    underline: cell.flags.contains(Flags::UNDERLINE),
                    blink: false,
                    reverse: cell.flags.contains(Flags::INVERSE),
                    hidden: cell.flags.contains(Flags::HIDDEN),
                    strike: cell.flags.contains(Flags::STRIKEOUT),
                };
                if cur_text.is_empty() {
                    cur_text.push(ch);
                    cur_fg = Some(fg.clone());
                    cur_bg = Some(bg.clone());
                    cur_attrs = Some(attrs);
                } else if cur_fg.as_ref() == Some(&fg) && cur_bg.as_ref() == Some(&bg) && Some(attrs) == cur_attrs {
                    cur_text.push(ch);
                } else {
                    let text = std::mem::take(&mut cur_text);
                    let trimmed_end = text.trim_end_matches(' ').len();
                    if trimmed_end > 0 {
                        runs.push(crate::apphost::proto::CellRun {
                            text: text[..trimmed_end].to_string(),
                            fg: cur_fg.take().unwrap(),
                            bg: cur_bg.take().unwrap(),
                            attrs: cur_attrs.take().unwrap(),
                            wrapped: false,
                        });
                    }
                    cur_text.push(ch);
                    cur_fg = Some(fg);
                    cur_bg = Some(bg);
                    cur_attrs = Some(attrs);
                }
            }
            if !cur_text.is_empty() {
                let trimmed_end = cur_text.trim_end_matches(' ').len();
                if trimmed_end > 0 {
                    runs.push(crate::apphost::proto::CellRun {
                        text: cur_text[..trimmed_end].to_string(),
                        fg: cur_fg.take().unwrap(),
                        bg: cur_bg.take().unwrap(),
                        attrs: cur_attrs.take().unwrap(),
                        wrapped: false,
                    });
                }
            }
            // Plain text of the line (wide-char spacers skipped, tabs as spaces).
            let mut text = String::new();
            for x in 0..grid.columns() {
                let cell = &line[Column(x)];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                text.push(if cell.c == '\0' || cell.c == '\t' { ' ' } else { cell.c });
            }
            text.truncate(text.trim_end_matches(' ').len());
            // A line is wrapped when the terminal continued it on the next row.
            let wrapped = grid.columns() > 0
                && line[Column(grid.columns() - 1)].flags.contains(Flags::WRAPLINE);
            rows.push(crate::apphost::proto::CellRow {
                text,
                runs,
                wrapped,
            });
        }
        (rows, total as u32, screen_top)
    }

    /// Resize both the PTY (sends `SIGWINCH`) and the emulator grid.
    pub fn resize(&mut self, cols: i32, rows: i32) {
        self.cols = cols.max(1) as u16;
        self.rows = rows.max(1) as u16;
        let _ = self.master.resize(PtySize {
            rows: self.rows,
            cols: self.cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        if let Ok(mut t) = self.term.lock() {
            t.resize(TermSize::new(self.cols as usize, self.rows as usize));
        }
        self.changes.mark();
    }

    /// Forward raw input bytes to the child. Any keystroke snaps the view back
    /// to the live bottom of the buffer (like a real terminal), so typing while
    /// scrolled back doesn't leave you reading stale output. False when the
    /// input was dropped because the app is not reading and its queue is full.
    pub fn write_input(&mut self, bytes: &[u8]) -> bool {
        if !bytes.is_empty() {
            if let Ok(mut t) = self.term.lock() {
                if t.grid().display_offset() != 0 {
                    t.scroll_display(alacritty_terminal::grid::Scroll::Bottom);
                    self.changes.mark();
                }
            }
        }
        self.writer.push(bytes.to_vec())
    }

    /// Scroll the scrollback view by `lines` (positive = back into history).
    /// The next [`snapshot`](Self::snapshot) reflects it automatically, since
    /// the grid index honours the display offset. Returns the resulting offset
    /// (0 = pinned to the live bottom) so callers can show a scrollbar.
    ///
    /// On the alternate screen there is no scrollback, so (like xterm/kitty's
    /// alternate-scroll mode, DECSET 1007, on by default) the wheel reaches an
    /// app that did not ask for mouse reporting as cursor Up/Down keys instead.
    pub fn scroll(&mut self, lines: i32) -> usize {
        let keys = match self.term.lock() {
            Ok(mut t) => match alt_scroll_keys(*t.mode(), lines) {
                Some(keys) => keys,
                None => {
                    t.scroll_display(alacritty_terminal::grid::Scroll::Delta(lines));
                    self.changes.mark();
                    return t.grid().display_offset();
                }
            },
            Err(_) => return 0,
        };
        self.writer.push(keys);
        0
    }

    /// Current scrollback position and total history depth, for the scrollbar:
    /// `(display_offset, history_size)`. Offset 0 means pinned to the bottom.
    pub fn scroll_state(&self) -> (usize, usize) {
        use alacritty_terminal::grid::Dimensions;
        match self.term.lock() {
            Ok(t) => {
                let g = t.grid();
                // history = total buffered lines − the visible screen.
                let history = g.total_lines().saturating_sub(g.screen_lines());
                (g.display_offset(), history)
            }
            Err(_) => (0, 0),
        }
    }

    /// The app enabled bracketed paste (DECSET 2004).
    pub fn bracketed_paste(&self) -> bool {
        use alacritty_terminal::term::TermMode;
        self.term.lock().unwrap().mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// The app's current terminal mouse mode (what it asked the terminal for).
    pub fn mouse_mode(&self) -> crate::mouse::AppMouse {
        use alacritty_terminal::term::TermMode;
        let guard = self.term.lock().unwrap();
        let mode = guard.mode();
        crate::mouse::AppMouse {
            report_click: mode.contains(TermMode::MOUSE_REPORT_CLICK),
            report_drag: mode.contains(TermMode::MOUSE_DRAG),
            report_motion: mode.contains(TermMode::MOUSE_MOTION),
            sgr: mode.contains(TermMode::SGR_MOUSE),
            utf8: mode.contains(TermMode::UTF8_MOUSE),
            alternate_scroll: mode.contains(TermMode::ALTERNATE_SCROLL),
            alt_screen: mode.contains(TermMode::ALT_SCREEN),
        }
    }

    /// Kill the child process. Marks the instance so a later reap knows the exit
    /// was deliberate and reports no code (a stopped app is never a crash to
    /// restart), even if the child was already dead at this moment: any code
    /// captured before the kill is cleared.
    pub fn kill(&mut self) {
        self.exit.kill();
        let _ = self.child.kill();
    }

    /// Whether the child process is still running. This is the single reap
    /// point: the first call that sees the child dead captures its exit code
    /// exactly once (via [`ExitCodeOnce`]); a later reap never recaptures a
    /// code, even after a consumer drained it with
    /// [`take_exit_code`](Self::take_exit_code). A deliberate
    /// [`kill`](Self::kill) captures no code. `None` while running.
    pub fn is_alive(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                self.exit.reap(status.exit_code());
                false
            }
            // Already reaped by an earlier `is_alive` (or never existed): dead,
            // and any code was captured on that first reap.
            Err(_) => false,
        }
    }

    /// The child's exit code, captured once when it is first seen dead (by
    /// [`is_alive`](Self::is_alive), the reap point). `None` while the child
    /// runs, when [`kill`](Self::kill) was called (a deliberate stop reports no
    /// code), or when the code could not be read. A child that dies on a signal
    /// reads as non-zero.
    pub fn exit_code(&self) -> Option<u32> {
        self.exit.get()
    }

    /// Read and clear the captured exit code. Drains, so a second read returns
    /// `None`: the code is reported to exactly one consumer.
    pub fn take_exit_code(&mut self) -> Option<u32> {
        self.exit.take()
    }

    /// The child process's OS pid, if available. `None` when the platform can't
    /// report one (or the child has already been reaped).
    pub fn process_id(&self) -> Option<u32> {
        self.child.process_id()
    }

    /// The PTY/emulator size in cells, `(cols, rows)`.
    pub fn dims(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// The wall-clock instant this instance was spawned.
    pub fn spawned_at(&self) -> Instant {
        self.spawned_at
    }

    /// Put an image and its placement in, as the app's output would.
    pub fn inject_test_image(&self, id: u32, png: &[u8], at: crate::kittygfx::Placement) {
        let mut g = self.graphics();
        g.insert_image_for_test(id, png.to_vec());
        g.push_placement_for_test(at);
        drop(g);
        self.changes.mark();
    }

    /// Lock and return this app's captured Kitty-graphics state (placements +
    /// decoded images), for the session to turn into image placements. To read
    /// only: a change made here would not reach a frame by itself.
    pub fn graphics(&self) -> std::sync::MutexGuard<'_, crate::kittygfx::GraphicsState> {
        self.graphics.lock().unwrap()
    }
}

/// The current cursor cell `(col, row)` of the embedded emulator — where a
/// Kitty `a=T` transmit-and-display places its image.
fn cursor_cell(term: &Term<PtyResponder>) -> (u16, u16) {
    let p = term.grid().cursor.point;
    (p.column.0 as u16, p.line.0.max(0) as u16)
}

/// Resolve a bare command name (no `/`) to an absolute path by searching
/// [`crate::system::exec_search_dirs`] (`$PATH`, then `~/.local/bin`).
/// Returns the input unchanged if it's already a path or can't be found (so the
/// error surfaces from the spawn rather than here).
fn resolve_program(cmd: &str) -> String {
    if cmd.contains('/') {
        return cmd.to_string();
    }
    use std::os::unix::fs::PermissionsExt;
    for dir in crate::system::exec_search_dirs() {
        let candidate = dir.join(cmd);
        if let Ok(meta) = std::fs::metadata(&candidate) {
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    cmd.to_string()
}

/// Resolve an alacritty cell color into our [`Rgba`].
fn resolve_color(c: AColor, default: Rgba) -> Rgba {
    match c {
        AColor::Spec(rgb) => Rgba::rgb(rgb.r, rgb.g, rgb.b),
        AColor::Indexed(i) => idx_to_rgb(i),
        AColor::Named(n) => named_to_rgb(n, default),
    }
}

/// Resolve an alacritty cell color into the protocol's color value (as the app set it).
fn cell_color(c: AColor) -> crate::apphost::proto::CellColor {
    use crate::apphost::proto::CellColor;
    match c {
        AColor::Spec(rgb) => CellColor::Rgb { r: rgb.r, g: rgb.g, b: rgb.b },
        AColor::Indexed(i) => CellColor::Indexed(i),
        AColor::Named(n) => {
            use NamedColor::*;
            match n {
                Foreground | Background => CellColor::Default,
                Black => CellColor::Indexed(0),
                Red => CellColor::Indexed(1),
                Green => CellColor::Indexed(2),
                Yellow => CellColor::Indexed(3),
                Blue => CellColor::Indexed(4),
                Magenta => CellColor::Indexed(5),
                Cyan => CellColor::Indexed(6),
                White => CellColor::Indexed(7),
                BrightBlack => CellColor::Indexed(8),
                BrightRed => CellColor::Indexed(9),
                BrightGreen => CellColor::Indexed(10),
                BrightYellow => CellColor::Indexed(11),
                BrightBlue => CellColor::Indexed(12),
                BrightMagenta => CellColor::Indexed(13),
                BrightCyan => CellColor::Indexed(14),
                BrightWhite => CellColor::Indexed(15),
                _ => CellColor::Default,
            }
        }
    }
}

/// Map a named terminal color to RGB; `default` covers the terminal's own
/// default fg/bg and any names we don't special-case (cursor, dim variants).
fn named_to_rgb(n: NamedColor, default: Rgba) -> Rgba {
    use NamedColor::*;
    match n {
        Foreground => DEFAULT_FG,
        Background => DEFAULT_BG,
        Black => idx_to_rgb(0),
        Red => idx_to_rgb(1),
        Green => idx_to_rgb(2),
        Yellow => idx_to_rgb(3),
        Blue => idx_to_rgb(4),
        Magenta => idx_to_rgb(5),
        Cyan => idx_to_rgb(6),
        White => idx_to_rgb(7),
        BrightBlack => idx_to_rgb(8),
        BrightRed => idx_to_rgb(9),
        BrightGreen => idx_to_rgb(10),
        BrightYellow => idx_to_rgb(11),
        BrightBlue => idx_to_rgb(12),
        BrightMagenta => idx_to_rgb(13),
        BrightCyan => idx_to_rgb(14),
        BrightWhite => idx_to_rgb(15),
        _ => default,
    }
}

/// Convert an xterm 256-color index to RGB (16 base + 6×6×6 cube + grayscale ramp).
fn idx_to_rgb(i: u8) -> Rgba {
    const BASE: [(u8, u8, u8); 16] = [
        (0, 0, 0), (205, 49, 49), (13, 188, 121), (229, 229, 16),
        (36, 114, 200), (188, 63, 188), (17, 168, 205), (229, 229, 229),
        (102, 102, 102), (241, 76, 76), (35, 209, 139), (245, 245, 67),
        (59, 142, 234), (214, 112, 214), (41, 184, 219), (255, 255, 255),
    ];
    if (i as usize) < 16 {
        let (r, g, b) = BASE[i as usize];
        return Rgba::rgb(r, g, b);
    }
    if i >= 232 {
        let v = 8 + (i - 232) * 10;
        return Rgba::rgb(v, v, v);
    }
    let i = i - 16;
    let (r, g, b) = (i / 36, (i % 36) / 6, i % 6);
    let s = |n: u8| if n == 0 { 0 } else { 55 + n * 40 };
    Rgba::rgb(s(r), s(g), s(b))
}

/// The bytes a wheel scroll of `lines` (positive = up) should type into an
/// app in terminal `mode`, or `None` when it should scroll the scrollback
/// instead: only on the alternate screen, with alternate-scroll on and no
/// mouse reporting (a mouse app gets real wheel events via passthrough).
/// Cursor keys follow DECCKM (`ESC O A` in application mode, else `ESC [ A`).
pub fn alt_scroll_keys(mode: alacritty_terminal::term::TermMode, lines: i32) -> Option<Vec<u8>> {
    use alacritty_terminal::term::TermMode;
    if lines == 0
        || !mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
        || mode.intersects(TermMode::MOUSE_MODE)
    {
        return None;
    }
    let prefix: &[u8] = if mode.contains(TermMode::APP_CURSOR) { b"\x1bO" } else { b"\x1b[" };
    let dir = if lines > 0 { b'A' } else { b'B' };
    let n = lines.unsigned_abs().min(100) as usize;
    let mut out = Vec::with_capacity(n * 3);
    for _ in 0..n {
        out.extend_from_slice(prefix);
        out.push(dir);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::term::TermMode;

    #[test]
    fn alt_scroll_keys_only_on_alt_screen_without_mouse() {
        let alt = TermMode::default() | TermMode::ALT_SCREEN;
        assert_eq!(alt_scroll_keys(alt, 2).unwrap(), b"\x1b[A\x1b[A".to_vec());
        assert_eq!(alt_scroll_keys(alt, -1).unwrap(), b"\x1b[B".to_vec());
        assert_eq!(alt_scroll_keys(alt | TermMode::APP_CURSOR, 1).unwrap(), b"\x1bOA".to_vec());
        assert_eq!(alt_scroll_keys(alt, 0), None);
        assert_eq!(alt_scroll_keys(TermMode::default(), 3), None, "primary screen scrolls history");
        assert_eq!(alt_scroll_keys(alt | TermMode::MOUSE_REPORT_CLICK, 3), None, "mouse apps get wheel events");
        assert_eq!(alt_scroll_keys(alt - TermMode::ALTERNATE_SCROLL, 3), None, "DECRST 1007 opts out");
    }
    use super::*;
    use alacritty_terminal::vte::ansi::Processor;

    /// A PTY that takes 7 bytes per permit and blocks without one, until the
    /// permits are closed; then it takes everything.
    struct SlowPty {
        permits: std::sync::mpsc::Receiver<()>,
        got: Arc<Mutex<Vec<u8>>>,
    }
    impl Write for SlowPty {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let n = if self.permits.recv().is_ok() { buf.len().min(7) } else { buf.len() };
            self.got.lock().unwrap().extend_from_slice(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn slow_writer() -> (PtyWriter, std::sync::mpsc::Sender<()>, Arc<Mutex<Vec<u8>>>) {
        let (permit, permits) = std::sync::mpsc::channel();
        let got = Arc::new(Mutex::new(Vec::new()));
        (PtyWriter::new(Box::new(SlowPty { permits, got: got.clone() })), permit, got)
    }

    fn wait_until_written(w: &PtyWriter) {
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while w.pending.load(std::sync::atomic::Ordering::Relaxed) > 0 {
            assert!(Instant::now() < deadline, "the queue never drained");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_slow_app_gets_every_byte_in_order() {
        let (w, permit, got) = slow_writer();
        let paste: Vec<u8> = (0..crate::paste::MAX_PASTE_BYTES).map(|i| (i % 251) as u8).collect();
        w.push(paste.clone());
        w.push(b"after".to_vec());
        for _ in 0..10 {
            permit.send(()).unwrap();
        }
        drop(permit);
        wait_until_written(&w);
        let got = got.lock().unwrap();
        assert_eq!(got.len(), paste.len() + 5);
        assert!(got.starts_with(&paste) && got.ends_with(b"after"));
    }

    #[test]
    fn an_enter_queued_behind_a_text_does_not_follow_it_at_once() {
        type Writes = Arc<Mutex<Vec<(Vec<u8>, Instant)>>>;
        struct Timed(Writes);
        impl Write for Timed {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().push((buf.to_vec(), Instant::now()));
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let got = Arc::new(Mutex::new(Vec::new()));
        let w = PtyWriter::new(Box::new(Timed(got.clone())));
        w.push(b"a long prompt".to_vec());
        w.push(b"\r".to_vec());
        wait_until_written(&w);
        let got = got.lock().unwrap();
        assert_eq!(got[1].0, b"\r");
        assert!(got[1].1 - got[0].1 >= ENTER_GAP);
    }

    #[test]
    fn input_over_the_bound_is_dropped_whole_and_later_input_still_arrives() {
        let (w, permit, got) = slow_writer();
        w.push(vec![b'a'; MAX_PENDING_INPUT - 10]);
        w.push(vec![b'b'; 11]);
        w.push(vec![b'c'; 10]);
        w.push(b"d".to_vec());
        drop(permit);
        wait_until_written(&w);
        w.push(b"e".to_vec());
        wait_until_written(&w);
        let got = got.lock().unwrap();
        let count = |b: u8| got.iter().filter(|x| **x == b).count();
        assert_eq!(b"abcde".map(count), [MAX_PENDING_INPUT - 10, 0, 10, 0, 1]);
    }

    #[test]
    fn the_writer_closes_the_pty_when_the_last_clone_is_dropped() {
        let (w, permit, _got) = slow_writer();
        let other = w.clone();
        drop(w);
        permit.send(()).expect("still open while a clone lives");
        drop(other);
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while permit.send(()).is_ok() {
            assert!(Instant::now() < deadline, "the writer thread never ended");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Records the emulator's write-back replies.
    #[derive(Clone)]
    struct Rec(Arc<Mutex<Vec<String>>>);
    impl EventListener for Rec {
        fn send_event(&self, e: Event) {
            if let Event::PtyWrite(s) = e {
                self.0.lock().unwrap().push(s);
            }
        }
    }

    #[test]
    fn read_text_writes_a_tab_as_spaces_only() {
        // alacritty keeps a '\t' in the tab's first cell and blanks after it;
        // emitting both would double the gap. Text must match the columns.
        let app = AppInstance::spawn("sh", &["-c".into(), "printf 'a\\tb'; sleep 5".into()], 20, 3, None, None, None).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let line = loop {
            let (lines, _) = app.read_text(0, 50);
            if let Some(l) = lines.into_iter().find(|l| l.ends_with('b')) {
                break l;
            }
            assert!(std::time::Instant::now() < deadline, "no output");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(!line.contains('\t'), "tab char leaked: {line:?}");
        assert_eq!(line, "a       b");
    }

    #[test]
    fn resolves_bare_command_to_absolute_path() {
        // `sh` is always on $PATH at an absolute location.
        let p = resolve_program("sh");
        assert!(p.contains('/'), "expected an absolute path, got {p}");
        assert!(std::path::Path::new(&p).is_file());
        // A path is returned unchanged.
        assert_eq!(resolve_program("/bin/sh"), "/bin/sh");
    }

    // Apps like tetris move the cursor to 999;999 and send ESC[6n to learn the
    // terminal size from the cursor-position report. The emulator must answer.
    #[test]
    fn emulator_answers_cursor_position_query() {
        let rec = Rec(Arc::new(Mutex::new(Vec::new())));
        let mut term = Term::new(Config::default(), &TermSize::new(80, 24), rec.clone());
        let mut parser = Processor::<StdSyncHandler>::new();
        parser.advance(&mut term, b"\x1b[999;999H\x1b[6n");
        let out = rec.0.lock().unwrap();
        assert!(
            out.iter().any(|s| s.starts_with("\x1b[") && s.ends_with('R')),
            "expected a cursor-position report, got {:?}",
            *out
        );
    }

    /// tsk-cednkh round-2 item 9: the exit code is captured exactly once, at
    /// the first reap. A code that was drained by `take_exit_code` is never
    /// captured again, even if the backend yields the wait status more than
    /// once, so a code is reported to exactly one consumer.
    #[test]
    fn exit_code_capture_is_one_shot_not_recaptured_after_drain() {
        let mut exit = ExitCodeOnce::default();
        exit.reap(3);
        assert_eq!(exit.get(), Some(3), "the first reap captures the code");
        assert_eq!(exit.take(), Some(3), "the consumer drains it");
        exit.reap(3);
        assert_eq!(exit.get(), None, "a drained code is not captured again");
        assert_eq!(exit.take(), None, "and stays drained");
        let mut killed = ExitCodeOnce::default();
        killed.kill();
        killed.reap(3);
        assert_eq!(killed.get(), None, "a deliberate stop reports no code");
        let live = ExitCodeOnce::default();
        assert_eq!(live.get(), None, "no code while the child runs");
    }

    /// The real path still works: a child that exits on its own has its code
    /// captured once at the first reap, drained, and not recaptured.
    #[test]
    fn app_instance_exit_code_is_captured_once_and_drained() {
        let mut app = AppInstance::spawn("sh", &["-c".into(), "exit 3".into()], 20, 3, None, None, None).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.is_alive() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!app.is_alive(), "the child exited");
        assert_eq!(app.exit_code(), Some(3), "captured at the first reap");
        assert_eq!(app.take_exit_code(), Some(3), "drained once");
        assert!(!app.is_alive(), "still dead");
        assert_eq!(app.exit_code(), None, "a drained code is not recaptured");
    }
}

