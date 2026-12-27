//! The thin client: sets up the terminal, renders frames received from the
//! daemon, and forwards input. Holds no session state — it routes keyboard input
//! using the [`Flags`] the daemon sends each frame.

/// How a client session ended.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientExit {
    /// The user detached / shut down — stop.
    Detached,
    /// The daemon asked the client to reconnect (frontend reload).
    Reload,
    /// The user picked a system in the power menu: `main` should run the ssh
    /// switch (and optional first-time setup) in the real terminal, then
    /// re-attach locally when the remote session ends.
    Switch(crate::systems::SwitchSpec),
}

use crate::geometry::{Point, SnapZone};
use crate::protocol::{CLIENT_PROTO, Flags, FrameMsg};
use crate::session::ClientMsg;
use crate::terminal::{frame_to_ansi, Terminal};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Terminal client's `ClientCaps` message: proto=CLIENT_PROTO, client="terminal", touch=false.
fn terminal_client_caps(kitty_graphics: bool) -> ClientMsg {
    ClientMsg::ClientCaps {
        kitty_graphics,
        proto: CLIENT_PROTO,
        client: "terminal".into(),
        touch: false,
    }
}

/// The line a taken-over client prints to stderr after restoring its terminal.
/// `None` for any other detach reason, which keeps the existing silent exit.
pub fn takeover_message(reason: Option<&str>) -> Option<&'static str> {
    (reason == Some("takeover")).then_some(
        "tuiui moved to another terminal; run `tuiui open` to bring it back",
    )
}

