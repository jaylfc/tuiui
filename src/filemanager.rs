//! The native file-manager widget: directory state, selection, navigation,
//! overlays, and operation dispatch. All disk access goes through `FsOps`.

use crate::fileops::{Entry, FsOps, StdFs};
use crate::geometry::Point;
use crate::openwith::{resolve, OpenAction};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Icon,
    List,
    Columns,
}

/// What the widget asks the session to do (the session owns windows/PTYs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileManagerAction {
    /// Open the builtin image viewer for this path.
    OpenImage(PathBuf),
    /// Launch a TUI app with these args (the file path already appended).
    RunApp { command: String, args: Vec<String> },
}

/// Modal overlays drawn on top of the listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overlay {
    NewFolder { name: String },
    Rename { idx: usize, name: String },
    ConfirmDelete { count: usize },
    /// Context menu for entry `idx`, anchored at content-local point `at`
    /// (the click point for a right-click, or the entry's tile/row for the
    /// keyboard shortcut); `sel` is the highlighted row.
    Context { idx: usize, at: Point, sel: usize },
    OpenWith { idx: usize, sel: usize },
    Error { message: String },
    GetInfo { idx: usize },
}

#[derive(Clone, Debug)]
struct Clipboard {
    paths: Vec<PathBuf>,
    cut: bool,
}

/// Per-folder state for one open tab.
struct Tab {
    cwd: PathBuf,
    entries: Vec<Entry>,
    cursor: usize,
    selection: BTreeSet<usize>,
    view: ViewMode,
    show_hidden: bool,
    history: Vec<PathBuf>,
    hpos: usize,
    scroll: i32,
    /// Entry index → loaded thumbnail ImageId (filled by the session).
    thumbs: std::collections::HashMap<usize, u64>,
    /// Whether the right-hand preview pane is open.
    preview: bool,
}

impl Tab {
    fn new(cwd: PathBuf) -> Tab {
        Tab {
            cwd: cwd.clone(),
            entries: Vec::new(),
            cursor: 0,
            selection: BTreeSet::new(),
            view: ViewMode::Icon,
            show_hidden: false,
            history: vec![cwd],
            hpos: 0,
            scroll: 0,
            thumbs: std::collections::HashMap::new(),
            preview: false,
        }
    }
}

/// The file manager. Generic over the filesystem backend for testability.
/// Per-folder state lives on the active `Tab`; widget-global state stays here.
pub struct FileManager<F: FsOps = StdFs> {
    fs: F,
    tabs: Vec<Tab>,
    active: usize,
    clipboard: Option<Clipboard>,
    overlay: Option<Overlay>,
    handlers: BTreeMap<String, String>,
    status: String,
    action: Option<FileManagerAction>,
    /// Tiles per row in the last Icon render; navigation uses it. Updated by render.
    cols_per_row: std::cell::Cell<i32>,
}

impl FileManager<StdFs> {
    /// Open a file manager rooted at `cwd` with the given `[default_apps]` map.
    pub fn new(cwd: PathBuf, handlers: BTreeMap<String, String>) -> Self {
        Self::with_fs(StdFs, cwd, handlers)
    }
}

/// The boxed backend the session uses, so one window type can browse either the
/// local disk or a saved remote system (see [`crate::fileops::SshFs`]).
pub type DynFs = Box<dyn FsOps + Send>;
pub type DynFileManager = FileManager<DynFs>;

impl FileManager<DynFs> {
    /// A boxed-backend file manager over the local disk.
    pub fn new_local(cwd: PathBuf, handlers: BTreeMap<String, String>) -> Self {
        Self::with_fs(Box::new(StdFs), cwd, handlers)
    }

    /// A boxed-backend file manager browsing `target` over ssh, rooted at `cwd`
    /// (normally the remote home from [`crate::fileops::SshFs::remote_home`]).
    pub fn new_remote(target: String, port: Option<u16>, cwd: PathBuf, handlers: BTreeMap<String, String>) -> Self {
        Self::with_fs(Box::new(crate::fileops::SshFs::new(target, port)), cwd, handlers)
    }
}

impl<F: FsOps> FileManager<F> {
    pub fn with_fs(fs: F, cwd: PathBuf, handlers: BTreeMap<String, String>) -> Self {
        let mut me = Self {
            fs,
            tabs: vec![Tab::new(cwd)],
            active: 0,
            clipboard: None,
            overlay: None,
            handlers,
            status: String::new(),
            action: None,
            cols_per_row: std::cell::Cell::new(1),
        };
        me.reload();
        me
    }

    fn tab(&self) -> &Tab { &self.tabs[self.active] }
    fn tab_mut(&mut self) -> &mut Tab { &mut self.tabs[self.active] }

    pub fn cwd(&self) -> &Path { &self.tab().cwd }
    pub fn entries(&self) -> &[Entry] { &self.tab().entries }
    pub fn cursor(&self) -> usize { self.tab().cursor }
    pub fn view(&self) -> ViewMode { self.tab().view }
    pub fn status(&self) -> &str { &self.status }
    pub fn set_status(&mut self, s: String) { self.status = s; }
    pub fn overlay(&self) -> Option<&Overlay> { self.overlay.as_ref() }
    pub fn is_editing(&self) -> bool {
        matches!(self.overlay, Some(Overlay::NewFolder { .. }) | Some(Overlay::Rename { .. }))
    }
    pub fn selection_indices(&self) -> Vec<usize> { self.tab().selection.iter().copied().collect() }

    /// Take a pending action requested by the user (cleared on read).
    pub fn take_action(&mut self) -> Option<FileManagerAction> { self.action.take() }

    // ---- tabs --------------------------------------------------------------

    pub fn tab_count(&self) -> usize { self.tabs.len() }
    pub fn active_tab(&self) -> usize { self.active }

    /// Open a new tab rooted at the active tab's current folder and focus it.
    pub fn new_tab(&mut self) {
        let cwd = self.tab().cwd.clone();
        let mut t = Tab::new(cwd);
        t.entries = self.fs.list(&t.cwd, t.show_hidden).unwrap_or_default();
        self.tabs.push(t);
        self.active = self.tabs.len() - 1;
    }

    /// Close the active tab (no-op when only one remains).
    pub fn close_tab(&mut self) {
        if self.tabs.len() > 1 {
            self.tabs.remove(self.active);
            self.active = self.active.min(self.tabs.len() - 1);
        }
    }

    /// Cycle focus to the next tab.
    pub fn next_tab(&mut self) {
        if !self.tabs.is_empty() {
            self.active = (self.active + 1) % self.tabs.len();
        }
    }

    /// Re-list the current directory, clamping cursor/selection.
    pub fn reload(&mut self) {
        let (cwd, show) = { let t = self.tab(); (t.cwd.clone(), t.show_hidden) };
        let listed = self.fs.list(&cwd, show);
        match listed {
            Ok(es) => {
                self.tab_mut().entries = es;
                self.status.clear();
            }
            Err(e) => {
                self.tab_mut().entries.clear();
                self.status = format!("Cannot read {}: {}", cwd.display(), e);
            }
        }
        let t = self.tab_mut();
        t.cursor = t.cursor.min(t.entries.len().saturating_sub(1));
        t.selection.clear();
        t.scroll = 0;
        t.thumbs.clear();
    }

