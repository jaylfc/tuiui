//! The menubar power menu: the "host ▾" button at the top-right opens a small
//! dropdown (Exit / Restart / Shutdown / Systems); each power action opens a
//! modal confirmation dialog before it fires, and Systems cascades a submenu of
//! saved machines (local + remotes + "Add Remote…", which opens a form).
//!
//! The widget is pure UI state + geometry — it never touches the session. A
//! click that confirms an action is reported back as a [`PowerOutcome`] for the
//! session to carry out.

use crate::buffer::CellBuffer;
use crate::cell::Cell;
use crate::compositor::Layer;
use crate::geometry::{Point, Rect};
use crate::systems::{RemoteSystem, SwitchSpec};

/// One item in the power dropdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    /// Detach the client; the daemon and all apps keep running in the background.
    Exit,
    /// Reload the frontend (restart the UI) while apps keep running in the apphost.
    Restart,
    /// Stop tuiui entirely (daemon exits, every app is killed).
    Shutdown,
}

impl PowerAction {
    fn label(self) -> &'static str {
        match self {
            PowerAction::Exit => "Exit",
            PowerAction::Restart => "Restart",
            PowerAction::Shutdown => "Shutdown",
        }
    }
}

/// The confirmable dropdown items, top to bottom (Systems is appended below).
const ITEMS: [PowerAction; 3] = [PowerAction::Exit, PowerAction::Restart, PowerAction::Shutdown];

/// The "Systems ▸" row index (just below the power actions).
const SYSTEMS_ROW: usize = ITEMS.len();

/// Theme choices offered in the Add Remote form: the remote's own default, then
/// the built-in presets.
fn theme_choices() -> Vec<&'static str> {
    let mut v = vec!["default"];
    v.extend_from_slice(crate::theme::PRESETS);
    v
}

/// What the session should do after a confirmed power-menu click.
#[derive(Debug, Clone, PartialEq)]
pub enum PowerOutcome {
    /// Detach the client, leaving the daemon + apps alive (Exit).
    Detach,
    /// Reload the frontend only — apps stay alive in the apphost.
    Reload,
    /// Full shutdown — daemon exits, apps killed.
    Shutdown,
    /// Switch the client to a saved system over ssh.
    Switch(SwitchSpec),
    /// Save a new system and switch to it with first-time setup (key transfer +
    /// remote install). The password is for setup only and is never persisted.
    AddAndConnect { system: RemoteSystem, password: Option<String> },
    /// Remove a saved system (by name). When `revoke` is `Some`, also strip this
    /// machine's SSH key from that system's remote `authorized_keys` (best-effort
    /// — the inverse of the key copy that adding it performed).
    Forget { name: String, revoke: Option<RemoteSystem> },
    /// Keep whether a saved system is always connected to with ssh.
    SshOnly { name: String, host: String, port: Option<u16>, ssh_only: bool },
}

/// Result of routing a click into an open power menu. While the menu is open it
/// is modal, so every click is `Consumed` unless it confirms an action.
#[derive(Debug, Clone, PartialEq)]
pub enum PowerClick {
    /// The click changed menu state or dismissed it; nothing else to do.
    Consumed,
    /// A confirmed action should fire.
    Act(PowerOutcome),
}

/// The Add Remote form state: four fields + Cancel/Connect buttons.
#[derive(Default)]
pub struct AddForm {
    /// Focused field: 0 = Name, 1 = SSH, 2 = Password, 3 = Theme.
    field: usize,
    name: String,
    ssh: String,
    password: String,
    /// Index into [`theme_choices`].
    theme_idx: usize,
}

const FORM_FIELDS: usize = 4;

/// The "forget a system" confirmation, with an opt-in to also revoke this
/// machine's SSH key on that remote.
struct ForgetConfirm {
    sys: RemoteSystem,
    /// Whether to also strip our key from the remote's `authorized_keys`.
    revoke: bool,
}

/// The "how to connect" dialog of a saved system.
struct LinkDialog {
    sys: RemoteSystem,
    /// The checkbox; `sys` keeps what is saved.
    ssh_only: bool,
}

impl AddForm {
    /// Build the system + setup password from the form, if it is valid (the SSH
    /// target is the only required field; the name defaults to the host).
    fn commit(&self) -> Option<PowerOutcome> {
        let ssh = self.ssh.trim();
        let (host, port) = crate::systems::parse_target(ssh);
        if !crate::systems::is_target(&host) {
            return None;
        }
        let name = if self.name.trim().is_empty() {
            host.rsplit('@').next().unwrap_or(&host).to_string()
        } else {
            self.name.trim().to_string()
        };
        let theme = (self.theme_idx > 0).then(|| theme_choices()[self.theme_idx].to_string());
        let password = (!self.password.is_empty()).then(|| self.password.clone());
        Some(PowerOutcome::AddAndConnect {
            system: RemoteSystem { name, host, port, theme, ssh_only: false },
            password,
        })
    }
}

/// Menubar power-button state machine: a dropdown that can raise a Systems
/// submenu, an Add Remote form, or a modal confirmation dialog over itself.
#[derive(Default)]
pub struct PowerMenu {
    open: bool,
    confirm: Option<PowerAction>,
    /// The confirm dialog's action button is selected. Off when it opens: Enter
    /// alone changes nothing.
    confirm_yes: bool,
    /// The "forget this system?" dialog (with the optional key-revoke toggle).
    forget: Option<ForgetConfirm>,
    /// The "how to connect to this system" dialog.
    link: Option<LinkDialog>,
    systems_open: bool,
    form: Option<AddForm>,
}

// ── Geometry (shared by render + hit-test so they can never drift) ──────────────

/// The dropdown panel, anchored just under the top-right "host" button.
fn dropdown_rect(w: i32) -> Rect {
    let box_w = 16;
    let box_h = ITEMS.len() as i32 + 1 + 2; // +1 Systems row, +2 border rows
    // The power button is right-aligned, so its right edge is the screen edge;
    // right-align the panel to it (no need to know the button's label width).
    let x = (w - box_w).max(0);
    Rect::new(x, 1, box_w, box_h)
}

/// Screen rect of dropdown row `i` (the clickable row); row [`SYSTEMS_ROW`] is
/// the Systems entry.
fn item_rect(w: i32, i: usize) -> Rect {
    let d = dropdown_rect(w);
    Rect::new(d.x + 1, d.y + 1 + i as i32, d.w - 2, 1)
}

