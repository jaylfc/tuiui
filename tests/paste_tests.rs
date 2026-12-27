//! Bracketed paste: the client frames pasted text, the daemon strips the
//! markers for apps that never enabled DECSET 2004.

use tuiui::compositor::Compositor;
use tuiui::config::Config;
use tuiui::paste::{paste_bytes, paste_reaches_app, prepare_paste};
use tuiui::protocol::Flags;
use tuiui::session::{ClientMsg, SessionCore};

const START: &[u8] = b"\x1b[200~";
const END: &[u8] = b"\x1b[201~";

fn framed(text: &str) -> Vec<u8> {
    [START, text.as_bytes(), END].concat()
}

#[test]
fn paste_bytes_wraps_text_in_markers() {
    assert_eq!(paste_bytes("hello"), framed("hello"));
}

#[test]
fn paste_bytes_keeps_multiline_as_one_write() {
    let out = paste_bytes("a\nb\r\nc");
    assert_eq!(out, framed("a\nb\r\nc"));
}

#[test]
fn prepare_paste_keeps_frame_when_app_wants_it() {
    let f = framed("x\ny");
    assert_eq!(prepare_paste(&f, true), f);
}

#[test]
fn prepare_paste_strips_markers_when_app_does_not_want_it() {
    assert_eq!(prepare_paste(&framed("x\ny"), false), b"x\ny".to_vec());
}

#[test]
fn prepare_paste_leaves_non_paste_bytes_alone() {
    for b in [&b"a"[..], b"\x1b[A", b"", b"\x1b[200~unterminated"] {
        assert_eq!(prepare_paste(b, false), b.to_vec());
        assert_eq!(prepare_paste(b, true), b.to_vec());
    }
}

#[test]
fn prepare_paste_leaves_two_frames_or_stray_end_marker_alone() {
    let two = [framed("a"), framed("b")].concat();
    assert_eq!(prepare_paste(&two, false), two);
    let stray = [START, b"a", END, b"b", END].concat();
    assert_eq!(prepare_paste(&stray, false), stray);
}

#[test]
fn paste_reaches_app_only_when_no_widget_has_focus() {
    assert!(paste_reaches_app(&Flags::default()));
    for set in [
        |f: &mut Flags| f.launcher_open = true,
        |f: &mut Flags| f.spotlight_open = true,
        |f: &mut Flags| f.store_focused = true,
        |f: &mut Flags| f.settings_focused = true,
        |f: &mut Flags| f.dirpicker_open = true,
        |f: &mut Flags| f.filemanager_focused = true,
        |f: &mut Flags| f.renaming = true,
        |f: &mut Flags| f.desktop_editing = true,
        |f: &mut Flags| f.confirm_close = true,
    ] {
        let mut f = Flags::default();
        set(&mut f);
        assert!(!paste_reaches_app(&f));
    }
}

fn screen_text(core: &mut SessionCore, comp: &mut Compositor) -> String {
    let frame = core.build_frame();
    let buf = comp.composite(&frame.layers, None).clone();
    let mut s = String::new();
    for y in 0..buf.height() {
        for x in 0..buf.width() {
            s.push(buf.get(x, y).map(|c| c.ch).unwrap_or(' '));
        }
        s.push('\n');
    }
    s
}

fn run_paste(script: &str, expect_2004: bool) -> String {
    let mut core = SessionCore::new(80, 24, Config::default());
    core.apply(ClientMsg::Launch {
        name: "p".into(),
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        maximized: false,
        answers: vec![],
        answer_timeout: 60,
        token: None,
    });
    let mut comp = Compositor::new(80, 24);
    // Wait for the app to be ready (prints READY after setting its modes).
    for _ in 0..200 {
        if screen_text(&mut core, &mut comp).contains("READY") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if expect_2004 {
        // The mode flag must have reached the host before we paste.
        for _ in 0..100 {
            if core.focused_app_bracketed_paste_for_test() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(core.focused_app_bracketed_paste_for_test());
    } else {
        assert!(!core.focused_app_bracketed_paste_for_test());
    }
    core.apply(ClientMsg::Key(framed("hello\n")));
    let mut text = String::new();
    for _ in 0..200 {
        text = screen_text(&mut core, &mut comp);
        if text.contains("hello") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    text
}

#[test]
fn app_with_2004_receives_the_markers() {
    let t = run_paste(r#"stty -echo; printf '\033[?2004h'; echo READY; exec cat -v"#, true);
    assert!(t.contains("^[[200~hello"), "markers missing:\n{t}");
}

#[test]
fn app_without_2004_receives_plain_text() {
    let t = run_paste("stty -echo; echo READY; exec cat -v", false);
    assert!(t.contains("hello"), "text missing:\n{t}");
    assert!(!t.contains("^[[200~"), "markers leaked:\n{t}");
}

#[test]
fn huge_paste_is_clipped_on_a_char_boundary_and_fits_the_client_line_cap() {
    use tuiui::paste::{paste_bytes, MAX_PASTE_BYTES};
    // Multi-byte chars so a naive byte cut would split one.
    // A one-byte prefix puts the 192 KiB cut in the middle of an "é", so the
    // char-boundary backoff must run.
    let text = format!("a{}", "é".repeat(MAX_PASTE_BYTES));
    let bytes = paste_bytes(&text);
    let inner = &bytes[6..bytes.len() - 6];
    assert!(inner.len() <= MAX_PASTE_BYTES);
    assert_eq!(inner.len(), MAX_PASTE_BYTES - 1, "the cut backs off one byte to the char boundary");
    assert!(std::str::from_utf8(inner).is_ok(), "clip must land on a char boundary");
    let msg = serde_json::to_string(&tuiui::session::ClientMsg::Key(bytes)).unwrap();
    assert!(msg.len() < tuiui::protocol::MAX_CLIENT_LINE, "framed paste line {} must fit the 1 MiB cap", msg.len());
}