    /// [`Self::reload`] clears the status line; `failed`, if any, is said after it.
    fn reload_saying(&mut self, failed: Option<String>) {
        self.reload();
        if let Some(s) = failed {
            self.status = s;
        }
    }

    pub fn toggle_hidden(&mut self) {
        self.tab_mut().show_hidden = !self.tab().show_hidden;
        self.reload();
    }

    pub fn set_view(&mut self, v: ViewMode) { self.tab_mut().view = v; }

    /// Cycle Icon -> List -> Columns -> Icon.
    pub fn cycle_view(&mut self) {
        let next = match self.tab().view {
            ViewMode::Icon => ViewMode::List,
            ViewMode::List => ViewMode::Columns,
            ViewMode::Columns => ViewMode::Icon,
        };
        self.tab_mut().view = next;
    }

    pub fn preview_open(&self) -> bool { self.tab().preview }
    pub fn toggle_preview(&mut self) { self.tab_mut().preview = !self.tab().preview; }

    /// Width (cells) reserved for the preview pane when it is open.
    fn preview_reserve(&self, w: i32) -> i32 {
        if self.tab().preview { (w / 3).clamp(20, 48) } else { 0 }
    }

    /// The preview body for the focused entry (≤ `max` lines).
    pub fn preview_lines(&self, max: usize) -> Vec<String> {
        let t = self.tab();
        let Some(e) = t.entries.get(t.cursor) else { return vec![]; };
        use crate::openwith::Role::*;
        match e.role {
            Text | Code | Pdf if self.fs.is_remote() => {
                let mut v = vec!["No preview of files".to_string(), "on another machine yet.".into(), "Copy it here first.".into()];
                v.truncate(max);
                v
            }
            Text | Code => read_head(&e.path, max),
            Pdf => pdf_preview(&e.path, max),
            Directory => vec![format!("{} \u{2014} folder", e.name)],
            _ => {
                let mut v = vec![
                    format!("Name: {}", e.name),
                    format!("Kind: {}", e.role.label()),
                    format!("Size: {} bytes", e.size),
                ];
                v.truncate(max);
                v
            }
        }
    }