/// Attach to the daemon over `stream` and run until the user detaches.
pub fn run(stream: UnixStream) -> std::io::Result<ClientExit> {
    let term = Terminal::enter()?;
    let caps = term.caps;
    let (w, h) = Terminal::size()?;

    let mut out_stream = stream.try_clone()?;
    send(&mut out_stream, &ClientMsg::Resize { w, h })?;
    // Lets the daemon draw icons as cell tiles where images can't show.
    send(&mut out_stream, &terminal_client_caps(caps.kitty_graphics))?;

    // A per-system theme rides over ssh as TUIUI_THEME: apply it to this
    // daemon's config as soon as we attach.
    if let Ok(theme) = std::env::var("TUIUI_THEME") {
        if !theme.is_empty() {
            send(&mut out_stream, &ClientMsg::SetTheme(theme))?;
        }
    }

    let flags = Arc::new(Mutex::new(Flags::default()));
    let detached = Arc::new(AtomicBool::new(false));
    let reload = Arc::new(AtomicBool::new(false));
    let switch: Arc<Mutex<Option<crate::systems::SwitchSpec>>> = Arc::new(Mutex::new(None));

    // Reader thread: socket frames → ANSI → stdout.
    {
        let flags = flags.clone();
        let detached = detached.clone();
        let reload = reload.clone();
        let switch = switch.clone();
        let reader_stream = stream.try_clone()?;
        std::thread::spawn(move || {
            let mut r = BufReader::new(reader_stream);
            let mut line: Vec<u8> = Vec::new();
            let mut out = std::io::stdout();
            // Image ids already transmitted, and the placement geometry currently
            // displayed for each (so we only re-place on move/resize).
            let mut transmitted: std::collections::HashSet<u64> = std::collections::HashSet::new();
            let mut active: std::collections::HashMap<u32, (u64, i32, i32, u16, u16)> = std::collections::HashMap::new();
            loop {
                line.clear();
                match crate::protocol::read_line_capped(&mut r, &mut line, crate::protocol::MAX_EVENT_LINE) {
                    Ok(0) => break,
                    Err(e) => {
                        if e.kind() == std::io::ErrorKind::InvalidData {
                            crate::dbg_log(&format!(
                                "client: daemon sent a frame line over the {} byte limit; closing the connection",
                                crate::protocol::MAX_EVENT_LINE
                            ));
                        }
                        break;
                    }
                    Ok(_) => {
                        if let Ok(mut msg) = serde_json::from_slice::<FrameMsg>(line.trim_ascii()) {
                            *flags.lock().unwrap() = msg.flags.clone();
                            if let Some(text) = msg.clipboard.take() {
                                // OSC 52: set the host terminal's clipboard
                                // (Ghostty/Kitty/WezTerm; forwarded over ssh).
                                let b64 = crate::kitty::b64(text.as_bytes());
                                let _ = out.write_all(format!("\x1b]52;c;{b64}\x07").as_bytes());
                            }
                            if let Some(spec) = msg.switch_to.take() {
                                crate::dbg_log(&format!("client: switch requested → {} ({})", spec.name, spec.host));
                                *switch.lock().unwrap() = Some(spec);
                            }
                            if msg.clear {
                                // Re-baseline (attach / resize): erase every cell and
                                // delete all image placements *and* their data. A cell
                                // repaint alone can never remove an image — terminals
                                // composite graphics over text — and after a resize the
                                // emulator's screen/image state can diverge from our
                                // incremental model, leaving orphaned icons on screen.
                                let _ = out.write_all(b"\x1b[0m\x1b[2J\x1b_Ga=d,d=A\x1b\\");
                                transmitted.clear();
                                active.clear();
                            }
                            let ansi = frame_to_ansi(&msg.changes, &caps);
                            let _ = out.write_all(ansi.as_bytes());
                            if caps.kitty_graphics {
                                let g = reconcile_images(&msg, &mut transmitted, &mut active);
                                let _ = out.write_all(g.as_bytes());
                            }
                            let _ = out.flush();
                            if msg.flags.reload {
                                reload.store(true, Ordering::SeqCst);
                                break;
                            }
                            if msg.flags.detach {
                                break;
                            }
                        }
                    }
                }
            }
            detached.store(true, Ordering::SeqCst);
        });
    }

    // On a bare Linux console, gpm provides the mouse (the VT emits no xterm
    // mouse sequences). No-op on GUI terminals / non-Linux.
    crate::gpm::start(flags.clone(), out_stream.try_clone()?);

    let mut leader = false;
    let mut last_click: Option<(Point, std::time::Instant)> = None;
    loop {
        if detached.load(Ordering::SeqCst) {
            break;
        }
        if event::poll(Duration::from_millis(16))? {
            let f = flags.lock().unwrap().clone();
            match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                    let ctrl_alt = ctrl && k.modifiers.contains(KeyModifiers::ALT);
                    let is_leader = (ctrl && k.code == KeyCode::Char(' ')) || k.code == KeyCode::Null;

                    if f.confirm_close {
                        // The confirm-close dialog is modal: Enter/y confirm, Esc/n cancel.
                        // When confirm_close_nav is true, also allow Left/Right/Tab/BackTab
                        // to navigate between buttons.
                        leader = false;
                        match k.code {
                            KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                                send(&mut out_stream, &ClientMsg::ConfirmCloseYes)?
                            }
                            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                                send(&mut out_stream, &ClientMsg::ConfirmCloseNo)?
                            }
                            KeyCode::Right | KeyCode::Tab if f.confirm_close_nav => {
                                send(&mut out_stream, &ClientMsg::Key(dialog_key(k.code)))?
                            }
                            KeyCode::Left | KeyCode::BackTab if f.confirm_close_nav => {
                                send(&mut out_stream, &ClientMsg::Key(dialog_key(k.code)))?
                            }
                            _ => {}
                        }
                    } else if f.launch_warn {
                        // The launch-warning dialog is modal: Enter/y launches, Esc/n cancels.
                        leader = false;
                        match k.code {
                            KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                                send(&mut out_stream, &ClientMsg::LaunchWarnYes)?
                            }
                            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                                send(&mut out_stream, &ClientMsg::LaunchWarnNo)?
                            }
                            _ => {}
                        }
                    } else if f.power_editing {
                        // The Add Remote form is modal: forward typing + field nav.
                        leader = false;
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::PowerFormCancel)?,
                            KeyCode::Enter => send(&mut out_stream, &ClientMsg::PowerFormCommit)?,
                            KeyCode::Tab | KeyCode::Down => send(&mut out_stream, &ClientMsg::PowerFormNext)?,
                            KeyCode::BackTab | KeyCode::Up => send(&mut out_stream, &ClientMsg::PowerFormPrev)?,
                            KeyCode::Left => send(&mut out_stream, &ClientMsg::PowerFormLeft)?,
                            KeyCode::Right => send(&mut out_stream, &ClientMsg::PowerFormRight)?,
                            KeyCode::Backspace => send(&mut out_stream, &ClientMsg::PowerFormBackspace)?,
                            KeyCode::Char(c) if !ctrl => send(&mut out_stream, &ClientMsg::PowerFormChar(c))?,
                            _ => {}
                        }
                    } else if leader {
                        if let Some(msg) = leader_key(&mut leader, k.code, k.modifiers) {
                            send(&mut out_stream, &msg)?;
                        } else {
                            match k.code {
                                KeyCode::Char('a') => send(&mut out_stream, &ClientMsg::ToggleMenu)?,
                                KeyCode::Char('m') | KeyCode::Char('M') => send(&mut out_stream, &ClientMsg::MaximizeFocused)?,
                                KeyCode::Char('n') | KeyCode::Char('N') => send(&mut out_stream, &ClientMsg::MinimizeFocused)?,
                                KeyCode::Char('[') | KeyCode::Left => send(&mut out_stream, &ClientMsg::SnapFocused(SnapZone::Left))?,
                                KeyCode::Char(']') | KeyCode::Right => send(&mut out_stream, &ClientMsg::SnapFocused(SnapZone::Right))?,
                                KeyCode::Char('s') | KeyCode::Char('S') => send(&mut out_stream, &ClientMsg::OpenStore)?,
                                KeyCode::Char(',') => send(&mut out_stream, &ClientMsg::OpenSettings)?,
                                KeyCode::Char('A') => send(&mut out_stream, &ClientMsg::OpenActivity)?,
                                KeyCode::Char('?') | KeyCode::Char('h') => send(&mut out_stream, &ClientMsg::ToggleHelp)?,
                                KeyCode::Char('r') | KeyCode::Char('R') => send(&mut out_stream, &ClientMsg::RenameFocused)?,
                                KeyCode::Char('t') => send(&mut out_stream, &ClientMsg::TileAll)?,
                                KeyCode::Char('T') => send(&mut out_stream, &ClientMsg::ToggleAutoTile)?,
                                KeyCode::Char(c @ '1'..='9') => send(&mut out_stream, &ClientMsg::SendToCell(c as u8 - b'0'))?,
                                KeyCode::Char('q') => break,                       // detach (apps persist)
                                KeyCode::Char('Q') => send(&mut out_stream, &ClientMsg::AskShutdown)?,
                                _ => {}
                            }
                        }
                    } else if f.logs_focused {
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::LogsClose)?,
                            KeyCode::Up => send(&mut out_stream, &ClientMsg::LogsUp)?,
                            KeyCode::Down => send(&mut out_stream, &ClientMsg::LogsDown)?,
                            KeyCode::PageUp => send(&mut out_stream, &ClientMsg::LogsPageUp)?,
                            KeyCode::PageDown => send(&mut out_stream, &ClientMsg::LogsPageDown)?,
                            KeyCode::Char('c') | KeyCode::Char('C') => send(&mut out_stream, &ClientMsg::LogsCopy)?,
                            KeyCode::Char('r') | KeyCode::Char('R') => send(&mut out_stream, &ClientMsg::LogsRefresh)?,
                            _ => {}
                        }
                    } else if f.help_open {
                        // The help overlay is modal: any key dismisses it.
                        send(&mut out_stream, &ClientMsg::ToggleHelp)?;
                    } else if f.launcher_open {
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::LauncherEsc)?,
                            KeyCode::Enter => send(&mut out_stream, &ClientMsg::LauncherEnter)?,
                            KeyCode::Up => send(&mut out_stream, &ClientMsg::LauncherUp)?,
                            KeyCode::Down => send(&mut out_stream, &ClientMsg::LauncherDown)?,
                            KeyCode::Left => send(&mut out_stream, &ClientMsg::LauncherLeft)?,
                            KeyCode::Right => send(&mut out_stream, &ClientMsg::LauncherRight)?,
                            KeyCode::Backspace => send(&mut out_stream, &ClientMsg::LauncherBackspace)?,
                            KeyCode::Char(c) if f.spotlight_open && !ctrl => send(&mut out_stream, &ClientMsg::LauncherChar(c))?,
                            _ => {}
                        }
                    } else if f.dirpicker_open && f.dirpicker_creating {
                        // Typing a new folder name.
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::DirPickerCancel)?,
                            KeyCode::Enter => send(&mut out_stream, &ClientMsg::DirPickerConfirm)?,
                            KeyCode::Backspace => send(&mut out_stream, &ClientMsg::DirPickerBackspace)?,
                            KeyCode::Char(c) if !ctrl => send(&mut out_stream, &ClientMsg::DirPickerChar(c))?,
                            _ => {}
                        }
                    } else if f.dirpicker_open {
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::DirPickerCancel)?,
                            KeyCode::Enter => send(&mut out_stream, &ClientMsg::DirPickerConfirm)?,
                            KeyCode::Up => send(&mut out_stream, &ClientMsg::DirPickerUp)?,
                            KeyCode::Down => send(&mut out_stream, &ClientMsg::DirPickerDown)?,
                            KeyCode::Right => send(&mut out_stream, &ClientMsg::DirPickerExpand)?,
                            KeyCode::Left => send(&mut out_stream, &ClientMsg::DirPickerCollapse)?,
                            KeyCode::Char('.') => send(&mut out_stream, &ClientMsg::DirPickerToggleHidden)?,
                            KeyCode::Char('n') | KeyCode::Char('N') => send(&mut out_stream, &ClientMsg::DirPickerNewFolder)?,
                            _ => {}
                        }
                    } else if is_leader {
                        leader = true;
                    } else if f.store_focused {
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::StoreClose)?,
                            KeyCode::Enter => send(&mut out_stream, &ClientMsg::StoreActivate)?,
                            KeyCode::Up => send(&mut out_stream, &ClientMsg::StoreUp)?,
                            KeyCode::Down => send(&mut out_stream, &ClientMsg::StoreDown)?,
                            KeyCode::Left => send(&mut out_stream, &ClientMsg::StorePrevCategory)?,
                            KeyCode::Right => send(&mut out_stream, &ClientMsg::StoreNextCategory)?,
                            KeyCode::Backspace => send(&mut out_stream, &ClientMsg::StoreBackspace)?,
                            KeyCode::Char(c) if !ctrl => send(&mut out_stream, &ClientMsg::StoreChar(c))?,
                            _ => {}
                        }
                    } else if f.settings_focused && f.settings_editing {
                        // Apps add form: forward typed characters into the field.
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::SettingsCancelEdit)?,
                            KeyCode::Enter => send(&mut out_stream, &ClientMsg::SettingsToggle)?,
                            KeyCode::Up => send(&mut out_stream, &ClientMsg::SettingsUp)?,
                            KeyCode::Down => send(&mut out_stream, &ClientMsg::SettingsDown)?,
                            KeyCode::Backspace => send(&mut out_stream, &ClientMsg::SettingsBackspace)?,
                            KeyCode::Char(c) if !ctrl => send(&mut out_stream, &ClientMsg::SettingsChar(c))?,
                            _ => {}
                        }
                    } else if f.settings_focused {
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::SettingsClose)?,
                            KeyCode::Up => send(&mut out_stream, &ClientMsg::SettingsUp)?,
                            KeyCode::Down => send(&mut out_stream, &ClientMsg::SettingsDown)?,
                            KeyCode::Left => send(&mut out_stream, &ClientMsg::SettingsLeft)?,
                            KeyCode::Right => send(&mut out_stream, &ClientMsg::SettingsRight)?,
                            KeyCode::Enter | KeyCode::Char(' ') => send(&mut out_stream, &ClientMsg::SettingsToggle)?,
                            _ => {}
                        }
                    } else if f.activity_focused && f.activity_confirming {
                        // Kill-confirm overlay: Enter / y confirm, Esc / n cancel.
                        match k.code {
                            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => send(&mut out_stream, &ClientMsg::ActivityCancelKill)?,
                            KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => send(&mut out_stream, &ClientMsg::ActivityConfirmKill)?,
                            _ => {}
                        }
                    } else if f.activity_focused {
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::ActivityClose)?,
                            KeyCode::Up => send(&mut out_stream, &ClientMsg::ActivityUp)?,
                            KeyCode::Down => send(&mut out_stream, &ClientMsg::ActivityDown)?,
                            KeyCode::Enter | KeyCode::Char('k') => send(&mut out_stream, &ClientMsg::ActivityKill)?,
                            KeyCode::Char('K') => send(&mut out_stream, &ClientMsg::ActivityKillDead)?,
                            KeyCode::Char('r') | KeyCode::Char('R') => send(&mut out_stream, &ClientMsg::ActivityRefresh)?,
                            _ => {}
                        }
                    } else if f.filemanager_focused && f.filemanager_editing {
                        // New-folder / rename overlay: forward typed characters.
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::FileManagerCancel)?,
                            KeyCode::Enter => send(&mut out_stream, &ClientMsg::FileManagerCommit)?,
                            KeyCode::Backspace => send(&mut out_stream, &ClientMsg::FileManagerBackspace)?,
                            KeyCode::Char(c) if !ctrl => send(&mut out_stream, &ClientMsg::FileManagerChar(c))?,
                            _ => {}
                        }
                    } else if f.filemanager_focused && f.filemanager_context {
                        // Context menu open: Up/Down move its highlight, Enter
                        // performs the highlighted action, Esc dismisses it —
                        // none of these should reach normal file navigation.
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::FileManagerCancel)?,
                            KeyCode::Up => send(&mut out_stream, &ClientMsg::FileManagerUp)?,
                            KeyCode::Down => send(&mut out_stream, &ClientMsg::FileManagerDown)?,
                            KeyCode::Enter => send(&mut out_stream, &ClientMsg::FileManagerCommit)?,
                            _ => {}
                        }
                    } else if f.filemanager_focused {
                        match (k.code, ctrl) {
                            (KeyCode::Esc, _) => send(&mut out_stream, &ClientMsg::FileManagerClose)?,
                            (KeyCode::Up, _) => send(&mut out_stream, &ClientMsg::FileManagerUp)?,
                            (KeyCode::Down, _) => send(&mut out_stream, &ClientMsg::FileManagerDown)?,
                            (KeyCode::Left, _) => send(&mut out_stream, &ClientMsg::FileManagerLeft)?,
                            (KeyCode::Right, _) => send(&mut out_stream, &ClientMsg::FileManagerRight)?,
                            (KeyCode::Enter, _) => send(&mut out_stream, &ClientMsg::FileManagerActivate)?,
                            (KeyCode::Backspace, _) => send(&mut out_stream, &ClientMsg::FileManagerParent)?,
                            (KeyCode::Char('c'), true) => send(&mut out_stream, &ClientMsg::FileManagerCopy)?,
                            (KeyCode::Char('x'), true) => send(&mut out_stream, &ClientMsg::FileManagerCut)?,
                            (KeyCode::Char('v'), true) => send(&mut out_stream, &ClientMsg::FileManagerPaste)?,
                            (KeyCode::Char('n'), true) => send(&mut out_stream, &ClientMsg::FileManagerNewFolder)?,
                            (KeyCode::Delete, _) => send(&mut out_stream, &ClientMsg::FileManagerDelete)?,
                            (KeyCode::F(2), _) => send(&mut out_stream, &ClientMsg::FileManagerRename)?,
                            (KeyCode::Char('1'), false) => send(&mut out_stream, &ClientMsg::FileManagerViewIcon)?,
                            (KeyCode::Char('2'), false) => send(&mut out_stream, &ClientMsg::FileManagerViewList)?,
                            (KeyCode::Char('3'), false) => send(&mut out_stream, &ClientMsg::FileManagerViewColumns)?,
                            (KeyCode::Char(' '), false) => send(&mut out_stream, &ClientMsg::FileManagerTogglePreview)?,
                            (KeyCode::Char('.'), false) => send(&mut out_stream, &ClientMsg::FileManagerToggleHidden)?,
                            (KeyCode::Char('t'), true) => send(&mut out_stream, &ClientMsg::FileManagerNewTab)?,
                            (KeyCode::Char('w'), true) => send(&mut out_stream, &ClientMsg::FileManagerCloseTab)?,
                            (KeyCode::Tab, false) => send(&mut out_stream, &ClientMsg::FileManagerNextTab)?,
                            _ => {}
                        }
                    } else if f.desktop_editing {
                        // Desktop rename / new-folder overlay: forward typed chars.
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::DesktopCancel)?,
                            KeyCode::Enter => send(&mut out_stream, &ClientMsg::DesktopCommit)?,
                            KeyCode::Backspace => send(&mut out_stream, &ClientMsg::DesktopBackspace)?,
                            KeyCode::Char(c) if !ctrl => send(&mut out_stream, &ClientMsg::DesktopChar(c))?,
                            _ => {}
                        }
                    } else if f.renaming {
                        // Window rename overlay: forward typed chars to the rename buffer.
                        match k.code {
                            KeyCode::Esc => send(&mut out_stream, &ClientMsg::RenameCancel)?,
                            KeyCode::Enter => send(&mut out_stream, &ClientMsg::RenameCommit)?,
                            KeyCode::Backspace => send(&mut out_stream, &ClientMsg::RenameBackspace)?,
                            KeyCode::Char(c) if !ctrl => send(&mut out_stream, &ClientMsg::RenameChar(c))?,
                            _ => {}
                        }
                    } else if ctrl_alt {
                        match k.code {
                            KeyCode::Char('q') => break,
                            KeyCode::Up => send(&mut out_stream, &ClientMsg::MaximizeFocused)?,
                            KeyCode::Down => send(&mut out_stream, &ClientMsg::MinimizeFocused)?,
                            KeyCode::Left => send(&mut out_stream, &ClientMsg::SnapFocused(SnapZone::Left))?,
                            KeyCode::Right => send(&mut out_stream, &ClientMsg::SnapFocused(SnapZone::Right))?,
                            _ => send(&mut out_stream, &ClientMsg::Key(encode_key(k.code, k.modifiers)))?,
                        }
                    } else {
                        send(&mut out_stream, &ClientMsg::Key(encode_key(k.code, k.modifiers)))?;
                    }
                }
                Event::Mouse(me) => {
                    let p = Point::new(me.column as i32, me.row as i32);
                    let mods = crate::mouse::MouseMods {
                        shift: me.modifiers.contains(KeyModifiers::SHIFT),
                        ctrl: me.modifiers.contains(KeyModifiers::CONTROL),
                        alt: me.modifiers.contains(KeyModifiers::ALT),
                    };
                    if let Some(ev) = to_mouse_input(&me, p, mods) {
                        route_mouse(&mut out_stream, &f, ev, &mut last_click)?;
                    }
                }
                Event::Paste(text) => {
                    // Widgets (rename, settings, launcher, ...) ignore pastes; only
                    // an app with the keyboard gets one, as a single framed write.
                    if crate::paste::paste_reaches_app(&f) {
                        send(&mut out_stream, &ClientMsg::Key(crate::paste::paste_bytes(&text)))?;
                    }
                }
                Event::Resize(nc, nr) => send(&mut out_stream, &ClientMsg::Resize { w: nc as i32, h: nr as i32 })?,
                _ => {}
            }
        }
    }

    // Detach: dropping `term` restores the screen; dropping the socket signals
    // the daemon, which keeps the session alive.
    drop(term);
    // A taken-over client says where tuiui went after leaving raw mode and the
    // alternate screen (printing earlier would swallow the line). A normal user
    // detach stays silent and exits as before.
    let reason = flags.lock().unwrap().detach_reason.clone();
    if let Some(line) = takeover_message(reason.as_deref()) {
        let _ = writeln!(std::io::stderr(), "{line}");
    }
    if let Some(spec) = switch.lock().unwrap().take() {
        return Ok(ClientExit::Switch(spec));
    }
    if reload.load(Ordering::SeqCst) {
        Ok(ClientExit::Reload)
    } else {
        Ok(ClientExit::Detached)
    }
}