/// The Systems submenu panel, cascading left from the dropdown's Systems row.
fn systems_rect(w: i32, n_systems: usize) -> Rect {
    let box_w = 30;
    let rows = n_systems as i32 + 2; // Local + systems + Add Remote…
    let box_h = rows + 2; // border rows
    let d = dropdown_rect(w);
    let x = (d.x - box_w + 1).max(0);
    Rect::new(x, item_rect(w, SYSTEMS_ROW).y, box_w, box_h)
}

/// Screen rect of submenu row `i`: 0 = Local, 1..=n = saved systems,
/// n+1 = "Add Remote…".
fn systems_row_rect(w: i32, n_systems: usize, i: usize) -> Rect {
    let s = systems_rect(w, n_systems);
    Rect::new(s.x + 1, s.y + 1 + i as i32, s.w - 2, 1)
}

/// The ✕ (forget) hot-zone at the right end of saved-system row `i` (1-based
/// within the submenu rows).
fn forget_rect(w: i32, n_systems: usize, i: usize) -> Rect {
    let r = systems_row_rect(w, n_systems, i);
    Rect::new(r.x + r.w - 2, r.y, 2, 1)
}

/// The ⚙ (how to connect) hot-zone, left of the ✕.
fn link_rect(w: i32, n_systems: usize, i: usize) -> Rect {
    let x = forget_rect(w, n_systems, i);
    Rect::new(x.x - 2, x.y, 2, 1)
}

/// The centered "how to connect" dialog.
fn link_dialog_rect(w: i32, h: i32) -> Rect {
    let box_w = 56.min((w - 2).max(24));
    let box_h = 10.min(h.max(8));
    Rect::new((w - box_w) / 2, ((h - box_h) / 2).max(0), box_w, box_h)
}

/// The clickable `[ ] Always use ssh` row.
fn link_checkbox_rect(w: i32, h: i32) -> Rect {
    let d = link_dialog_rect(w, h);
    Rect::new(d.x + 2, d.y + 3, d.w - 4, 1)
}

/// The clickable "Install mosh and connect" row, if there is one free above the
/// buttons.
fn link_install_rect(w: i32, h: i32) -> Option<Rect> {
    let d = link_dialog_rect(w, h);
    (d.h > 8).then(|| Rect::new(d.x + 2, d.y + 6, INSTALL_MOSH.chars().count() as i32, 1))
}

const INSTALL_MOSH: &str = "Install mosh and connect…";

/// Screen rects of that dialog's `(Cancel, Save)` buttons.
fn link_buttons(w: i32, h: i32) -> (Rect, Rect) {
    let d = link_dialog_rect(w, h);
    let by = d.y + d.h - 2;
    (Rect::new(d.x + 2, by, 10, 1), Rect::new(d.x + d.w - 12, by, 10, 1))
}

/// The centered Add Remote form box.
fn form_rect(w: i32, h: i32) -> Rect {
    let box_w = 46.min((w - 2).max(24));
    let box_h = 12.min((h - 1).max(8));
    Rect::new((w - box_w) / 2, ((h - box_h) / 2).max(0), box_w, box_h)
}

/// Screen rect of form field `i`'s value box (the clickable/typing area).
fn form_field_rect(w: i32, h: i32, i: usize) -> Rect {
    let f = form_rect(w, h);
    Rect::new(f.x + 12, f.y + 2 + i as i32, f.w - 14, 1)
}

/// `(Cancel, the other)` at the two ends of the button row of dialog `d`, 10 and
/// `yes_w` columns wide. Both get shorter where they would touch, so that a
/// click on one is never one on the other.
fn button_pair(d: Rect, yes_w: i32) -> (Rect, Rect) {
    let (no_w, yes_w) = if d.w - 4 > 10 + yes_w { (10, yes_w) } else { (6, 9) };
    let y = d.y + d.h - 2;
    (Rect::new(d.x + 2, y, no_w, 1), Rect::new(d.x + d.w - 2 - yes_w, y, yes_w, 1))
}

/// Screen rects of the form's `(Cancel, Connect)` buttons.
fn form_buttons(w: i32, h: i32) -> (Rect, Rect) {
    button_pair(form_rect(w, h), 13)
}

/// The centered confirmation dialog box.
fn dialog_rect(w: i32, h: i32) -> Rect {
    let box_w = 52.min((w - 2).max(20));
    let box_h = 7.min((h - 1).max(5));
    Rect::new((w - box_w) / 2, ((h - box_h) / 2).max(0), box_w, box_h)
}

/// Screen rects of the dialog's `(Cancel, Confirm)` buttons.
fn dialog_buttons(w: i32, h: i32) -> (Rect, Rect) {
    button_pair(dialog_rect(w, h), 14)
}

/// The centered "forget a system" dialog — a touch taller than the power
/// confirm to fit the revoke-key checkbox row.
fn forget_dialog_rect(w: i32, h: i32) -> Rect {
    let box_w = 56.min((w - 2).max(24));
    let box_h = 9.min((h - 1).max(7));
    Rect::new((w - box_w) / 2, ((h - box_h) / 2).max(0), box_w, box_h)
}

/// The clickable `[ ] Also revoke …` checkbox row inside the forget dialog.
fn forget_checkbox_rect(w: i32, h: i32) -> Rect {
    let d = forget_dialog_rect(w, h);
    Rect::new(d.x + 2, d.y + 3, d.w - 4, 1)
}

/// Screen rects of the forget dialog's `(Cancel, Remove)` buttons.
fn forget_buttons(w: i32, h: i32) -> (Rect, Rect) {
    button_pair(forget_dialog_rect(w, h), 14)
}

/// What confirming `action` does.
fn outcome(action: PowerAction) -> PowerOutcome {
    match action {
        PowerAction::Exit => PowerOutcome::Detach,
        PowerAction::Restart => PowerOutcome::Reload,
        PowerAction::Shutdown => PowerOutcome::Shutdown,
    }
}