    /// Image entries (index, path) in the current view that should have a thumbnail.
    /// None on another machine: the loader reads files of this one.
    pub fn thumbnail_requests(&self) -> Vec<(usize, std::path::PathBuf)> {
        if self.fs.is_remote() {
            return Vec::new();
        }
        self.tab()
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.role == crate::openwith::Role::Image)
            .map(|(i, e)| (i, e.path.clone()))
            .collect()
    }

    /// Record a loaded thumbnail id for entry `idx`.
    pub fn set_thumb(&mut self, idx: usize, id: u64) {
        self.tab_mut().thumbs.insert(idx, id);
    }

    /// Non-image entries (index, role) that should show a role-icon tile —
    /// the same `icons::role_icon_png` tiles the desktop uses, one PNG shared
    /// by every entry of that role. Image entries use `thumbnail_requests`
    /// (their own file's contents) instead, except on another machine.
    pub fn role_icon_requests(&self) -> Vec<(usize, crate::openwith::Role)> {
        self.tab()
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.role != crate::openwith::Role::Image || self.fs.is_remote())
            .map(|(i, e)| (i, e.role))
            .collect()
    }

    /// Placements for loaded thumbnails, in the Icon view's tile grid, offset into
    /// `content` (the window content rect, cells). Only on-screen tiles are emitted.
    pub fn thumbnail_placements(
        &self,
        content: crate::geometry::Rect,
        visible: bool,
    ) -> Vec<crate::protocol::ImagePlacement> {
        // Thumbnails only render in Icon view (List shows glyphs).
        if self.tab().view != ViewMode::Icon {
            return Vec::new();
        }
        let top = self.content_top();
        let area_x = SIDEBAR_W;
        let area_w = (content.w - SIDEBAR_W - self.preview_reserve(content.w)).max(1);
        let cols = icon_cols(area_w);
        let visible_rows = icon_visible_rows(top, content.h);
        let mut out = Vec::new();
        for (&idx, &id) in &self.tab().thumbs {
            if idx >= self.tab().entries.len() {
                continue;
            }
            let row = idx as i32 / cols;
            if row >= visible_rows {
                continue; // below the viewport
            }
            let tile = icon_tile_rect(content.x + area_x, content.y + top, cols, idx);
            let rect = icon_image_rect(tile);
            out.push(crate::protocol::ImagePlacement {
                id,
                rect,
                cols: rect.w.max(1) as u16,
                rows: rect.h.max(1) as u16,
                visible,
            });
        }
        out.sort_by_key(|p| p.id); // deterministic order
        out
    }

    /// Move the cursor by (dx tiles, dy rows). In List view any nonzero delta is
    /// collapsed to a single ±1 step.
    pub fn move_cursor(&mut self, dx: i32, dy: i32) {
        if self.tab().entries.is_empty() { return; }
        let n = self.tab().entries.len() as i32;
        let cur = self.tab().cursor as i32;
        let next = match self.tab().view {
            ViewMode::List | ViewMode::Columns => cur + dx.signum() + dy.signum(),
            ViewMode::Icon => {
                let cols = self.cols_per_row.get().max(1);
                cur + dx.signum() + dy.signum() * cols
            }
        };
        self.tab_mut().cursor = next.clamp(0, n - 1) as usize;
    }

    /// Select entry `idx`. `ctrl` toggles it into the set; `shift` selects the
    /// range from the current cursor; neither makes it the sole selection.
    pub fn select_at(&mut self, idx: usize, ctrl: bool, shift: bool) {
        let cursor = self.tab().cursor;
        if idx >= self.tab().entries.len() { return; }
        let t = self.tab_mut();
        if shift {
            let (lo, hi) = if idx >= cursor { (cursor, idx) } else { (idx, cursor) };
            t.selection = (lo..=hi).collect();
        } else if ctrl {
            if !t.selection.remove(&idx) { t.selection.insert(idx); }
        } else {
            t.selection.clear();
            t.selection.insert(idx);
        }
        t.cursor = idx;
    }

    /// Change directory, pushing onto history (truncating any forward entries).
    fn navigate_to(&mut self, dir: PathBuf) {
        let t = self.tab_mut();
        t.cwd = dir.clone();
        t.history.truncate(t.hpos + 1);
        t.history.push(dir);
        t.hpos = t.history.len() - 1;
        t.cursor = 0;
        self.reload();
    }

    /// Enter the focused entry: navigate into a directory, or request an open
    /// action for a file (via `openwith::resolve`).
    pub fn activate(&mut self) {
        let cursor = self.tab().cursor;
        let Some(entry) = self.tab().entries.get(cursor) else { return; };
        let path = entry.path.clone();
        let is_dir = entry.is_dir;
        match resolve(&path, is_dir, &self.handlers) {
            OpenAction::Navigate => self.navigate_to(path),
            _ if self.fs.is_remote() => {
                self.status = "Opening files on another machine is not supported yet. Copy it here first.".into();
            }
            OpenAction::Builtin("@image") => {
                self.action = Some(FileManagerAction::OpenImage(path));
            }
            OpenAction::Builtin(_) => {}
            OpenAction::RunApp { command, args } => {
                self.action = Some(FileManagerAction::RunApp { command, args });
            }
            OpenAction::OpenWithMenu => {
                self.overlay = Some(Overlay::OpenWith { idx: cursor, sel: 0 });
            }
        }
    }

    pub fn go_parent(&mut self) {
        if let Some(parent) = self.tab().cwd.parent() {
            self.navigate_to(parent.to_path_buf());
        }
    }

    pub fn go_back(&mut self) {
        let t = self.tab_mut();
        if t.hpos > 0 {
            t.hpos -= 1;
            t.cwd = t.history[t.hpos].clone();
            t.cursor = 0;
            self.reload();
        }
    }

    pub fn go_forward(&mut self) {
        let t = self.tab_mut();
        if t.hpos + 1 < t.history.len() {
            t.hpos += 1;
            t.cwd = t.history[t.hpos].clone();
            t.cursor = 0;
            self.reload();
        }
    }

    // ---- overlay lifecycle -------------------------------------------------

    pub fn begin_new_folder(&mut self) { self.overlay = Some(Overlay::NewFolder { name: String::new() }); }

    pub fn begin_rename(&mut self) {
        let cursor = self.tab().cursor;
        if let Some(e) = self.tab().entries.get(cursor) {
            self.overlay = Some(Overlay::Rename { idx: cursor, name: e.name.clone() });
        }
    }

    pub fn begin_delete(&mut self) {
        let count = if self.tab().selection.is_empty() { 1 } else { self.tab().selection.len() };
        self.overlay = Some(Overlay::ConfirmDelete { count });
    }

    /// Open the context menu for the focused entry (keyboard-invoked),
    /// anchored at its tile/row so it appears right where the entry is.
    pub fn begin_context(&mut self) {
        let idx = self.tab().cursor;
        if idx >= self.tab().entries.len() {
            return;
        }
        let at = self.entry_anchor(idx);
        self.overlay = Some(Overlay::Context { idx, at, sel: 0 });
    }

    /// Open the context menu for entry `idx`, anchored at the exact
    /// content-local point `at` — used by the mouse right-click path, which
    /// already knows where the user clicked (mirrors the desktop's
    /// `right_click`).
    pub fn begin_context_at(&mut self, idx: usize, at: Point) {
        if idx >= self.tab().entries.len() {
            return;
        }
        self.select_at(idx, false, false);
        self.overlay = Some(Overlay::Context { idx, at, sel: 0 });
    }

    /// The content-local point to anchor a keyboard-invoked context menu for
    /// `idx`, matching render's layout for the active view.
    fn entry_anchor(&self, idx: usize) -> Point {
        let t = self.tab();
        let top = self.content_top();
        match t.view {
            ViewMode::List | ViewMode::Columns => Point::new(SIDEBAR_W, top + idx as i32),
            ViewMode::Icon => {
                let cols = self.cols_per_row.get().max(1);
                let tile = icon_tile_rect(SIDEBAR_W, top, cols, idx);
                Point::new(tile.x, tile.y)
            }
        }
    }

    /// Whether the context menu overlay is open.
    pub fn context_menu_open(&self) -> bool {
        matches!(self.overlay, Some(Overlay::Context { .. }))
    }

    /// Move the context-menu highlight up (wrapping).
    pub fn context_menu_up(&mut self) {
        if let Some(Overlay::Context { sel, .. }) = &mut self.overlay {
            let n = ContextMenuItem::ALL.len();
            *sel = (*sel + n - 1) % n;
        }
    }

    /// Move the context-menu highlight down (wrapping).
    pub fn context_menu_down(&mut self) {
        if let Some(Overlay::Context { sel, .. }) = &mut self.overlay {
            let n = ContextMenuItem::ALL.len();
            *sel = (*sel + 1) % n;
        }
    }

    /// Perform the highlighted context-menu action and close the menu.
    pub fn context_menu_commit(&mut self) {
        if let Some(Overlay::Context { idx, sel, .. }) = self.overlay.take() {
            self.run_context_action(idx, ContextMenuItem::ALL[sel]);
        }
    }

    /// Handle a content-local click while the context menu is open: a hit on
    /// a row performs that action, a miss closes the menu. Returns `true`
    /// either way (the overlay always consumes the click while it's open),
    /// or `false` when no menu is open (so the caller falls back to normal
    /// FM click handling).
    pub fn context_menu_click(&mut self, p: Point, w: i32, h: i32) -> bool {
        if !self.context_menu_open() {
            return false;
        }
        match self.context_menu_item_at(p, w, h) {
            Some(item) => {
                if let Some(Overlay::Context { idx, .. }) = self.overlay.take() {
                    self.run_context_action(idx, item);
                }
            }
            None => self.overlay = None,
        }
        true
    }

    /// Dispatch a context-menu action, reusing the FM's existing operations —
    /// no new file operations are introduced for the menu.
    fn run_context_action(&mut self, idx: usize, item: ContextMenuItem) {
        self.select_at(idx, false, false);
        match item {
            ContextMenuItem::Open => self.activate(),
            ContextMenuItem::Rename => self.begin_rename(),
            ContextMenuItem::Copy => self.copy_selection(),
            ContextMenuItem::Cut => self.cut_selection(),
            ContextMenuItem::Delete => self.begin_delete(),
            ContextMenuItem::GetInfo => self.begin_get_info(),
        }
    }

    pub fn begin_get_info(&mut self) {
        if self.fs.is_remote() {
            self.status = "Get Info for files on another machine is not supported yet. Copy it here first.".into();
            return;
        }
        self.overlay = Some(Overlay::GetInfo { idx: self.tab().cursor });
    }

    pub fn cancel_overlay(&mut self) { self.overlay = None; }

    pub fn overlay_char(&mut self, c: char) {
        match &mut self.overlay {
            Some(Overlay::NewFolder { name }) | Some(Overlay::Rename { name, .. }) => name.push(c),
            _ => {}
        }
    }

    pub fn overlay_backspace(&mut self) {
        match &mut self.overlay {
            Some(Overlay::NewFolder { name }) | Some(Overlay::Rename { name, .. }) => { name.pop(); }
            _ => {}
        }
    }

    /// Commit a NewFolder or Rename overlay.
    pub fn overlay_commit(&mut self) {
        match self.overlay.take() {
            Some(Overlay::NewFolder { name }) if !name.trim().is_empty() => {
                let cwd = self.tab().cwd.clone();
                let r = self.fs.mkdir(&cwd, name.trim());
                self.reload_saying(r.err().map(|e| format!("New folder failed: {e}")));
            }
            Some(Overlay::Rename { idx, name }) if !name.trim().is_empty() => {
                let path = self.tab().entries.get(idx).map(|e| e.path.clone());
                let r = path.map(|path| self.fs.rename(&path, name.trim()));
                self.reload_saying(r.and_then(|r| r.err()).map(|e| format!("Rename failed: {e}")));
            }
            _ => {}
        }
    }

    // ---- clipboard ---------------------------------------------------------

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        let t = self.tab();
        if t.selection.is_empty() {
            t.entries.get(t.cursor).map(|e| vec![e.path.clone()]).unwrap_or_default()
        } else {
            t.selection.iter().filter_map(|&i| t.entries.get(i)).map(|e| e.path.clone()).collect()
        }
    }

    pub fn copy_selection(&mut self) {
        let paths = self.selected_paths();
        if !paths.is_empty() { self.clipboard = Some(Clipboard { paths, cut: false }); }
    }

    pub fn cut_selection(&mut self) {
        let paths = self.selected_paths();
        if !paths.is_empty() { self.clipboard = Some(Clipboard { paths, cut: true }); }
    }

    pub fn paste(&mut self) {
        let Some(cb) = self.clipboard.clone() else { return; };
        let cwd = self.tab().cwd.clone();
        let mut failed = None;
        for src in &cb.paths {
            let r = if cb.cut { self.fs.move_to(src, &cwd) } else { self.fs.copy(src, &cwd) };
            if let Err(e) = r { failed = Some(format!("Paste failed: {e}")); }
        }
        if cb.cut { self.clipboard = None; }
        self.reload_saying(failed);
    }

    // ---- delete ------------------------------------------------------------

    pub fn confirm_delete(&mut self) {
        if !matches!(self.overlay, Some(Overlay::ConfirmDelete { .. })) { return; }
        self.overlay = None;
        let mut failed = None;
        for src in self.selected_paths() {
            if let Err(e) = self.fs.trash(&src) { failed = Some(format!("Trash failed: {e}")); }
        }
        self.reload_saying(failed);
    }
}