/// Build the Kitty graphics escapes for a frame: transmit not-yet-seen image
/// blobs, (re)place images whose geometry changed, and delete placements that are
/// now hidden or gone. The cursor is saved/restored so cell rendering is intact.
fn reconcile_images(
    msg: &FrameMsg,
    transmitted: &mut std::collections::HashSet<u64>,
    active: &mut std::collections::HashMap<u32, (u64, i32, i32, u16, u16)>,
) -> String {
    use std::fmt::Write;
    let mut g = String::new();
    for blob in &msg.image_data {
        if transmitted.insert(blob.id) {
            g.push_str(&crate::kitty::transmit_b64(blob.id, &blob.png_base64));
        }
    }
    // Key placements by screen position, not image id, so one image (e.g. a shared
    // file-type icon) can appear at many spots. `active` maps placement-key →
    // (image_id, x, y, cols, rows).
    let mut now: std::collections::HashMap<u32, (u64, i32, i32, u16, u16)> = std::collections::HashMap::new();
    for p in &msg.images {
        // A negative origin can't be addressed: CUP parameters are 1-based, and
        // a 0/negative parameter aborts the escape, dropping the image at the
        // current cursor position — i.e. painted at an arbitrary screen spot.
        if p.visible && p.rect.x >= 0 && p.rect.y >= 0 {
            now.insert(place_key(p.rect.x, p.rect.y), (p.id, p.rect.x, p.rect.y, p.cols, p.rows));
        }
    }
    let mut ops = String::new();
    // Remove placements that are gone, or whose image changed at the same slot.
    for (&pk, &(img, ..)) in active.iter() {
        let keep = matches!(now.get(&pk), Some(&(new_img, ..)) if new_img == img);
        if !keep {
            ops.push_str(&crate::kitty::delete(img, pk));
        }
    }
    // (Re)place new or moved/changed placements.
    for (&pk, &(img, x, y, c, r)) in now.iter() {
        if active.get(&pk) != Some(&(img, x, y, c, r)) {
            let _ = write!(ops, "\x1b[{};{}H", y + 1, x + 1);
            ops.push_str(&crate::kitty::place(img, pk, c, r));
        }
    }
    if !ops.is_empty() {
        g.push_str("\x1b[s"); // save cursor
        g.push_str(&ops);
        g.push_str("\x1b[u"); // restore cursor
    }
    *active = now;
    g
}

