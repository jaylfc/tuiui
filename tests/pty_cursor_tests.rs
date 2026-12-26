//! Issue #52: the text cursor of a focused PTY window must be visible.
//! The real terminal cursor is hidden, so the compositor path has to paint it.

use tuiui::compositor::Compositor;
use tuiui::config::Config;
use tuiui::session::{ClientMsg, SessionCore};

fn find(buf: &tuiui::buffer::CellBuffer, s: &str) -> Option<(i32, i32)> {
    let chars: Vec<char> = s.chars().collect();
    for y in 0..buf.height() {
        'x: for x in 0..buf.width() {
            for (i, c) in chars.iter().enumerate() {
                if buf.get(x + i as i32, y).map(|c2| c2.ch) != Some(*c) {
                    continue 'x;
                }
            }
            return Some((x, y));
        }
    }
    None
}

#[test]
fn focused_pty_window_paints_its_text_cursor() {
    let mut core = SessionCore::new(80, 24, Config::default());
    core.apply(ClientMsg::Launch {
        name: "cur".into(),
        command: "sh".into(),
        args: vec!["-c".into(), "printf 'zq'; sleep 5".into()],
        cwd: None,
        maximized: false,
        answers: vec![],
        answer_timeout: 60,
        token: None,
    });
    let mut comp = Compositor::new(80, 24);
    let mut hit = None;
    for _ in 0..150 {
        let frame = core.build_frame();
        let buf = comp.composite(&frame.layers, None).clone();
        if let Some(p) = find(&buf, "zq") {
            hit = Some((buf, p));
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (buf, (x, y)) = hit.expect("app output never appeared");
    // The cursor sits in the cell right after the printed text.
    let at_cursor = buf.get(x + 2, y).unwrap();
    let text = buf.get(x, y).unwrap();
    assert!(
        at_cursor.attrs.inverse != text.attrs.inverse,
        "cursor cell after 'zq' should be painted inverse (cursor invisible)"
    );
    core.shutdown();
}