fn read_head(path: &std::path::Path, max: usize) -> Vec<String> {
    match std::fs::read_to_string(path) {
        Ok(s) => s.lines().take(max).map(|l| l.chars().take(200).collect()).collect(),
        Err(_) => vec!["(binary or unreadable)".into()],
    }
}

fn pdf_preview(path: &std::path::Path, max: usize) -> Vec<String> {
    for tool in ["pdftotext", "mutool"] {
        if crate::catalog::is_installed(tool) {
            let args: Vec<String> = if tool == "pdftotext" {
                vec![path.to_string_lossy().into(), "-".into()]
            } else {
                vec!["draw".into(), "-F".into(), "txt".into(), path.to_string_lossy().into()]
            };
            if let Ok(out) = std::process::Command::new(tool).args(&args).output() {
                let text = String::from_utf8_lossy(&out.stdout);
                let lines: Vec<String> =
                    text.lines().take(max).map(|l| l.chars().take(200).collect()).collect();
                if !lines.is_empty() {
                    return lines;
                }
            }
        }
    }
    vec!["PDF (install pdftotext or mutool for a text preview)".into()]
}

use crate::buffer::CellBuffer;
use crate::cell::{Cell, Rgba};

const BG: Rgba = Rgba { r: 17, g: 20, b: 29, a: 255 };
const FG: Rgba = Rgba { r: 200, g: 208, b: 220, a: 255 };
const DIM: Rgba = Rgba { r: 120, g: 130, b: 150, a: 255 };
const SEL_BG: Rgba = Rgba { r: 45, g: 58, b: 85, a: 255 };
const ACCENT: Rgba = Rgba { r: 108, g: 182, b: 255, a: 255 };

const SIDEBAR_W: i32 = 16; // left shortcuts column
const TOOLBAR_Y: i32 = 0;  // breadcrumb/toolbar row
const LIST_TOP: i32 = 2;   // first entry row (below toolbar + spacer)
/// Icon-grid tile size — mirrors the desktop's icon tile
/// (`desktop::ICON_W`/`ICON_H`) so the FM's Icon view and the desktop icons
/// scale and look the same: the top `TILE_H - 1` rows hold the (image) icon,
/// the last row holds the centered label. Kept in lockstep with the desktop
/// constants deliberately (not re-exported from there) since the FM grid is
/// laid out row-major by entry index, unlike the desktop's draggable cells.
pub(crate) const TILE_W: i32 = 14;
pub(crate) const TILE_H: i32 = 6;

/// Tiles per row for an Icon-view grid `area_w` cells wide.
fn icon_cols(area_w: i32) -> i32 {
    (area_w / TILE_W).max(1)
}

/// How many full tile rows fit between `top` and the bottom status row, for a
/// content area `h` cells tall. Entries beyond this must not be
/// drawn/hit-tested/placed: there is no Icon-view scroll offset (yet) to page
/// past them, and a partially clipped tile would look broken.
fn icon_visible_rows(top: i32, h: i32) -> i32 {
    ((h - 1 - top) / TILE_H).max(0)
}

/// The Icon-view tile rect for entry index `i` in a `cols`-wide grid whose
/// origin is `(area_x, top)`. Shared by render/hit_test/thumbnail_placements
/// so they can never drift (the repo's render-and-hit-test-share-geometry
/// convention).
fn icon_tile_rect(area_x: i32, top: i32, cols: i32, i: usize) -> crate::geometry::Rect {
    let i = i as i32;
    let col = i % cols;
    let row = i / cols;
    crate::geometry::Rect::new(area_x + col * TILE_W, top + row * TILE_H, TILE_W, TILE_H)
}

/// The icon-image sub-rect within a tile — centered horizontally, the top
/// `TILE_H - 1` rows (the last row is the label). Mirrors
/// `desktop::icon_image_rect`.
fn icon_image_rect(tile: crate::geometry::Rect) -> crate::geometry::Rect {
    let iw = (TILE_W - 2).max(2);
    let ih = (TILE_H - 1).max(1);
    crate::geometry::Rect::new(tile.x + (TILE_W - iw) / 2, tile.y, iw, ih)
}

/// A click target inside the file-manager content area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Entry(usize),
    Sidebar(usize),
    Back,
    Forward,
    Up,
    ToggleView,
    Crumb(usize),
}

impl<F: FsOps> FileManager<F> {
    /// Sidebar shortcut destinations (label, path), home-relative.
    fn sidebar(&self) -> Vec<(String, PathBuf)> {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        [
            ("Home", home.clone()),
            ("Desktop", home.join("Desktop")),
            ("Documents", home.join("Documents")),
            ("Downloads", home.join("Downloads")),
            ("Pictures", home.join("Pictures")),
        ]
        .iter()
        .map(|(l, p)| (l.to_string(), p.clone()))
        .collect()
    }

    fn glyph(entry: &Entry) -> char {
        use crate::openwith::Role::*;
        match entry.role {
            Directory => '\u{1F4C1}', // 📁
            Image => '\u{1F5BC}',     // 🖼
            Audio => '\u{1F3B5}',     // 🎵
            Video => '\u{1F3AC}',     // 🎬
            Archive => '\u{1F4E6}',   // 📦
            Pdf => '\u{1F4D5}',       // 📕
            Code => '\u{1F4C4}',      // 📄
            _ => '\u{1F4C4}',         // 📄
        }
    }

    /// First content row, shifted down by one when the tab strip is shown.
    fn content_top(&self) -> i32 {
        if self.tabs.len() > 1 { LIST_TOP + 1 } else { LIST_TOP }
    }