/// A stable per-position placement id (Kitty `p=`), unique per cell coordinate.
fn place_key(x: i32, y: i32) -> u32 {
    (((x.max(0) as u32) & 0xffff) << 16) | ((y.max(0) as u32) & 0xffff)
}

/// Route one mouse event: into the focused app (passthrough) when the pointer is
/// in `f.app_area`, otherwise via the existing chrome/WM variants. Shared by the
/// crossterm path and the gpm reader so both behave identically.
pub(crate) fn route_mouse(
    out: &mut UnixStream,
    f: &Flags,
    ev: crate::mouse::MouseInput,
    last_click: &mut Option<(Point, std::time::Instant)>,
) -> std::io::Result<()> {
    use crate::mouse::{MouseAction as A, MouseButton as B};
    let p = Point::new(ev.col, ev.row);
    if f.app_area.map(|r| r.contains(p)).unwrap_or(false) {
        return send(out, &ClientMsg::MouseInput(ev));
    }
    match (ev.button, ev.action) {
        (B::Left, A::Down) => {
            let now = std::time::Instant::now();
            let dbl = last_click
                .map(|(lp, lt)| lp == p && now.duration_since(lt) < std::time::Duration::from_millis(400))
                .unwrap_or(false);
            if dbl {
                send(out, &ClientMsg::MouseDouble(p))?;
                *last_click = None;
            } else {
                send(out, &ClientMsg::MouseDown(p))?;
                *last_click = Some((p, now));
            }
        }
        (B::Right, A::Down) => send(out, &ClientMsg::MouseRightDown(p))?,
        (B::Left, A::Drag) => send(out, &ClientMsg::MouseDrag(p))?,
        (B::Left, A::Up) => send(out, &ClientMsg::MouseUp(p))?,
        (_, A::Move) => send(out, &ClientMsg::MouseDrag(p))?,
        (_, A::ScrollUp) if f.store_focused => send(out, &ClientMsg::StoreUp)?,
        (_, A::ScrollDown) if f.store_focused => send(out, &ClientMsg::StoreDown)?,
        (_, A::ScrollUp) if f.filemanager_focused => send(out, &ClientMsg::FileManagerUp)?,
        (_, A::ScrollDown) if f.filemanager_focused => send(out, &ClientMsg::FileManagerDown)?,
        (_, A::ScrollUp) if f.logs_focused => send(out, &ClientMsg::LogsUp)?,
        (_, A::ScrollDown) if f.logs_focused => send(out, &ClientMsg::LogsDown)?,
        // Anywhere else, the wheel scrolls the scrollback of the PTY window
        // under the pointer (a no-op if that's not a non-mouse app window).
        (_, A::ScrollUp) => send(out, &ClientMsg::ScrollAt { p, lines: 3 })?,
        (_, A::ScrollDown) => send(out, &ClientMsg::ScrollAt { p, lines: -3 })?,
        _ => {}
    }
    Ok(())
}