impl PowerMenu {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the menu is showing anything (dropdown, submenu, form, or confirm
    /// dialog). When true the menu is modal and the session routes clicks to it.
    pub fn is_open(&self) -> bool {
        self.open || self.confirm.is_some() || self.forget.is_some() || self.link.is_some() || self.form.is_some()
    }

    /// Whether one of the Exit / Restart / Shut Down dialogs is showing.
    pub fn confirm_open(&self) -> bool {
        self.confirm.is_some()
    }

    /// Whether a dialog about one saved system is showing. Its keys are not for
    /// the app behind it.
    pub fn system_dialog_open(&self) -> bool {
        self.link.is_some() || self.forget.is_some()
    }

    /// Enter in such a dialog: save how to connect. Removing takes a click.
    pub fn system_dialog_enter(&mut self) -> Option<PowerOutcome> {
        let l = self.link.take()?;
        self.back_to_systems();
        Some(PowerOutcome::SshOnly { name: l.sys.name, host: l.sys.host, port: l.sys.port, ssh_only: l.ssh_only })
    }

    /// Leave such a dialog for the list of systems.
    pub fn back_to_systems(&mut self) {
        self.close();
        self.open = true;
        self.systems_open = true;
    }

    /// Show the Shut Down dialog, with Cancel selected.
    pub fn ask_shutdown(&mut self) {
        self.close();
        self.confirm = Some(PowerAction::Shutdown);
    }

    /// Select the dialog's other button.
    pub fn confirm_switch(&mut self) {
        self.confirm_yes = !self.confirm_yes;
    }

    /// Enter in the dialog: carry out the selected button and close it.
    pub fn confirm_key(&mut self) -> Option<PowerOutcome> {
        let action = self.confirm.filter(|_| self.confirm_yes);
        self.close();
        action.map(outcome)
    }

    /// Whether the Add Remote form is open (the client forwards typed chars).
    pub fn form_open(&self) -> bool {
        self.form.is_some()
    }

    /// Toggle the dropdown (the menubar button). If anything is open, close it.
    pub fn toggle(&mut self) {
        if self.is_open() {
            self.close();
        } else {
            self.open = true;
        }
    }

    /// Close everything.
    pub fn close(&mut self) {
        self.open = false;
        self.confirm = None;
        self.confirm_yes = false;
        self.forget = None;
        self.link = None;
        self.systems_open = false;
        self.form = None;
    }

    // ── Add Remote form input (keyboard path, driven via ClientMsg) ─────────────

    pub fn form_char(&mut self, c: char) {
        if let Some(f) = self.form.as_mut() {
            match f.field {
                0 => f.name.push(c),
                1 => f.ssh.push(c),
                2 => f.password.push(c),
                _ => {}
            }
        }
    }

    pub fn form_backspace(&mut self) {
        if let Some(f) = self.form.as_mut() {
            match f.field {
                0 => { f.name.pop(); }
                1 => { f.ssh.pop(); }
                2 => { f.password.pop(); }
                _ => {}
            }
        }
    }

    pub fn form_next(&mut self) {
        if let Some(f) = self.form.as_mut() {
            f.field = (f.field + 1) % FORM_FIELDS;
        }
    }

    pub fn form_prev(&mut self) {
        if let Some(f) = self.form.as_mut() {
            f.field = (f.field + FORM_FIELDS - 1) % FORM_FIELDS;
        }
    }

    /// Left/Right cycle the theme when that field is focused.
    pub fn form_left(&mut self) {
        if let Some(f) = self.form.as_mut() {
            if f.field == 3 {
                let n = theme_choices().len();
                f.theme_idx = (f.theme_idx + n - 1) % n;
            }
        }
    }

    pub fn form_right(&mut self) {
        if let Some(f) = self.form.as_mut() {
            if f.field == 3 {
                f.theme_idx = (f.theme_idx + 1) % theme_choices().len();
            }
        }
    }

    /// Enter: advance through the fields, submitting from the last one (or from
    /// the SSH field when it already has a target and the name is set).
    pub fn form_commit(&mut self) -> PowerClick {
        let Some(f) = self.form.as_ref() else { return PowerClick::Consumed };
        if f.field + 1 < FORM_FIELDS {
            self.form_next();
            return PowerClick::Consumed;
        }
        match f.commit() {
            Some(outcome) => {
                self.close();
                PowerClick::Act(outcome)
            }
            None => PowerClick::Consumed,
        }
    }

    pub fn form_cancel(&mut self) {
        if self.form.take().is_some() {
            // Back to the Systems submenu so a typo isn't a full restart.
            self.open = true;
            self.systems_open = true;
        }
    }

    /// Route a click while the menu is open. Returns the action to fire, if any.
    pub fn on_click(&mut self, p: Point, w: i32, h: i32, systems: &[RemoteSystem]) -> PowerClick {
        // The Add Remote form is modal on top of everything — handle it first.
        if let Some(form) = self.form.as_mut() {
            let (cancel, connect) = form_buttons(w, h);
            if connect.contains(p) {
                if let Some(outcome) = form.commit() {
                    self.close();
                    return PowerClick::Act(outcome);
                }
                return PowerClick::Consumed;
            }
            if cancel.contains(p) {
                self.form_cancel();
                return PowerClick::Consumed;
            }
            for i in 0..FORM_FIELDS {
                if form_field_rect(w, h, i).contains(p) {
                    if form.field == 3 && i == 3 {
                        // Clicking the focused theme row cycles forward.
                        form.theme_idx = (form.theme_idx + 1) % theme_choices().len();
                    }
                    form.field = i;
                    return PowerClick::Consumed;
                }
            }
            if !form_rect(w, h).contains(p) {
                self.close();
            }
            return PowerClick::Consumed;
        }

        // The forget dialog is modal on top of the Systems submenu.
        if let Some(fc) = self.forget.as_mut() {
            let (cancel, remove) = forget_buttons(w, h);
            if forget_checkbox_rect(w, h).contains(p) {
                fc.revoke = !fc.revoke;
                return PowerClick::Consumed;
            }
            if remove.contains(p) {
                let name = fc.sys.name.clone();
                let revoke = fc.revoke.then(|| fc.sys.clone());
                self.close();
                return PowerClick::Act(PowerOutcome::Forget { name, revoke });
            }
            if cancel.contains(p) {
                // Back to the Systems submenu so a mis-click isn't a dead end.
                self.back_to_systems();
                return PowerClick::Consumed;
            }
            if !forget_dialog_rect(w, h).contains(p) {
                self.close();
            }
            return PowerClick::Consumed;
        }

        // So is the one about how to connect.
        if let Some(l) = self.link.as_mut() {
            let (cancel, save) = link_buttons(w, h);
            if link_checkbox_rect(w, h).contains(p) {
                l.ssh_only = !l.ssh_only;
                return PowerClick::Consumed;
            }
            if !l.ssh_only && link_install_rect(w, h).is_some_and(|r| r.contains(p)) {
                let spec = SwitchSpec { ssh_only: false, offer_mosh: true, ..SwitchSpec::connect(&l.sys) };
                self.close();
                return PowerClick::Act(PowerOutcome::Switch(spec));
            }
            if save.contains(p) {
                return self.system_dialog_enter().map_or(PowerClick::Consumed, PowerClick::Act);
            }
            if cancel.contains(p) {
                self.back_to_systems();
                return PowerClick::Consumed;
            }
            if !link_dialog_rect(w, h).contains(p) {
                self.close();
            }
            return PowerClick::Consumed;
        }

        // The confirm dialog is modal on top of the dropdown.
        if let Some(action) = self.confirm {
            let (cancel, confirm) = dialog_buttons(w, h);
            if confirm.contains(p) {
                self.close();
                return PowerClick::Act(outcome(action));
            }
            if cancel.contains(p) {
                // Back to the dropdown so the user can pick again.
                self.confirm = None;
                self.confirm_yes = false;
                self.open = true;
                return PowerClick::Consumed;
            }
            // A click outside the modal dismisses everything; inside is ignored.
            if !dialog_rect(w, h).contains(p) {
                self.close();
            }
            return PowerClick::Consumed;
        }

        // The Systems submenu (cascaded next to the dropdown).
        if self.systems_open {
            let n = systems.len();
            // Local row: we're already here — just close the menu.
            if systems_row_rect(w, n, 0).contains(p) {
                self.close();
                return PowerClick::Consumed;
            }
            for (i, sys) in systems.iter().enumerate() {
                let row = i + 1;
                if forget_rect(w, n, row).contains(p) {
                    // The ✕ no longer removes instantly: open a confirm with the
                    // optional "also revoke my key on the remote" toggle.
                    self.forget = Some(ForgetConfirm { sys: sys.clone(), revoke: false });
                    self.open = false;
                    self.systems_open = false;
                    return PowerClick::Consumed;
                }
                if link_rect(w, n, row).contains(p) {
                    self.link = Some(LinkDialog { sys: sys.clone(), ssh_only: sys.ssh_only });
                    self.open = false;
                    self.systems_open = false;
                    return PowerClick::Consumed;
                }
                if systems_row_rect(w, n, row).contains(p) {
                    self.close();
                    return PowerClick::Act(PowerOutcome::Switch(SwitchSpec::connect(sys)));
                }
            }
            if systems_row_rect(w, n, n + 1).contains(p) {
                // "Add Remote…" opens the form (modal).
                self.open = false;
                self.systems_open = false;
                self.form = Some(AddForm::default());
                return PowerClick::Consumed;
            }
            if systems_rect(w, n).contains(p) {
                return PowerClick::Consumed;
            }
            if item_rect(w, SYSTEMS_ROW).contains(p) {
                self.systems_open = false;
                return PowerClick::Consumed;
            }
            // Fall through: a click on the dropdown itself keeps routing below;
            // anywhere else closes everything.
            if !dropdown_rect(w).contains(p) {
                self.close();
                return PowerClick::Consumed;
            }
            self.systems_open = false;
        }

        if self.open {
            for (i, action) in ITEMS.iter().enumerate() {
                if item_rect(w, i).contains(p) {
                    self.confirm = Some(*action);
                    self.open = false;
                    self.systems_open = false;
                    return PowerClick::Consumed;
                }
            }
            if item_rect(w, SYSTEMS_ROW).contains(p) {
                self.systems_open = !self.systems_open;
                return PowerClick::Consumed;
            }
            if !dropdown_rect(w).contains(p) {
                self.close();
            }
            return PowerClick::Consumed;
        }

        PowerClick::Consumed
    }

    /// Compositor layers for whatever is open (empty when closed). The form and
    /// dialog sit above the dropdown and all other chrome. `online` carries the
    /// poller's reachability probe per system name (absent = not probed yet).
    pub fn render(&self, w: i32, h: i32, systems: &[RemoteSystem], online: &[(String, bool)]) -> Vec<Layer> {
        let t = crate::theme::current();
        let mut layers = Vec::new();

        if self.open {
            let d = dropdown_rect(w);
            let mut buf = CellBuffer::new(d.w, d.h);
            fill_panel(&mut buf, d.w, d.h);
            for (i, action) in ITEMS.iter().enumerate() {
                buf.write_str(1, 1 + i as i32, &format!(" {}", action.label()), t.text, t.window_bg);
            }
            let sys_bg = if self.systems_open { t.active_bg } else { t.window_bg };
            let label = format!("{:<width$}", " Systems", width = (d.w - 2) as usize);
            buf.write_str(1, 1 + SYSTEMS_ROW as i32, &label, t.text, sys_bg);
            buf.write_str(d.w - 3, 1 + SYSTEMS_ROW as i32, "◂", t.accent, sys_bg);
            layers.push(Layer { z: 5200, origin: Point::new(d.x, d.y), buf, opacity: 1.0, scissor: None });
        }

        if self.open && self.systems_open {
            let n = systems.len();
            let s = systems_rect(w, n);
            let mut buf = CellBuffer::new(s.w, s.h);
            fill_panel(&mut buf, s.w, s.h);
            buf.write_str(1, 1, " ● Local (this machine)", t.text, t.window_bg);
            for (i, sys) in systems.iter().enumerate() {
                let y = 2 + i as i32;
                // Reachability dot from the poller's ssh-port probe.
                let status = online.iter().find(|(n, _)| *n == sys.name).map(|(_, up)| *up);
                let (dot, dot_fg) = match status {
                    Some(true) => ("●", t.accent),
                    Some(false) => ("○", t.dim),
                    None => ("·", t.dim),
                };
                buf.write_str(1, y, &format!(" {dot}"), dot_fg, t.window_bg);
                let theme_tag = sys.theme.as_deref().map(|th| format!("  {th}")).unwrap_or_default();
                let label: String = format!("{}{}", sys.name, theme_tag)
                    .chars()
                    .take((s.w - 10) as usize)
                    .collect();
                buf.write_str(4, y, &label, t.text, t.window_bg);
                buf.write_str(s.w - 5, y, "⚙", t.dim, t.window_bg);
                buf.write_str(s.w - 3, y, "✕", t.close_fg, t.window_bg);
            }
            buf.write_str(1, 2 + n as i32, " + Add Remote…", t.accent, t.window_bg);
            layers.push(Layer { z: 5300, origin: Point::new(s.x, s.y), buf, opacity: 1.0, scissor: None });
        }

        if let Some(form) = &self.form {
            let f = form_rect(w, h);
            let mut buf = CellBuffer::new(f.w, f.h);
            buf.fill(Cell { ch: ' ', fg: t.text, bg: t.window_bg, attrs: Default::default() });
            // Title bar.
            for x in 0..f.w {
                buf.set(x, 0, Cell { ch: ' ', fg: t.title_fg, bg: t.title_focus, attrs: Default::default() });
            }
            buf.write_str(2, 0, " Add Remote System ", t.title_fg, t.title_focus);
            let b = |ch: char| Cell { ch, fg: t.border, bg: t.window_bg, attrs: Default::default() };
            for y in 1..f.h {
                buf.set(0, y, b('│'));
                buf.set(f.w - 1, y, b('│'));
            }
            for x in 0..f.w {
                buf.set(x, f.h - 1, b('─'));
            }
            buf.set(0, f.h - 1, b('╰'));
            buf.set(f.w - 1, f.h - 1, b('╯'));

            let masked: String = "•".repeat(form.password.chars().count());
            let theme = theme_choices()[form.theme_idx];
            let rows: [(usize, &str, String); 4] = [
                (0, "Name", form.name.clone()),
                (1, "SSH", if form.ssh.is_empty() && form.field != 1 { "user@host[:port]".into() } else { form.ssh.clone() }),
                (2, "Password", masked),
                (3, "Theme", format!("◂ {theme} ▸")),
            ];
            for (i, label, value) in rows {
                let fr = form_field_rect(w, h, i);
                let (ly, lx) = (fr.y - f.y, 2);
                buf.write_str(lx, ly, label, t.dim, t.window_bg);
                let bg = if form.field == i { t.active_bg } else { t.window_bg };
                let fg = if i == 1 && form.ssh.is_empty() && form.field != 1 { t.dim } else { t.text };
                let padded = format!("{:<width$}", format!(" {value}"), width = fr.w as usize);
                let clipped: String = padded.chars().take(fr.w as usize).collect();
                buf.write_str(fr.x - f.x, ly, &clipped, fg, bg);
            }
            buf.write_str(2, f.h - 4, "Password is for the first-time key copy only;", t.dim, t.window_bg);
            buf.write_str(2, f.h - 3, "it is never saved.", t.dim, t.window_bg);

            let (cancel, connect) = form_buttons(w, h);
            let cancel_s = format!("{:^width$}", "Cancel", width = cancel.w as usize);
            buf.write_str(cancel.x - f.x, cancel.y - f.y, &cancel_s, t.text, t.active_bg);
            let connect_s = format!("{:^width$}", "Connect", width = connect.w as usize);
            buf.write_str(connect.x - f.x, connect.y - f.y, &connect_s, t.close_fg, t.accent);
            layers.push(Layer { z: 6000, origin: Point::new(f.x, f.y), buf, opacity: 1.0, scissor: None });
        }

        if let Some(action) = self.confirm {
            let d = dialog_rect(w, h);
            let mut buf = CellBuffer::new(d.w, d.h);
            buf.fill(Cell { ch: ' ', fg: t.text, bg: t.window_bg, attrs: Default::default() });
            // Title bar.
            for x in 0..d.w {
                buf.set(x, 0, Cell { ch: ' ', fg: t.title_fg, bg: t.title_focus, attrs: Default::default() });
            }
            buf.write_str(2, 0, " tuiui ", t.title_fg, t.title_focus);
            // Border.
            let b = |ch: char| Cell { ch, fg: t.border, bg: t.window_bg, attrs: Default::default() };
            for y in 1..d.h {
                buf.set(0, y, b('│'));
                buf.set(d.w - 1, y, b('│'));
            }
            for x in 0..d.w {
                buf.set(x, d.h - 1, b('─'));
            }
            buf.set(0, d.h - 1, b('╰'));
            buf.set(d.w - 1, d.h - 1, b('╯'));
            // Message + confirm-button label.
            let (msg, confirm_label) = match action {
                PowerAction::Exit => ("Exit tuiui? Apps keep running in the background.", "Exit"),
                PowerAction::Restart => ("Restart tuiui? The UI reloads; your apps keep running.", "Restart"),
                PowerAction::Shutdown => ("Shut down tuiui? All running apps will close.", "Shut Down"),
            };
            buf.write_str(2, 2, msg, t.text, t.window_bg);
            // Buttons (local coords; pad the labels to fill their hit rects).
            let (cancel, confirm) = dialog_buttons(w, h);
            let cancel_s = format!("{:^width$}", "Cancel", width = cancel.w as usize);
            let picked = t.picked_button();
            let (cancel_c, confirm_c) = if self.confirm_yes { ((t.text, t.active_bg), picked) } else { (picked, (t.close_fg, t.active_bg)) };
            buf.write_str(cancel.x - d.x, cancel.y - d.y, &cancel_s, cancel_c.0, cancel_c.1);
            let confirm_s = format!("{:^width$}", confirm_label, width = confirm.w as usize);
            buf.write_str(confirm.x - d.x, confirm.y - d.y, &confirm_s, confirm_c.0, confirm_c.1);
            layers.push(Layer { z: 6000, origin: Point::new(d.x, d.y), buf, opacity: 1.0, scissor: None });
        }

        if let Some(l) = &self.link {
            let d = link_dialog_rect(w, h);
            let mut buf = CellBuffer::new(d.w, d.h);
            fill_dialog(&mut buf, d.w, d.h);
            let fit = |s: &str| -> String { s.chars().take((d.w - 4) as usize).collect() };
            buf.write_str(2, 2, &fit(&format!("Connecting to “{}”", l.sys.name)), t.text, t.window_bg);
            let cb = link_checkbox_rect(w, h);
            let (mark, fg) = if l.ssh_only { ("▣", t.accent) } else { ("☐", t.text) };
            buf.write_str(cb.x - d.x, cb.y - d.y, &fit(&format!("{mark} Always use ssh (mosh shows no pictures)")), fg, t.window_bg);
            let what = if l.ssh_only { "Pictures work, but a network drop disconnects." } else { "mosh is used when both machines have it." };
            buf.write_str(2, 4, &fit(&format!("  {what}")), t.dim, t.window_bg);
            if let Some(i) = link_install_rect(w, h).filter(|_| !l.ssh_only) {
                buf.write_str(i.x - d.x, i.y - d.y, &fit(INSTALL_MOSH), t.accent, t.window_bg);
            }
            let (cancel, save) = link_buttons(w, h);
            buf.write_str(cancel.x - d.x, cancel.y - d.y, &format!("{:^width$}", "Cancel", width = cancel.w as usize), t.text, t.active_bg);
            buf.write_str(save.x - d.x, save.y - d.y, &format!("{:^width$}", "Save", width = save.w as usize), t.desktop_bg, t.accent);
            layers.push(Layer { z: 6000, origin: Point::new(d.x, d.y), buf, opacity: 1.0, scissor: None });
        }

        if let Some(fc) = &self.forget {
            let d = forget_dialog_rect(w, h);
            let mut buf = CellBuffer::new(d.w, d.h);
            buf.fill(Cell { ch: ' ', fg: t.text, bg: t.window_bg, attrs: Default::default() });
            // Title bar.
            for x in 0..d.w {
                buf.set(x, 0, Cell { ch: ' ', fg: t.title_fg, bg: t.title_focus, attrs: Default::default() });
            }
            buf.write_str(2, 0, " tuiui ", t.title_fg, t.title_focus);
            // Border.
            let b = |ch: char| Cell { ch, fg: t.border, bg: t.window_bg, attrs: Default::default() };
            for y in 1..d.h {
                buf.set(0, y, b('│'));
                buf.set(d.w - 1, y, b('│'));
            }
            for x in 0..d.w {
                buf.set(x, d.h - 1, b('─'));
            }
            buf.set(0, d.h - 1, b('╰'));
            buf.set(d.w - 1, d.h - 1, b('╯'));
            // Message.
            let msg: String = format!("Remove “{}”?", fc.sys.name)
                .chars()
                .take((d.w - 4) as usize)
                .collect();
            buf.write_str(2, 2, &msg, t.text, t.window_bg);
            // Revoke-key checkbox (opt-in; off by default).
            let cb = forget_checkbox_rect(w, h);
            let mark = if fc.revoke { "▣" } else { "☐" };
            let cb_fg = if fc.revoke { t.accent } else { t.dim };
            let label: String = format!("{mark} Also revoke this PC's key on {}", fc.sys.host)
                .chars()
                .take(cb.w as usize)
                .collect();
            buf.write_str(cb.x - d.x, cb.y - d.y, &label, cb_fg, t.window_bg);
            // Buttons.
            let (cancel, remove) = forget_buttons(w, h);
            let cancel_s = format!("{:^width$}", "Cancel", width = cancel.w as usize);
            buf.write_str(cancel.x - d.x, cancel.y - d.y, &cancel_s, t.text, t.active_bg);
            let remove_s = format!("{:^width$}", "Remove", width = remove.w as usize);
            buf.write_str(remove.x - d.x, remove.y - d.y, &remove_s, t.close_fg, t.accent);
            layers.push(Layer { z: 6000, origin: Point::new(d.x, d.y), buf, opacity: 1.0, scissor: None });
        }

        layers
    }
}

/// Fill a buffer with an empty dialog: background, title bar and border.
fn fill_dialog(buf: &mut CellBuffer, w: i32, h: i32) {
    let t = crate::theme::current();
    fill_panel(buf, w, h);
    for x in 0..w {
        buf.set(x, 0, Cell { ch: ' ', fg: t.title_fg, bg: t.title_focus, attrs: Default::default() });
    }
    buf.write_str(2, 0, " tuiui ", t.title_fg, t.title_focus);
}

/// Fill a buffer with the window background and a rounded border.
fn fill_panel(buf: &mut CellBuffer, w: i32, h: i32) {
    let t = crate::theme::current();
    buf.fill(Cell { ch: ' ', fg: t.text, bg: t.window_bg, attrs: Default::default() });
    let b = |ch: char| Cell { ch, fg: t.border, bg: t.window_bg, attrs: Default::default() };
    for x in 0..w {
        buf.set(x, 0, b('─'));
        buf.set(x, h - 1, b('─'));
    }
    for y in 0..h {
        buf.set(0, y, b('│'));
        buf.set(w - 1, y, b('│'));
    }
    buf.set(0, 0, b('╭'));
    buf.set(w - 1, 0, b('╮'));
    buf.set(0, h - 1, b('╰'));
    buf.set(w - 1, h - 1, b('╯'));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn center(r: Rect) -> Point {
        Point::new(r.x + r.w / 2, r.y + r.h / 2)
    }

    fn no_systems() -> Vec<RemoteSystem> {
        Vec::new()
    }

    fn one_system() -> Vec<RemoteSystem> {
        vec![RemoteSystem { name: "pi".into(), host: "pi@10.0.0.2".into(), port: None, theme: Some("nord".into()), ssh_only: false }]
    }

    #[test]
    fn cancel_is_never_the_other_button_on_a_narrow_screen() {
        for w in 16..90 {
            for (what, d, (no, yes)) in [
                ("power", dialog_rect(w, 30), dialog_buttons(w, 30)),
                ("forget", forget_dialog_rect(w, 30), forget_buttons(w, 30)),
                ("form", form_rect(w, 30), form_buttons(w, 30)),
                ("link", link_dialog_rect(w, 30), link_buttons(w, 30)),
            ] {
                assert!(no.x + no.w <= yes.x, "{what}, {w} columns: {no:?} {yes:?}");
                assert!(no.x > d.x && yes.x + yes.w < d.x + d.w && no.w >= 6, "{what}, {w} columns: {no:?} {yes:?} in {d:?}");
            }
        }
    }

    #[test]
    fn toggle_opens_and_closes() {
        let mut m = PowerMenu::new();
        assert!(!m.is_open());
        m.toggle();
        assert!(m.is_open());
        m.toggle();
        assert!(!m.is_open());
    }

    #[test]
    fn exit_then_confirm_detaches() {
        let (w, h) = (120, 40);
        let s = no_systems();
        let mut m = PowerMenu::new();
        m.toggle();
        assert_eq!(m.on_click(center(item_rect(w, 0)), w, h, &s), PowerClick::Consumed);
        assert!(m.confirm.is_some());
        let (_, confirm) = dialog_buttons(w, h);
        assert_eq!(m.on_click(center(confirm), w, h, &s), PowerClick::Act(PowerOutcome::Detach));
        assert!(!m.is_open());
    }

    #[test]
    fn shutdown_then_confirm_shuts_down() {
        let (w, h) = (120, 40);
        let s = no_systems();
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(center(item_rect(w, 2)), w, h, &s); // Shutdown is item 2
        let (_, confirm) = dialog_buttons(w, h);
        assert_eq!(m.on_click(center(confirm), w, h, &s), PowerClick::Act(PowerOutcome::Shutdown));
    }

    #[test]
    fn the_shutdown_question_starts_on_cancel() {
        let mut m = PowerMenu::new();
        m.ask_shutdown();
        assert!(m.is_open() && m.confirm_open());
        assert_eq!(m.confirm_key(), None, "Enter alone keeps everything running");
        assert!(!m.is_open());
        m.ask_shutdown();
        m.confirm_switch();
        assert_eq!(m.confirm_key(), Some(PowerOutcome::Shutdown));
        m.ask_shutdown();
        m.confirm_switch();
        m.close();
        m.ask_shutdown();
        assert_eq!(m.confirm_key(), None, "Cancel is selected again the next time");
    }

    #[test]
    fn the_button_enter_presses_stands_out_most() {
        let light = |c: crate::cell::Rgba| c.r as i32 * 3 + c.g as i32 * 6 + c.b as i32;
        for name in crate::theme::PRESETS {
            let t = crate::theme::Theme::named(name);
            let bright = light(t.picked_button().1) - light(t.window_bg);
            let other = light(t.active_bg) - light(t.window_bg);
            assert!(bright > other * 3 / 2, "{name}: selected {bright}, not selected {other}");
        }
        let (w, h) = (120, 40);
        let mut m = PowerMenu::new();
        m.ask_shutdown();
        for shut_down in [false, true] {
            let layers = m.render(w, h, &[], &[]);
            let l = layers.last().unwrap();
            let (cancel, confirm) = dialog_buttons(w, h);
            let bg = |r: Rect| l.buf.get(r.x - l.origin.x + 3, r.y - l.origin.y).unwrap().bg;
            let lit = crate::theme::current().picked_button().1;
            assert_eq!((bg(cancel) == lit, bg(confirm) == lit), (!shut_down, shut_down));
            m.confirm_switch();
        }
    }

    #[test]
    fn restart_then_confirm_reloads() {
        let (w, h) = (120, 40);
        let s = no_systems();
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(center(item_rect(w, 1)), w, h, &s); // Restart is item 1
        assert!(m.confirm.is_some(), "Restart now opens a confirm dialog");
        let (_, confirm) = dialog_buttons(w, h);
        assert_eq!(m.on_click(center(confirm), w, h, &s), PowerClick::Act(PowerOutcome::Reload));
    }

    #[test]
    fn cancel_returns_to_dropdown() {
        let (w, h) = (120, 40);
        let s = no_systems();
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(center(item_rect(w, 0)), w, h, &s); // Exit -> confirm
        let (cancel, _) = dialog_buttons(w, h);
        m.on_click(center(cancel), w, h, &s);
        assert!(m.confirm.is_none());
        assert!(m.open);
    }

    #[test]
    fn click_outside_dropdown_closes() {
        let (w, h) = (120, 40);
        let s = no_systems();
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(Point::new(1, 20), w, h, &s); // far from the top-right dropdown
        assert!(!m.is_open());
    }

    #[test]
    fn click_outside_dialog_dismisses_everything() {
        let (w, h) = (120, 40);
        let s = no_systems();
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(center(item_rect(w, 0)), w, h, &s); // open Exit confirm
        m.on_click(Point::new(1, 1), w, h, &s); // corner, outside the centered dialog
        assert!(!m.is_open());
    }

    #[test]
    fn systems_row_opens_submenu_and_saved_system_switches() {
        let (w, h) = (120, 40);
        let s = one_system();
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(center(item_rect(w, SYSTEMS_ROW)), w, h, &s);
        assert!(m.systems_open, "Systems row cascades the submenu");
        // Row 1 is the saved system (row 0 is Local). Click left of the ✕.
        let row = systems_row_rect(w, 1, 1);
        let click = Point::new(row.x + 1, row.y);
        match m.on_click(click, w, h, &s) {
            PowerClick::Act(PowerOutcome::Switch(spec)) => {
                assert_eq!(spec.host, "pi@10.0.0.2");
                assert_eq!(spec.theme.as_deref(), Some("nord"));
                assert!(!spec.setup, "saved systems switch without re-running setup");
            }
            other => panic!("expected a switch, got {other:?}"),
        }
        assert!(!m.is_open());
    }

    #[test]
    fn forget_x_confirms_then_removes_without_revoke_by_default() {
        let (w, h) = (120, 40);
        let s = one_system();
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(center(item_rect(w, SYSTEMS_ROW)), w, h, &s);
        // The ✕ now opens a confirm, not an instant removal.
        let x = forget_rect(w, 1, 1);
        assert_eq!(m.on_click(center(x), w, h, &s), PowerClick::Consumed);
        assert!(m.forget.is_some(), "✕ opens the forget dialog");
        // Removing with the (default-off) revoke toggle untouched.
        let (_, remove) = forget_buttons(w, h);
        assert_eq!(
            m.on_click(center(remove), w, h, &s),
            PowerClick::Act(PowerOutcome::Forget { name: "pi".into(), revoke: None }),
            "revoke is opt-in: off by default"
        );
        assert!(!m.is_open());
    }

    /// The dialog behind the ⚙ of the one saved system.
    fn link_dialog(w: i32, h: i32, s: &[RemoteSystem]) -> PowerMenu {
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(center(item_rect(w, SYSTEMS_ROW)), w, h, s);
        assert_eq!(m.on_click(center(link_rect(w, 1, 1)), w, h, s), PowerClick::Consumed);
        assert!(m.is_open() && m.link.is_some());
        m
    }

    #[test]
    fn the_gear_keeps_ssh_for_a_system_only_on_save() {
        let (w, h) = (120, 40);
        let s = one_system();
        let (cancel, save) = link_buttons(w, h);
        let mut m = link_dialog(w, h, &s);
        m.on_click(center(link_checkbox_rect(w, h)), w, h, &s);
        assert_eq!(m.on_click(center(save), w, h, &s), PowerClick::Act(PowerOutcome::SshOnly { name: "pi".into(), host: "pi@10.0.0.2".into(), port: None, ssh_only: true }));
        assert!(m.systems_open && m.link.is_none(), "back in the list");
        let mut m = link_dialog(w, h, &s);
        m.on_click(center(link_checkbox_rect(w, h)), w, h, &s);
        assert_eq!(m.on_click(center(cancel), w, h, &s), PowerClick::Consumed);
        assert!(m.systems_open && m.link.is_none());
    }

    #[test]
    fn the_gear_offers_to_install_mosh_unless_ssh_is_chosen() {
        let (w, h) = (120, 40);
        let mut s = one_system();
        s[0].ssh_only = true;
        let mut m = link_dialog(w, h, &s);
        let install = center(link_install_rect(w, h).unwrap());
        assert_eq!(m.on_click(install, w, h, &s), PowerClick::Consumed, "not shown while ssh is chosen");
        m.on_click(center(link_checkbox_rect(w, h)), w, h, &s);
        match m.on_click(install, w, h, &s) {
            PowerClick::Act(PowerOutcome::Switch(spec)) => assert!(spec.offer_mosh && !spec.ssh_only && spec.host == "pi@10.0.0.2"),
            other => panic!("expected a switch, got {other:?}"),
        }
        assert!(!m.is_open());
    }

    #[test]
    fn cancel_in_the_connection_dialog_never_connects_on_a_low_screen() {
        let s = one_system();
        for h in [8, 9, 10] {
            let mut m = link_dialog(80, h, &s);
            let layers = m.render(80, h, &s, &[]);
            let (d, buf) = (link_dialog_rect(80, h), &layers.last().unwrap().buf);
            let (x, y) = (0..buf.height()).find_map(|y| row_of(buf, y).find("Cancel").map(|b| (row_of(buf, y)[..b].chars().count() as i32, y))).unwrap();
            assert_eq!(m.on_click(Point::new(d.x + x, d.y + y), 80, h, &s), PowerClick::Consumed, "{h} rows");
            assert!(m.systems_open && m.link.is_none(), "{h} rows: back in the list");
        }
    }

    fn row_of(buf: &CellBuffer, y: i32) -> String {
        (0..buf.width()).map(|x| buf.get(x, y).map_or(' ', |c| c.ch)).collect()
    }

    #[test]
    fn everything_in_the_connection_dialog_fits() {
        // On a narrow screen the lines are cut, never the frame.
        let m = link_dialog(40, 24, &one_system());
        let layers = m.render(40, 24, &one_system(), &[]);
        let buf = &layers.last().unwrap().buf;
        for y in 1..buf.height() - 1 {
            assert!(row_of(buf, y).ends_with('│'), "{}", row_of(buf, y));
        }
        for (w, h) in [(120, 40), (80, 24), (80, 9)] {
            let d = link_dialog_rect(w, h);
            let (cancel, save) = link_buttons(w, h);
            let rows = [link_checkbox_rect(w, h), link_install_rect(w, h).unwrap(), cancel, save];
            for (i, r) in rows.iter().enumerate() {
                assert!(r.x > d.x && r.x + r.w < d.x + d.w && r.y > d.y && r.y < d.y + d.h - 1, "{r:?} in {d:?}");
                assert!(rows[..i].iter().all(|o| o.y != r.y || o.x + o.w <= r.x), "{r:?} is free");
            }
            let mut m = link_dialog(w, h, &one_system());
            let layers = m.render(w, h, &one_system(), &[]);
            let row = |y: i32| row_of(&layers.last().unwrap().buf, y);
            assert!(row(3).contains("Always use ssh (mosh shows no pictures)"), "{}", row(3));
            assert!(row(4).contains("both machines have it. ") && row(6).contains(INSTALL_MOSH), "{} {}", row(4), row(6));
            m.on_click(center(rows[0]), w, h, &one_system());
            let layers = m.render(w, h, &one_system(), &[]);
            let row = |y: i32| row_of(&layers.last().unwrap().buf, y);
            assert!(row(4).contains("drop disconnects. ") && !row(6).contains("mosh"), "{} {}", row(4), row(6));
        }
    }

    #[test]
    fn forget_with_revoke_checkbox_carries_the_system() {
        let (w, h) = (120, 40);
        let s = one_system();
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(center(item_rect(w, SYSTEMS_ROW)), w, h, &s);
        m.on_click(center(forget_rect(w, 1, 1)), w, h, &s);
        // Tick the revoke checkbox, then Remove.
        assert_eq!(m.on_click(center(forget_checkbox_rect(w, h)), w, h, &s), PowerClick::Consumed);
        let (_, remove) = forget_buttons(w, h);
        match m.on_click(center(remove), w, h, &s) {
            PowerClick::Act(PowerOutcome::Forget { name, revoke }) => {
                assert_eq!(name, "pi");
                let sys = revoke.expect("revoke carries the system to clean up");
                assert_eq!(sys.host, "pi@10.0.0.2");
            }
            other => panic!("expected a Forget with revoke, got {other:?}"),
        }
    }

    #[test]
    fn forget_cancel_returns_to_systems_submenu() {
        let (w, h) = (120, 40);
        let s = one_system();
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(center(item_rect(w, SYSTEMS_ROW)), w, h, &s);
        m.on_click(center(forget_rect(w, 1, 1)), w, h, &s);
        let (cancel, _) = forget_buttons(w, h);
        assert_eq!(m.on_click(center(cancel), w, h, &s), PowerClick::Consumed);
        assert!(m.forget.is_none());
        assert!(m.systems_open, "cancel drops back to the Systems list");
    }

    #[test]
    fn add_remote_form_typed_and_committed() {
        let (w, h) = (120, 40);
        let s = no_systems();
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(center(item_rect(w, SYSTEMS_ROW)), w, h, &s);
        // "Add Remote…" is the last submenu row (index n+1 = 1).
        m.on_click(center(systems_row_rect(w, 0, 1)), w, h, &s);
        assert!(m.form_open(), "Add Remote… opens the form");
        // Type an SSH target (field 1) and pick it via keyboard.
        m.form_next(); // Name -> SSH
        for c in "pi@10.0.0.2:2222".chars() {
            m.form_char(c);
        }
        m.form_next(); // -> Password
        for c in "secret".chars() {
            m.form_char(c);
        }
        m.form_next(); // -> Theme
        m.form_right(); // default -> midnight
        match m.form_commit() {
            PowerClick::Act(PowerOutcome::AddAndConnect { system, password }) => {
                assert_eq!(system.host, "pi@10.0.0.2");
                assert_eq!(system.port, Some(2222));
                assert_eq!(system.name, "10.0.0.2", "name defaults to the host");
                assert_eq!(system.theme.as_deref(), Some("midnight"));
                assert_eq!(password.as_deref(), Some("secret"));
            }
            other => panic!("expected AddAndConnect, got {other:?}"),
        }
        assert!(!m.is_open());
    }

    #[test]
    fn form_requires_an_ssh_target() {
        let mut m = PowerMenu::new();
        m.form = Some(AddForm::default());
        for _ in 0..FORM_FIELDS - 1 {
            m.form_next();
        }
        assert_eq!(m.form_commit(), PowerClick::Consumed, "empty target cannot submit");
        assert!(m.form_open());
    }

    #[test]
    fn form_esc_returns_to_systems_submenu() {
        let (w, h) = (120, 40);
        let s = no_systems();
        let mut m = PowerMenu::new();
        m.toggle();
        m.on_click(center(item_rect(w, SYSTEMS_ROW)), w, h, &s);
        m.on_click(center(systems_row_rect(w, 0, 1)), w, h, &s);
        assert!(m.form_open());
        m.form_cancel();
        assert!(!m.form_open());
        assert!(m.systems_open, "cancel goes back to the Systems list");
    }

    #[test]
    fn a_target_that_ssh_would_read_as_an_option_cannot_submit() {
        let form = |ssh: &str| AddForm { ssh: ssh.into(), ..AddForm::default() };
        assert_eq!(form("-oProxyCommand=true").commit(), None);
        assert!(form("pi@my-host:2222").commit().is_some());
    }
}