    pub fn render(&self, w: i32, h: i32) -> CellBuffer {
        let t = self.tab();
        let top = self.content_top();
        let mut buf = CellBuffer::new(w, h);
        buf.fill(Cell { ch: ' ', fg: FG, bg: BG, attrs: Default::default() });

        // Toolbar: back/forward/up + breadcrumb + view toggle.
        buf.write_str(0, TOOLBAR_Y, "\u{25C2} \u{25B8} \u{25B2}", ACCENT, BG); // ◂ ▸ ▲
        let crumb = t.cwd.to_string_lossy().to_string();
        buf.write_str(8, TOOLBAR_Y, &crumb, FG, BG);
        let toggle = match t.view {
            ViewMode::Icon => "[grid]",
            ViewMode::List => "[list]",
            ViewMode::Columns => "[cols]",
        };
        buf.write_str((w - toggle.len() as i32 - 1).max(0), TOOLBAR_Y, toggle, DIM, BG);

        // Tab strip (only with more than one tab) on the row below the toolbar.
        if self.tabs.len() > 1 {
            let mut x = 0;
            for (i, tb) in self.tabs.iter().enumerate() {
                let name = tb
                    .cwd
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "/".to_string());
                let label = format!(" {name} ");
                let active = i == self.active;
                let (fg, bg) = if active { (ACCENT, SEL_BG) } else { (DIM, BG) };
                buf.write_str(x, TOOLBAR_Y + 1, &label, fg, bg);
                x += label.chars().count() as i32 + 1;
                if x >= w { break; }
            }
        }

        // Sidebar.
        for (i, (label, _)) in self.sidebar().iter().enumerate() {
            buf.write_str(0, top + i as i32, label, DIM, BG);
        }

        let area_x = SIDEBAR_W;
        let preview_w = self.preview_reserve(w);
        let area_right = (w - preview_w).max(area_x + 1);
        let area_w = (area_right - SIDEBAR_W).max(1);

        match t.view {
            ViewMode::List => {
                for (i, e) in t.entries.iter().enumerate() {
                    let y = top + i as i32;
                    if y >= h - 1 { break; }
                    let selected = t.selection.contains(&i);
                    let focused = i == t.cursor;
                    let bg = if selected || focused { SEL_BG } else { BG };
                    for x in area_x..area_right { buf.set(x, y, Cell { ch: ' ', fg: FG, bg, attrs: Default::default() }); }
                    let mark = if e.is_dir { '\u{1F4C1}' } else { Self::glyph(e) };
                    buf.write_str(area_x, y, &format!("{mark} {}", e.name), if focused { ACCENT } else { FG }, bg);
                }
            }
            ViewMode::Columns => {
                self.render_columns(&mut buf, area_x, area_right, h);
            }
            ViewMode::Icon => {
                let cols = icon_cols(area_w);
                self.cols_per_row.set(cols);
                let visible_rows = icon_visible_rows(top, h);
                for (i, e) in t.entries.iter().enumerate() {
                    let row = i as i32 / cols;
                    if row >= visible_rows { break; } // below the viewport: don't draw a clipped tile
                    let tile = icon_tile_rect(area_x, top, cols, i);
                    let ir = icon_image_rect(tile);
                    let selected = t.selection.contains(&i);
                    let focused = i == t.cursor;
                    // Big centered glyph — the text-glyph fallback for
                    // non-graphics terminals; a loaded thumbnail/role-icon
                    // image covers the same rect on Kitty-graphics terminals
                    // (see `thumbnail_placements`).
                    if crate::icons::cell_tiles() {
                        // No image layer on this terminal: draw the tile.
                        let glyph = Self::glyph(e).to_string();
                        crate::icons::draw_cell_tile(&mut buf, ir, crate::icons::tint(e.role), BG, &glyph, crate::icons::role_tag(e.role));
                    } else {
                        buf.set(
                            ir.x + ir.w / 2,
                            ir.y + ir.h / 2,
                            Cell { ch: Self::glyph(e), fg: FG, bg: BG, attrs: Default::default() },
                        );
                    }
                    // Label: centered on the tile's last row. Selection/focus
                    // highlight lives here only, like the desktop.
                    let label_bg = if selected || focused { SEL_BG } else { BG };
                    let label_y = tile.y + TILE_H - 1;
                    let name: String = e.name.chars().take(TILE_W as usize).collect();
                    let len = name.chars().count() as i32;
                    let lx = tile.x + (TILE_W - len).max(0) / 2;
                    for x in tile.x..(tile.x + TILE_W).min(area_right) {
                        buf.set(x, label_y, Cell { ch: ' ', fg: FG, bg: label_bg, attrs: Default::default() });
                    }
                    buf.write_str(lx, label_y, &name, if focused { ACCENT } else { FG }, label_bg);
                }
            }
        }

        // Preview pane (Icon / List): a vertical separator then the entry's body.
        if preview_w > 0 && t.view != ViewMode::Columns {
            let sep_x = area_right;
            for y in top..h - 1 {
                buf.set(sep_x, y, Cell { ch: '\u{2502}', fg: DIM, bg: BG, attrs: Default::default() });
            }
            let pane_x = sep_x + 2;
            let max = (h - top - 1).max(0) as usize;
            for (i, line) in self.preview_lines(max).iter().enumerate() {
                let y = top + i as i32;
                if y >= h - 1 { break; }
                let text: String = line.chars().take((preview_w - 2).max(1) as usize).collect();
                buf.write_str(pane_x, y, &text, FG, BG);
            }
        }

        // Status line.
        if !self.status.is_empty() {
            buf.write_str(0, h - 1, &self.status, ACCENT, BG);
        } else {
            let info = format!("{} items", t.entries.len());
            buf.write_str(0, h - 1, &info, DIM, BG);
        }