/// Map a crossterm [`event::MouseEvent`] to a [`crate::mouse::MouseInput`] for
/// passthrough to the focused PTY app. Returns `None` only if the event kind is
/// somehow unrecognised (should not happen in practice).
pub(crate) fn to_mouse_input(
    me: &event::MouseEvent,
    p: Point,
    mods: crate::mouse::MouseMods,
) -> Option<crate::mouse::MouseInput> {
    use crate::mouse::{MouseAction, MouseButton, MouseInput};
    use crossterm::event::{MouseButton as XB, MouseEventKind as K};
    let (button, action) = match me.kind {
        K::Down(XB::Left) => (MouseButton::Left, MouseAction::Down),
        K::Down(XB::Middle) => (MouseButton::Middle, MouseAction::Down),
        K::Down(XB::Right) => (MouseButton::Right, MouseAction::Down),
        K::Up(XB::Left) => (MouseButton::Left, MouseAction::Up),
        K::Up(XB::Middle) => (MouseButton::Middle, MouseAction::Up),
        K::Up(XB::Right) => (MouseButton::Right, MouseAction::Up),
        K::Drag(XB::Left) => (MouseButton::Left, MouseAction::Drag),
        K::Drag(XB::Middle) => (MouseButton::Middle, MouseAction::Drag),
        K::Drag(XB::Right) => (MouseButton::Right, MouseAction::Drag),
        K::Moved => (MouseButton::None, MouseAction::Move),
        K::ScrollUp => (MouseButton::None, MouseAction::ScrollUp),
        K::ScrollDown => (MouseButton::None, MouseAction::ScrollDown),
        K::ScrollLeft => (MouseButton::None, MouseAction::ScrollLeft),
        K::ScrollRight => (MouseButton::None, MouseAction::ScrollRight),
    };
    Some(MouseInput { col: p.x, row: p.y, button, action, mods })
}

/// Leader-aware key mapping (pure; tested). `leader` is the armed state.
/// The leader pressed again (Ctrl+Space twice, or leader then `KeyCode::Null`)
/// sends a NUL byte to the app, as `tuiui view` does; leader then plain Space
/// opens the Spotlight launcher. Returns `None` for every other key, which the
/// caller's match dispatches as usual, and arms the leader when not armed.
fn leader_key(leader: &mut bool, code: KeyCode, mods: KeyModifiers) -> Option<ClientMsg> {
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let is_leader = (ctrl && code == KeyCode::Char(' ')) || code == KeyCode::Null;
    if *leader {
        *leader = false;
        if is_leader {
            return Some(ClientMsg::Key(vec![0]));
        }
        if code == KeyCode::Char(' ') {
            return Some(ClientMsg::ToggleSpotlight);
        }
        return None;
    }
    if is_leader {
        *leader = true;
    }
    None
}

/// Serialize a [`ClientMsg`] as a newline-delimited JSON frame.
fn send(stream: &mut UnixStream, msg: &ClientMsg) -> std::io::Result<()> {
    let mut buf = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    buf.push(b'\n');
    stream.write_all(&buf)
}

/// A key for tuiui's own dialogs, which know only the plain form: held
/// modifiers are dropped, so Ctrl+Right moves the choice like Right.
fn dialog_key(code: KeyCode) -> Vec<u8> {
    encode_key(code, KeyModifiers::NONE)
}

/// Encode a key into the bytes forwarded to the focused PTY app.
pub(crate) fn encode_key(code: KeyCode, mods: KeyModifiers) -> Vec<u8> {
    let m = modifier_param(mods);
    match code {
        KeyCode::Char(c) => encode_char(c, mods),
        KeyCode::Enter => with_alt_prefix(b"\r".to_vec(), mods),
        KeyCode::Backspace => with_alt_prefix(vec![0x7f], mods),
        KeyCode::Tab => with_alt_prefix(b"\t".to_vec(), mods),
        KeyCode::Esc => with_alt_prefix(vec![0x1b], mods),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Up => encode_csi_letter(b'A', m),
        KeyCode::Down => encode_csi_letter(b'B', m),
        KeyCode::Right => encode_csi_letter(b'C', m),
        KeyCode::Left => encode_csi_letter(b'D', m),
        KeyCode::Home => encode_csi_letter(b'H', m),
        KeyCode::End => encode_csi_letter(b'F', m),
        KeyCode::Insert => encode_csi_tilde(2, m),
        KeyCode::Delete => encode_csi_tilde(3, m),
        KeyCode::PageUp => encode_csi_tilde(5, m),
        KeyCode::PageDown => encode_csi_tilde(6, m),
        KeyCode::F(1) => encode_ss3_or_csi(b'P', m),
        KeyCode::F(2) => encode_ss3_or_csi(b'Q', m),
        KeyCode::F(3) => encode_ss3_or_csi(b'R', m),
        KeyCode::F(4) => encode_ss3_or_csi(b'S', m),
        KeyCode::F(5) => encode_csi_tilde(15, m),
        KeyCode::F(6) => encode_csi_tilde(17, m),
        KeyCode::F(7) => encode_csi_tilde(18, m),
        KeyCode::F(8) => encode_csi_tilde(19, m),
        KeyCode::F(9) => encode_csi_tilde(20, m),
        KeyCode::F(10) => encode_csi_tilde(21, m),
        KeyCode::F(11) => encode_csi_tilde(23, m),
        KeyCode::F(12) => encode_csi_tilde(24, m),
        KeyCode::F(_) => vec![],
        _ => vec![],
    }
}

fn modifier_param(mods: KeyModifiers) -> u8 {
    let bit = |m, v| if mods.contains(m) { v } else { 0 };
    1 + bit(KeyModifiers::SHIFT, 1) + bit(KeyModifiers::ALT, 2) + bit(KeyModifiers::CONTROL, 4)
}

fn with_alt_prefix(mut bytes: Vec<u8>, mods: KeyModifiers) -> Vec<u8> {
    if mods.contains(KeyModifiers::ALT) {
        bytes.insert(0, 0x1b);
    }
    bytes
}

fn encode_csi_letter(letter: u8, m: u8) -> Vec<u8> {
    if m == 1 {
        vec![0x1b, b'[', letter]
    } else {
        format!("\x1b[1;{m}{}", letter as char).into_bytes()
    }
}

fn encode_csi_tilde(n: u8, m: u8) -> Vec<u8> {
    if m == 1 {
        format!("\x1b[{n}~").into_bytes()
    } else {
        format!("\x1b[{n};{m}~").into_bytes()
    }
}

fn encode_ss3_or_csi(letter: u8, m: u8) -> Vec<u8> {
    if m == 1 {
        vec![0x1b, b'O', letter]
    } else {
        format!("\x1b[1;{m}{}", letter as char).into_bytes()
    }
}

fn encode_char(c: char, mods: KeyModifiers) -> Vec<u8> {
    let mut bytes = if mods.contains(KeyModifiers::CONTROL) {
        if let Some(b) = ctrl_byte(c) {
            vec![b]
        } else {
            c.to_string().into_bytes()
        }
    } else {
        c.to_string().into_bytes()
    };
    if mods.contains(KeyModifiers::ALT) {
        let mut out = Vec::with_capacity(bytes.len() + 1);
        out.push(0x1b);
        out.extend_from_slice(&bytes);
        bytes = out;
    }
    bytes
}