        // Overlays render on top (Task 7 adds NewFolder/Rename/Confirm/Context/OpenWith/Error).
        self.render_overlay(&mut buf, w, h);
        buf
    }

    /// Render the Miller-columns layout: parent | current | preview-of-focused.
    fn render_columns(&self, buf: &mut CellBuffer, area_x: i32, area_right: i32, h: i32) {
        let t = self.tab();
        let top = self.content_top();
        let area_w = (area_right - area_x).max(1);
        let col_w = (area_w / 3).max(1);
        let mid_x = area_x + col_w;
        let right_x = area_x + 2 * col_w;

        // Left: parent directory listing, the current folder highlighted.
        if let Some(parent) = t.cwd.parent() {
            if let Ok(es) = self.fs.list(parent, t.show_hidden) {
                for (i, e) in es.iter().enumerate() {
                    let y = top + i as i32;
                    if y >= h - 1 { break; }
                    let here = e.path == t.cwd;
                    let bg = if here { SEL_BG } else { BG };
                    for x in area_x..mid_x { buf.set(x, y, Cell { ch: ' ', fg: FG, bg, attrs: Default::default() }); }
                    let name: String = e.name.chars().take((col_w - 1).max(1) as usize).collect();
                    buf.write_str(area_x, y, &name, if here { ACCENT } else { DIM }, bg);
                }
            }
        }

        // Middle: current entries, cursor highlighted.
        for (i, e) in t.entries.iter().enumerate() {
            let y = top + i as i32;
            if y >= h - 1 { break; }
            let selected = t.selection.contains(&i);
            let focused = i == t.cursor;
            let bg = if selected || focused { SEL_BG } else { BG };
            for x in mid_x..right_x { buf.set(x, y, Cell { ch: ' ', fg: FG, bg, attrs: Default::default() }); }
            let mark = if e.is_dir { '\u{1F4C1}' } else { Self::glyph(e) };
            let label = format!("{mark} {}", e.name);
            let label: String = label.chars().take((col_w - 1).max(1) as usize).collect();
            buf.write_str(mid_x, y, &label, if focused { ACCENT } else { FG }, bg);
        }

        // Right: preview of the focused entry.
        for x in right_x - 1..right_x { buf.set(x, top, Cell { ch: ' ', fg: FG, bg: BG, attrs: Default::default() }); }
        let max = (h - top - 1).max(0) as usize;
        for (i, line) in self.preview_lines(max).iter().enumerate() {
            let y = top + i as i32;
            if y >= h - 1 { break; }
            let text: String = line.chars().take((area_right - right_x).max(1) as usize).collect();
            buf.write_str(right_x, y, &text, FG, BG);
        }
    }

    /// Map a content-local click to a target. Mirrors the render layout.
    pub fn hit_test(&self, p: Point, w: i32, h: i32) -> Option<Target> {
        let top = self.content_top();
        let t = self.tab();
        if p.y == TOOLBAR_Y {
            return match p.x {
                0 => Some(Target::Back),
                2 => Some(Target::Forward),
                4 => Some(Target::Up),
                x if x >= w - 7 => Some(Target::ToggleView),
                _ => None,
            };
        }
        if p.x < SIDEBAR_W && p.y >= top {
            let i = (p.y - top) as usize;
            if i < self.sidebar().len() { return Some(Target::Sidebar(i)); }
            return None;
        }
        // Entry area.
        let area_x = SIDEBAR_W;
        let area_right = (w - self.preview_reserve(w)).max(area_x + 1);
        let area_w = (area_right - SIDEBAR_W).max(1);
        match t.view {
            ViewMode::List => {
                let i = (p.y - top) as usize;
                if p.y >= top && i < t.entries.len() { Some(Target::Entry(i)) } else { None }
            }
            ViewMode::Columns => {
                // Only the middle column maps to entries; left/right are visual.
                let col_w = (area_w / 3).max(1);
                let mid_x = area_x + col_w;
                if p.y < top || p.x < mid_x || p.x >= mid_x + col_w {
                    return None;
                }
                let i = (p.y - top) as usize;
                if i < t.entries.len() { Some(Target::Entry(i)) } else { None }
            }
            ViewMode::Icon => {
                let cols = icon_cols(area_w);
                if p.y < top { return None; }
                let visible_rows = icon_visible_rows(top, h);
                let col = (p.x - area_x) / TILE_W;
                let row = (p.y - top) / TILE_H;
                if col < 0 || col >= cols || row < 0 || row >= visible_rows { return None; }
                let i = (row * cols + col) as usize;
                if i < t.entries.len() { Some(Target::Entry(i)) } else { None }
            }
        }
    }

    /// Handle a content-local left click. `ctrl`/`shift` modify selection; a click
    /// on a toolbar/sidebar target navigates. Returns true if anything changed.
    pub fn handle_click(&mut self, p: Point, w: i32, h: i32, ctrl: bool, shift: bool) -> bool {
        match self.hit_test(p, w, h) {
            Some(Target::Entry(i)) => { self.select_at(i, ctrl, shift); true }
            Some(Target::Back) => { self.go_back(); true }
            Some(Target::Forward) => { self.go_forward(); true }
            Some(Target::Up) => { self.go_parent(); true }
            Some(Target::ToggleView) => { self.cycle_view(); true }
            Some(Target::Sidebar(i)) => {
                if let Some((_, path)) = self.sidebar().get(i) {
                    if path.is_dir() { self.navigate_to(path.clone()); }
                }
                true
            }
            Some(Target::Crumb(_)) | None => false,
        }
    }

    /// Handle a content-local double click: on an entry, select then open it
    /// (navigate into a folder / open a file via the default app); elsewhere fall
    /// back to single-click behaviour (toolbar / sidebar nav). Returns true if the
    /// caller should drain a resulting open action.
    pub fn double_click(&mut self, p: Point, w: i32, h: i32) -> bool {
        match self.hit_test(p, w, h) {
            Some(Target::Entry(i)) => {
                self.select_at(i, false, false);
                self.activate();
                true
            }
            _ => self.handle_click(p, w, h, false, false),
        }
    }

    fn render_overlay(&self, buf: &mut CellBuffer, w: i32, h: i32) {
        let Some(ov) = &self.overlay else { return; };
        match ov {
            Overlay::NewFolder { name } => {
                self.draw_box(buf, w, h, "New folder", &[format!("Name: {name}\u{2588}")]);
            }
            Overlay::Rename { name, .. } => {
                self.draw_box(buf, w, h, "Rename", &[format!("Name: {name}\u{2588}")]);
            }
            Overlay::ConfirmDelete { count } => {
                self.draw_box(
                    buf,
                    w,
                    h,
                    "Move to Trash",
                    &[format!("Trash {count} item(s)? [Enter] Yes  [Esc] No")],
                );
            }
            Overlay::Context { sel, .. } => {
                self.render_context_menu(buf, w, h, *sel);
            }
            Overlay::OpenWith { .. } => {
                self.draw_box(buf, w, h, "Open with", &["Pick an app (Enter), Esc to cancel".to_string()]);
            }
            Overlay::Error { message } => {
                self.draw_box(buf, w, h, "Error", std::slice::from_ref(message));
            }
            Overlay::GetInfo { idx } => {
                let Some(e) = self.tab().entries.get(*idx) else { return; };
                let mut lines = vec![format!("Name: {}", e.name)];
                if let Ok(info) = crate::fileops::info(&e.path) {
                    lines.push(format!("Path: {}", info.path.display()));
                    lines.push(format!("Size: {} bytes", info.size));
                    let kind = if info.is_dir { "Folder" } else { e.role.label() };
                    lines.push(format!("Kind: {kind}"));
                    lines.push(format!(
                        "Permissions: {} ({:o})",
                        crate::fileops::mode_rwx(info.mode),
                        info.mode & 0o777
                    ));
                    if let Some(t) = &info.link_target {
                        lines.push(format!("Symlink \u{2192} {}", t.display()));
                    }
                }
                lines.push("[Esc] close".into());
                self.draw_box(buf, w, h, "Get Info", &lines);
            }
        }
    }

    /// Draw a centered modal box `lines.len()+2` rows tall with a title and body.
    fn draw_box(&self, buf: &mut CellBuffer, w: i32, h: i32, title: &str, lines: &[String]) {
        let widest = lines.iter().map(|l| l.len()).max().unwrap_or(0);
        let bw = (title.len().max(widest) as i32 + 4).min(w - 2).max(4);
        let bh = lines.len() as i32 + 2;
        let bx = (w - bw) / 2;
        let by = (h - bh) / 2;
        for y in by..by + bh {
            for x in bx..bx + bw {
                buf.set(x, y, Cell { ch: ' ', fg: FG, bg: SEL_BG, attrs: Default::default() });
            }
        }
        buf.write_str(bx + 2, by, title, ACCENT, SEL_BG);
        for (i, line) in lines.iter().enumerate() {
            buf.write_str(bx + 2, by + 2 + i as i32, line, FG, SEL_BG);
        }
    }

    /// The screen rect of the open context menu (anchor + item list), clamped
    /// so it never spills outside the `w×h` content area. `None` when no
    /// context menu is open.
    fn context_menu_rect(&self, w: i32, h: i32) -> Option<crate::geometry::Rect> {
        let Some(Overlay::Context { at, .. }) = &self.overlay else { return None; };
        let mw = CONTEXT_MENU_W;
        let mh = ContextMenuItem::ALL.len() as i32 + 2;
        let x = at.x.clamp(0, (w - mw).max(0));
        let y = at.y.clamp(0, (h - mh).max(0));
        Some(crate::geometry::Rect::new(x, y, mw, mh))
    }

    /// The context-menu item under `p`, if the menu is open and `p` lands on
    /// one of its rows.
    fn context_menu_item_at(&self, p: Point, w: i32, h: i32) -> Option<ContextMenuItem> {
        let r = self.context_menu_rect(w, h)?;
        if !r.contains(p) {
            return None;
        }
        // Rows are the interior of the box (skip the top border row).
        let row = p.y - (r.y + 1);
        if row < 0 || row as usize >= ContextMenuItem::ALL.len() {
            return None;
        }
        Some(ContextMenuItem::ALL[row as usize])
    }

    /// Render the open context menu: a compact box at its anchor with one row
    /// per item, the highlighted (hovered / keyboard-selected) row in reverse
    /// video.
    fn render_context_menu(&self, buf: &mut CellBuffer, w: i32, h: i32, sel: usize) {
        let Some(r) = self.context_menu_rect(w, h) else { return; };
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                buf.set(x, y, Cell { ch: ' ', fg: FG, bg: SEL_BG, attrs: Default::default() });
            }
        }
        for (i, item) in ContextMenuItem::ALL.iter().enumerate() {
            let hi = i == sel;
            let (fg, bg) = if hi { (BG, ACCENT) } else { (FG, SEL_BG) };
            let y = r.y + 1 + i as i32;
            for x in r.x + 1..r.x + r.w - 1 {
                buf.set(x, y, Cell { ch: ' ', fg, bg, attrs: Default::default() });
            }
            buf.write_str(r.x + 1, y, item.label(), fg, bg);
        }
    }
}