fn ctrl_byte(c: char) -> Option<u8> {
    match c {
        'a'..='z' => Some((c as u8) & 0x1f),
        'A'..='Z' => Some((c.to_ascii_lowercase() as u8) & 0x1f),
        ' ' | '@' | '2' => Some(0x00),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '7' | '/' | '-' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Rect;
    use crate::protocol::ImagePlacement;

    fn frame_with(images: Vec<ImagePlacement>) -> FrameMsg {
        FrameMsg {
            changes: Vec::new(),
            cursor: None,
            flags: Flags::default(),
            images,
            image_data: Vec::new(),
            clear: false,
            switch_to: None,
            clipboard: None,
        }
    }

    #[test]
    fn places_visible_placement_with_cup_and_place_ops() {
        let msg = frame_with(vec![ImagePlacement {
            id: 7,
            rect: Rect::new(2, 3, 4, 2),
            cols: 4,
            rows: 2,
            visible: true,
        }]);
        let mut transmitted = std::collections::HashSet::new();
        let mut active = std::collections::HashMap::new();
        let g = reconcile_images(&msg, &mut transmitted, &mut active);
        assert!(g.contains("\x1b[4;3H"), "CUP to 1-based (row 4, col 3): {g:?}");
        assert!(g.contains("a=p"), "place op emitted: {g:?}");
        assert_eq!(active.len(), 1);
    }

    #[test]
    fn skips_placement_with_negative_origin() {
        // A CUP with a 0/negative parameter aborts the escape and the image
        // would land at the current cursor position — never emit one.
        let msg = frame_with(vec![ImagePlacement {
            id: 7,
            rect: Rect::new(-3, 5, 4, 2),
            cols: 4,
            rows: 2,
            visible: true,
        }]);
        let mut transmitted = std::collections::HashSet::new();
        let mut active = std::collections::HashMap::new();
        let g = reconcile_images(&msg, &mut transmitted, &mut active);
        assert!(!g.contains("a=p"), "no place op for an unaddressable rect: {g:?}");
        assert!(active.is_empty());
    }

    #[test]
    fn deletes_placement_that_disappeared() {
        let mut transmitted = std::collections::HashSet::new();
        let mut active = std::collections::HashMap::new();
        active.insert(place_key(2, 3), (7u64, 2, 3, 4u16, 2u16));
        let g = reconcile_images(&frame_with(Vec::new()), &mut transmitted, &mut active);
        assert!(g.contains("a=d,d=i,i=7"), "stale placement deleted: {g:?}");
        assert!(active.is_empty());
    }

    #[test]
    fn terminal_client_caps_returns_correct_values() {
        use crate::protocol::CLIENT_PROTO;
        let msg = terminal_client_caps(false);
        match msg {
            ClientMsg::ClientCaps { proto, client, touch, kitty_graphics } => {
                assert_eq!(proto, CLIENT_PROTO);
                assert_eq!(client, "terminal");
                assert!(!touch);
                assert!(!kitty_graphics);
            }
            _ => panic!("expected ClientCaps message"),
        }
    }

    // The page keys must leave the real client as the bytes scrollkeys.rs
    // claims; session tests inject those bytes directly, so pin the encoder.
    #[test]
    fn a_dialog_gets_plain_keys_whatever_is_held() {
        // The exact bytes that SessionCore's confirm dialogs accept.
        assert_eq!(dialog_key(KeyCode::Right), b"\x1b[C");
        assert_eq!(dialog_key(KeyCode::Left), b"\x1b[D");
        assert_eq!(dialog_key(KeyCode::Tab), b"\t");
        assert_eq!(dialog_key(KeyCode::BackTab), b"\x1b[Z");
    }

    #[test]
    fn page_keys_encode_as_scrollkeys_expects() {
        use crate::scrollkeys::{classify, ScrollKey};
        let none = KeyModifiers::NONE;
        let shift = KeyModifiers::SHIFT;
        let cases = [
            (KeyCode::PageUp, none, ScrollKey::PageUp),
            (KeyCode::PageDown, none, ScrollKey::PageDown),
            (KeyCode::PageUp, shift, ScrollKey::ShiftPageUp),
            (KeyCode::PageDown, shift, ScrollKey::ShiftPageDown),
            (KeyCode::Home, none, ScrollKey::Home),
            (KeyCode::End, none, ScrollKey::End),
        ];
        for (code, mods, want) in cases {
            assert_eq!(classify(&encode_key(code, mods)), Some(want), "{code:?} {mods:?}");
        }
        assert_eq!(classify(&encode_key(KeyCode::Up, none)), None);
        assert_eq!(encode_key(KeyCode::Delete, none), b"\x1b[3~");
        assert_eq!(encode_key(KeyCode::PageUp, none), b"\x1b[5~");
        assert_eq!(encode_key(KeyCode::PageDown, none), b"\x1b[6~");
        let ctrl = KeyModifiers::CONTROL;
        let alt = KeyModifiers::ALT;
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(encode_key(KeyCode::PageUp, ctrl), b"\x1b[5;5~");
        assert_eq!(encode_key(KeyCode::PageDown, alt), b"\x1b[6;3~");
        assert_eq!(encode_key(KeyCode::PageUp, ctrl_shift), b"\x1b[5;6~");
        assert_eq!(encode_key(KeyCode::PageUp, alt), b"\x1b[5;3~");
        assert_eq!(encode_key(KeyCode::PageDown, ctrl_shift), b"\x1b[6;6~");
        for (code, mods) in [
            (KeyCode::PageUp, ctrl),
            (KeyCode::PageDown, alt),
            (KeyCode::PageUp, ctrl_shift),
            (KeyCode::PageDown, ctrl_shift),
            (KeyCode::PageUp, alt),
        ] {
            assert_eq!(classify(&encode_key(code, mods)), None, "{code:?} {mods:?}");
        }
    }

    #[test]
    fn every_key_reaches_the_app() {
        let none = KeyModifiers::NONE;
        let shift = KeyModifiers::SHIFT;
        let alt = KeyModifiers::ALT;
        let ctrl = KeyModifiers::CONTROL;
        let shift_alt = KeyModifiers::SHIFT | KeyModifiers::ALT;
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let ctrl_shift_alt = KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT;

        let cases: Vec<(KeyCode, KeyModifiers, &[u8])> = vec![
            // Up, Right, Home, End, Insert, Delete, PageUp, F1, F4, F5, F12
            // plain and with m = 2 to 8
            (KeyCode::Up, none, b"\x1b[A"),
            (KeyCode::Up, shift, b"\x1b[1;2A"),
            (KeyCode::Up, alt, b"\x1b[1;3A"),
            (KeyCode::Up, shift_alt, b"\x1b[1;4A"),
            (KeyCode::Up, ctrl, b"\x1b[1;5A"),
            (KeyCode::Up, ctrl_shift, b"\x1b[1;6A"),
            (KeyCode::Up, ctrl_alt, b"\x1b[1;7A"),
            (KeyCode::Up, ctrl_shift_alt, b"\x1b[1;8A"),
            (KeyCode::Right, none, b"\x1b[C"),
            (KeyCode::Right, shift, b"\x1b[1;2C"),
            (KeyCode::Right, alt, b"\x1b[1;3C"),
            (KeyCode::Right, shift_alt, b"\x1b[1;4C"),
            (KeyCode::Right, ctrl, b"\x1b[1;5C"),
            (KeyCode::Right, ctrl_shift, b"\x1b[1;6C"),
            (KeyCode::Right, ctrl_alt, b"\x1b[1;7C"),
            (KeyCode::Right, ctrl_shift_alt, b"\x1b[1;8C"),
            (KeyCode::Home, none, b"\x1b[H"),
            (KeyCode::Home, shift, b"\x1b[1;2H"),
            (KeyCode::Home, alt, b"\x1b[1;3H"),
            (KeyCode::Home, shift_alt, b"\x1b[1;4H"),
            (KeyCode::Home, ctrl, b"\x1b[1;5H"),
            (KeyCode::Home, ctrl_shift, b"\x1b[1;6H"),
            (KeyCode::Home, ctrl_alt, b"\x1b[1;7H"),
            (KeyCode::Home, ctrl_shift_alt, b"\x1b[1;8H"),
            (KeyCode::End, none, b"\x1b[F"),
            (KeyCode::End, shift, b"\x1b[1;2F"),
            (KeyCode::End, alt, b"\x1b[1;3F"),
            (KeyCode::End, shift_alt, b"\x1b[1;4F"),
            (KeyCode::End, ctrl, b"\x1b[1;5F"),
            (KeyCode::End, ctrl_shift, b"\x1b[1;6F"),
            (KeyCode::End, ctrl_alt, b"\x1b[1;7F"),
            (KeyCode::End, ctrl_shift_alt, b"\x1b[1;8F"),
            (KeyCode::Insert, none, b"\x1b[2~"),
            (KeyCode::Insert, shift, b"\x1b[2;2~"),
            (KeyCode::Insert, alt, b"\x1b[2;3~"),
            (KeyCode::Insert, shift_alt, b"\x1b[2;4~"),
            (KeyCode::Insert, ctrl, b"\x1b[2;5~"),
            (KeyCode::Insert, ctrl_shift, b"\x1b[2;6~"),
            (KeyCode::Insert, ctrl_alt, b"\x1b[2;7~"),
            (KeyCode::Insert, ctrl_shift_alt, b"\x1b[2;8~"),
            (KeyCode::Delete, none, b"\x1b[3~"),
            (KeyCode::Delete, shift, b"\x1b[3;2~"),
            (KeyCode::Delete, alt, b"\x1b[3;3~"),
            (KeyCode::Delete, shift_alt, b"\x1b[3;4~"),
            (KeyCode::Delete, ctrl, b"\x1b[3;5~"),
            (KeyCode::Delete, ctrl_shift, b"\x1b[3;6~"),
            (KeyCode::Delete, ctrl_alt, b"\x1b[3;7~"),
            (KeyCode::Delete, ctrl_shift_alt, b"\x1b[3;8~"),
            (KeyCode::PageUp, none, b"\x1b[5~"),
            (KeyCode::PageUp, shift, b"\x1b[5;2~"),
            (KeyCode::PageUp, alt, b"\x1b[5;3~"),
            (KeyCode::PageUp, shift_alt, b"\x1b[5;4~"),
            (KeyCode::PageUp, ctrl, b"\x1b[5;5~"),
            (KeyCode::PageUp, ctrl_shift, b"\x1b[5;6~"),
            (KeyCode::PageUp, ctrl_alt, b"\x1b[5;7~"),
            (KeyCode::PageUp, ctrl_shift_alt, b"\x1b[5;8~"),
            (KeyCode::F(1), none, b"\x1bOP"),
            (KeyCode::F(1), shift, b"\x1b[1;2P"),
            (KeyCode::F(1), alt, b"\x1b[1;3P"),
            (KeyCode::F(1), shift_alt, b"\x1b[1;4P"),
            (KeyCode::F(1), ctrl, b"\x1b[1;5P"),
            (KeyCode::F(1), ctrl_shift, b"\x1b[1;6P"),
            (KeyCode::F(1), ctrl_alt, b"\x1b[1;7P"),
            (KeyCode::F(1), ctrl_shift_alt, b"\x1b[1;8P"),
            (KeyCode::F(4), none, b"\x1bOS"),
            (KeyCode::F(4), shift, b"\x1b[1;2S"),
            (KeyCode::F(4), alt, b"\x1b[1;3S"),
            (KeyCode::F(4), shift_alt, b"\x1b[1;4S"),
            (KeyCode::F(4), ctrl, b"\x1b[1;5S"),
            (KeyCode::F(4), ctrl_shift, b"\x1b[1;6S"),
            (KeyCode::F(4), ctrl_alt, b"\x1b[1;7S"),
            (KeyCode::F(4), ctrl_shift_alt, b"\x1b[1;8S"),
            (KeyCode::F(5), none, b"\x1b[15~"),
            (KeyCode::F(5), shift, b"\x1b[15;2~"),
            (KeyCode::F(5), alt, b"\x1b[15;3~"),
            (KeyCode::F(5), shift_alt, b"\x1b[15;4~"),
            (KeyCode::F(5), ctrl, b"\x1b[15;5~"),
            (KeyCode::F(5), ctrl_shift, b"\x1b[15;6~"),
            (KeyCode::F(5), ctrl_alt, b"\x1b[15;7~"),
            (KeyCode::F(5), ctrl_shift_alt, b"\x1b[15;8~"),
            (KeyCode::F(12), none, b"\x1b[24~"),
            (KeyCode::F(12), shift, b"\x1b[24;2~"),
            (KeyCode::F(12), alt, b"\x1b[24;3~"),
            (KeyCode::F(12), shift_alt, b"\x1b[24;4~"),
            (KeyCode::F(12), ctrl, b"\x1b[24;5~"),
            (KeyCode::F(12), ctrl_shift, b"\x1b[24;6~"),
            (KeyCode::F(12), ctrl_alt, b"\x1b[24;7~"),
            (KeyCode::F(12), ctrl_shift_alt, b"\x1b[24;8~"),
            // every other F key and arrow plain
            (KeyCode::Down, none, b"\x1b[B"),
            (KeyCode::Left, none, b"\x1b[D"),
            (KeyCode::F(2), none, b"\x1bOQ"),
            (KeyCode::F(3), none, b"\x1bOR"),
            (KeyCode::F(6), none, b"\x1b[17~"),
            (KeyCode::F(7), none, b"\x1b[18~"),
            (KeyCode::F(8), none, b"\x1b[19~"),
            (KeyCode::F(9), none, b"\x1b[20~"),
            (KeyCode::F(10), none, b"\x1b[21~"),
            (KeyCode::F(11), none, b"\x1b[23~"),
            // Enter, Tab, Backspace, Esc plain and with Alt; Enter with Shift and with Ctrl; BackTab
            (KeyCode::Enter, none, b"\r"),
            (KeyCode::Enter, alt, b"\x1b\r"),
            (KeyCode::Enter, shift, b"\r"),
            (KeyCode::Enter, ctrl, b"\r"),
            (KeyCode::Tab, none, b"\t"),
            (KeyCode::Tab, alt, b"\x1b\t"),
            (KeyCode::Backspace, none, b"\x7f"),
            (KeyCode::Backspace, alt, b"\x1b\x7f"),
            (KeyCode::Esc, none, b"\x1b"),
            (KeyCode::Esc, alt, b"\x1b\x1b"),
            (KeyCode::BackTab, none, b"\x1b[Z"),
            // b, B, 1, space and an accented e with Alt; Ctrl+a, Ctrl+z, Ctrl+Alt+a
            (KeyCode::Char('b'), alt, b"\x1bb"),
            (KeyCode::Char('B'), alt, b"\x1bB"),
            (KeyCode::Char('1'), alt, b"\x1b1"),
            (KeyCode::Char(' '), alt, b"\x1b "),
            (KeyCode::Char('\u{00e9}'), alt, "\x1bé".as_bytes()),
            (KeyCode::Char('a'), ctrl, b"\x01"),
            (KeyCode::Char('z'), ctrl, b"\x1a"),
            (KeyCode::Char('a'), ctrl_alt, b"\x1b\x01"),
            // every character of the Ctrl list, and 1, 9 and an accented e with Ctrl
            (KeyCode::Char('a'), ctrl, b"\x01"),
            (KeyCode::Char('z'), ctrl, b"\x1a"),
            (KeyCode::Char('A'), ctrl, b"\x01"),
            (KeyCode::Char('Z'), ctrl, b"\x1a"),
            (KeyCode::Char(' '), ctrl, b"\x00"),
            (KeyCode::Char('@'), ctrl, b"\x00"),
            (KeyCode::Char('2'), ctrl, b"\x00"),
            (KeyCode::Char('['), ctrl, b"\x1b"),
            (KeyCode::Char('3'), ctrl, b"\x1b"),
            (KeyCode::Char('\\'), ctrl, b"\x1c"),
            (KeyCode::Char('4'), ctrl, b"\x1c"),
            (KeyCode::Char(']'), ctrl, b"\x1d"),
            (KeyCode::Char('5'), ctrl, b"\x1d"),
            (KeyCode::Char('^'), ctrl, b"\x1e"),
            (KeyCode::Char('6'), ctrl, b"\x1e"),
            (KeyCode::Char('_'), ctrl, b"\x1f"),
            (KeyCode::Char('7'), ctrl, b"\x1f"),
            (KeyCode::Char('/'), ctrl, b"\x1f"),
            (KeyCode::Char('-'), ctrl, b"\x1f"),
            (KeyCode::Char('?'), ctrl, b"\x7f"),
            (KeyCode::Char('8'), ctrl, b"\x7f"),
            (KeyCode::Char('1'), ctrl, b"1"),
            (KeyCode::Char('9'), ctrl, b"9"),
            (KeyCode::Char('\u{00e9}'), ctrl, "\u{00e9}".as_bytes()),
        ];

        for (code, mods, want) in cases {
            let got = encode_key(code, mods);
            assert_eq!(got.as_slice(), want, "key {code:?} mods {mods:?}");
        }
    }

    #[test]
    fn leader_then_space_opens_spotlight() {
        let mut leader = true;
        let none = KeyModifiers::NONE;
        match leader_key(&mut leader, KeyCode::Char(' '), none) {
            Some(ClientMsg::ToggleSpotlight) => {}
            got => panic!("expected ToggleSpotlight, got {got:?}"),
        }
        assert!(!leader, "leader is consumed");
    }

    #[test]
    fn leader_then_ctrl_space_sends_nul() {
        let mut leader = true;
        let ctrl = KeyModifiers::CONTROL;
        match leader_key(&mut leader, KeyCode::Char(' '), ctrl) {
            Some(ClientMsg::Key(bytes)) if bytes == vec![0] => {}
            got => panic!("expected Key(vec![0]), got {got:?}"),
        }
        assert!(!leader);
    }

    #[test]
    fn leader_then_null_sends_nul() {
        let mut leader = true;
        match leader_key(&mut leader, KeyCode::Null, KeyModifiers::NONE) {
            Some(ClientMsg::Key(bytes)) if bytes == vec![0] => {}
            got => panic!("expected Key(vec![0]), got {got:?}"),
        }
        assert!(!leader);
    }

    #[test]
    fn ctrl_space_arms_leader_when_not_armed() {
        let mut leader = false;
        let ctrl = KeyModifiers::CONTROL;
        match leader_key(&mut leader, KeyCode::Char(' '), ctrl) {
            None => {}
            got => panic!("expected None, got {got:?}"),
        }
        assert!(leader);
    }
}