/// Fixed width of the FM context-menu box.
const CONTEXT_MENU_W: i32 = 14;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContextMenuItem {
    Open,
    Rename,
    Copy,
    Cut,
    Delete,
    GetInfo,
}

impl ContextMenuItem {
    const ALL: [ContextMenuItem; 6] = [
        ContextMenuItem::Open,
        ContextMenuItem::Rename,
        ContextMenuItem::Copy,
        ContextMenuItem::Cut,
        ContextMenuItem::Delete,
        ContextMenuItem::GetInfo,
    ];

    fn label(self) -> &'static str {
        match self {
            ContextMenuItem::Open => "Open",
            ContextMenuItem::Rename => "Rename",
            ContextMenuItem::Copy => "Copy",
            ContextMenuItem::Cut => "Cut",
            ContextMenuItem::Delete => "Delete",
            ContextMenuItem::GetInfo => "Get Info",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tuiui-fmu-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn render_returns_sized_buffer() {
        let d = tmp("render");
        fs::write(d.join("a.txt"), b"x").unwrap();
        let fm = FileManager::new(d.clone(), BTreeMap::new());
        let buf = fm.render(80, 24);
        assert_eq!(buf.width(), 80);
        assert_eq!(buf.height(), 24);
        let _ = fs::remove_dir_all(&d);
    }

    /// A file at the same path on this machine must never stand in for the one
    /// the window shows.
    #[test]
    fn a_remote_window_never_uses_a_file_of_this_machine() {
        let d = tmp("remotewin");
        fs::write(d.join("a.txt"), "FROM HERE").unwrap();
        fs::write(d.join("b.png"), "FROM HERE").unwrap();
        fs::write(d.join("c.pdf"), "FROM HERE").unwrap();
        fs::create_dir(d.join("sub")).unwrap();
        let here = FileManager::new_local(d.clone(), BTreeMap::new());
        let mut fm = FileManager::new_remote("tuiui-test.invalid".into(), None, d.clone(), BTreeMap::new());
        fm.tab_mut().entries = here.entries().to_vec();
        let find = |fm: &DynFileManager, n: &str| fm.entries().iter().position(|e| e.name == n).unwrap();
        for name in ["a.txt", "b.png", "c.pdf"] {
            fm.set_status(String::new());
            fm.tab_mut().cursor = find(&fm, name);
            fm.activate();
            assert!(fm.take_action().is_none() && fm.overlay().is_none(), "{name}: opened");
            assert!(fm.status().contains("another machine"), "{name}: {}", fm.status());
            assert!(!fm.preview_lines(20).join(" ").contains("FROM HERE"), "{name}: preview");
            fm.set_status(String::new());
            fm.begin_get_info();
            assert!(fm.overlay().is_none() && fm.status().contains("another machine"), "{name}: info");
        }
        assert!(fm.preview_lines(20).join(" ").contains("another machine"), "the preview says why");
        assert!(fm.thumbnail_requests().is_empty(), "no picture of this machine");
        assert_eq!(fm.role_icon_requests().len(), 4, "a picture has the icon of its kind");
        assert_eq!(here.thumbnail_requests().len(), 1, "here as before");
        // Folders open as before.
        fm.tab_mut().cursor = find(&fm, "sub");
        fm.activate();
        assert_eq!(fm.cwd(), d.join("sub"));
        let _ = fs::remove_dir_all(&d);
    }

    /// The listing works, the action does not: the reason must still be there
    /// after the folder was read again.
    #[test]
    fn a_failed_action_says_so_in_the_status_line() {
        struct Refuses;
        impl FsOps for Refuses {
            fn list(&self, dir: &Path, _: bool) -> std::io::Result<Vec<Entry>> {
                Ok(vec![Entry { name: "a".into(), path: dir.join("a"), is_dir: false, size: 0, modified: None, role: crate::openwith::Role::Text }])
            }
            fn mkdir(&self, _: &Path, _: &str) -> std::io::Result<PathBuf> { Err(std::io::Error::other("no")) }
            fn rename(&self, _: &Path, _: &str) -> std::io::Result<PathBuf> { Err(std::io::Error::other("no")) }
            fn copy(&self, _: &Path, _: &Path) -> std::io::Result<PathBuf> { Err(std::io::Error::other("no")) }
            fn move_to(&self, _: &Path, _: &Path) -> std::io::Result<PathBuf> { Err(std::io::Error::other("no")) }
            fn trash(&self, _: &Path) -> std::io::Result<()> { Err(std::io::Error::other("no")) }
            fn set_mode(&self, _: &Path, _: u32) -> std::io::Result<()> { Err(std::io::Error::other("no")) }
        }
        let mut fm = FileManager::with_fs(Refuses, "/x".into(), BTreeMap::new());
        fm.reload();
        fm.overlay = Some(Overlay::NewFolder { name: "b".into() });
        fm.overlay_commit();
        assert_eq!(fm.status(), "New folder failed: no");
        fm.overlay = Some(Overlay::Rename { idx: 0, name: "b".into() });
        fm.overlay_commit();
        assert_eq!(fm.status(), "Rename failed: no");
        fm.copy_selection();
        fm.paste();
        assert_eq!(fm.status(), "Paste failed: no");
        fm.overlay = Some(Overlay::ConfirmDelete { count: 1 });
        fm.confirm_delete();
        assert_eq!(fm.status(), "Trash failed: no");
        fm.reload();
        assert_eq!(fm.status(), "", "the next one starts clean");
    }

    #[test]
    fn view_toggle_switches_modes() {
        let d = tmp("toggle");
        let mut fm = FileManager::new(d.clone(), BTreeMap::new());
        assert_eq!(fm.view(), ViewMode::Icon);
        fm.cycle_view();
        assert_eq!(fm.view(), ViewMode::List);
        fm.cycle_view();
        assert_eq!(fm.view(), ViewMode::Columns);
        fm.cycle_view();
        assert_eq!(fm.view(), ViewMode::Icon);
        fm.set_view(ViewMode::List);
        assert_eq!(fm.view(), ViewMode::List);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn click_on_entry_selects_it() {
        let d = tmp("click");
        for n in ["a", "b", "c"] { fs::write(d.join(n), b"").unwrap(); }
        let mut fm = FileManager::new(d.clone(), BTreeMap::new());
        fm.set_view(ViewMode::List); // deterministic 1-per-row layout
        let _ = fm.render(80, 24);   // establish layout rects
        // List rows start at LIST_TOP; second row → index 1. The click x must be
        // inside the entry area (x >= SIDEBAR_W); x < SIDEBAR_W hits the sidebar.
        let target = crate::geometry::Point::new(SIDEBAR_W + 2, LIST_TOP + 1);
        let hit = fm.hit_test(target, 80, 24);
        assert_eq!(hit, Some(Target::Entry(1)));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn double_click_folder_navigates_into_it() {
        let d = tmp("dclick");
        fs::create_dir(d.join("sub")).unwrap();
        fs::write(d.join("sub/inner.txt"), b"x").unwrap();
        let mut fm = FileManager::new(d.clone(), BTreeMap::new());
        fm.set_view(ViewMode::List); // 1-per-row; "sub" is the first (dirs-first) entry
        let _ = fm.render(80, 24);
        let entry0 = crate::geometry::Point::new(SIDEBAR_W + 2, LIST_TOP);
        assert!(fm.double_click(entry0, 80, 24));
        assert_eq!(fm.cwd(), d.join("sub"));
        let _ = fs::remove_dir_all(&d);
    }

    /// hit_test must return exactly the entry whose tile `icon_tile_rect`
    /// (the geometry the Icon-view render uses) places under the click — the
    /// repo's "render and hit-test share the same rect math" convention,
    /// verified against the *enlarged* (desktop-proportioned) tile now that
    /// TILE_H > 1.
    #[test]
    fn icon_hit_test_matches_the_tile_render_computes() {
        let d = tmp("tilegeo");
        for n in ["a", "b", "c", "d", "e"] { fs::write(d.join(n), b"").unwrap(); }
        let mut fm = FileManager::new(d.clone(), BTreeMap::new());
        fm.set_view(ViewMode::Icon);
        let (w, h) = (80, 24);
        let _ = fm.render(w, h); // populates cols_per_row from the real layout
        let cols = fm.cols_per_row.get().max(1);
        let top = fm.content_top();
        assert_eq!(fm.entries().len(), 5);
        for i in 0..fm.entries().len() {
            let tile = icon_tile_rect(SIDEBAR_W, top, cols, i);
            // Any point inside the tile — including its label row, the last
            // of the TILE_H rows — must hit this entry, not a neighbor.
            let p = crate::geometry::Point::new(tile.x + 1, tile.y + TILE_H - 1);
            assert_eq!(fm.hit_test(p, w, h), Some(Target::Entry(i)), "entry {i} tile {tile:?}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    /// The old 1-row-tall thumbnail placement was the bug: with the enlarged
    /// tile, the placed rect must span the multi-row icon area (`TILE_H - 1`
    /// rows), sitting entirely inside the tile it belongs to.
    #[test]
    fn thumbnail_placement_spans_multiple_rows_within_its_tile() {
        let d = tmp("thumbrows");
        fs::write(d.join("pic.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        let mut fm = FileManager::new(d.clone(), BTreeMap::new());
        let idx = fm.thumbnail_requests()[0].0;
        fm.set_thumb(idx, 999);
        let content = crate::geometry::Rect::new(0, 0, 80, 24);
        let places = fm.thumbnail_placements(content, true);
        assert_eq!(places.len(), 1);
        let r = places[0].rect;
        assert_eq!(r.h, (TILE_H - 1).max(1), "icon area is TILE_H - 1 rows tall, not 1");
        assert!(r.h > 1, "must be multi-row, not the old 1-row blob");

        let top = fm.content_top();
        let area_w = (content.w - SIDEBAR_W).max(1); // preview closed by default
        let cols = icon_cols(area_w);
        let tile = icon_tile_rect(SIDEBAR_W, top, cols, idx);
        assert!(r.x >= tile.x && r.x + r.w <= tile.x + TILE_W, "placement must stay inside the tile horizontally");
        assert!(r.y >= tile.y && r.y + r.h <= tile.y + TILE_H, "placement must stay inside the tile vertically");
        let _ = fs::remove_dir_all(&d);
    }

    /// The keyboard-invoked context menu anchors at the focused entry's tile
    /// (Icon view), matching the same `icon_tile_rect` render/hit_test use —
    /// not some fixed/centered position.
    #[test]
    fn begin_context_anchors_at_the_focused_tile_in_icon_view() {
        let d = tmp("ctxkbd");
        for n in ["a", "b", "c"] { fs::write(d.join(n), b"").unwrap(); }
        let mut fm = FileManager::new(d.clone(), BTreeMap::new());
        fm.set_view(ViewMode::Icon);
        let _ = fm.render(80, 24); // establishes cols_per_row
        fm.move_cursor(1, 0); // cursor -> entry 1
        fm.begin_context();
        let cols = fm.cols_per_row.get().max(1);
        let top = fm.content_top();
        let expected = icon_tile_rect(SIDEBAR_W, top, cols, 1);
        match fm.overlay() {
            Some(Overlay::Context { idx, at, .. }) => {
                assert_eq!(*idx, 1);
                assert_eq!(at.x, expected.x);
                assert_eq!(at.y, expected.y);
            }
            other => panic!("expected a Context overlay, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&d);
    }
}
