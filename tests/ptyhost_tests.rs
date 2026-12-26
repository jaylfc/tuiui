use tuiui::ptyhost::AppInstance;
use std::time::Duration;

#[test]
fn spawns_and_captures_output() {
    // child prints "READY" then sleeps; we read the parsed grid
    let mut app = AppInstance::spawn("sh", &["-c".into(), "printf READY; sleep 1".into()], 20, 5, None, None, None).unwrap();
    // give the reader thread a moment
    std::thread::sleep(Duration::from_millis(300));
    let grid = app.snapshot();
    let row0: String = (0..20).map(|x| grid.get(x, 0).map(|c| c.ch).unwrap_or(' ')).collect();
    assert!(row0.starts_with("READY"), "got: {:?}", row0);
    app.kill();
}

#[test]
fn resize_changes_grid_dims() {
    let mut app = AppInstance::spawn("sh", &["-c".into(), "sleep 1".into()], 20, 5, None, None, None).unwrap();
    app.resize(30, 8);
    let grid = app.snapshot();
    assert_eq!(grid.width(), 30);
    assert_eq!(grid.height(), 8);
    app.kill();
}

/// Spawn an app that enters the alternate screen (optionally with DECCKM
/// application cursor keys), then hex-dumps the first `n` bytes it reads.
fn alt_screen_reader(decckm: bool, n: usize) -> AppInstance {
    let modes = if decckm { "\\033[?1049h\\033[?1h" } else { "\\033[?1049h" };
    let script =
        format!("printf '{modes}'; stty raw -echo; printf READY; dd bs=1 count={n} 2>/dev/null | od -An -tx1; sleep 3");
    let app = AppInstance::spawn("sh", &["-c".into(), script], 60, 5, None, None, None).unwrap();
    wait_for_text(&app, "READY", std::time::Instant::now() + Duration::from_secs(5));
    app
}

/// The screen as one line with whitespace collapsed (BSD `od` pads wider
/// than GNU `od`, so compare byte dumps space-insensitively).
fn screen_text(app: &AppInstance) -> String {
    let (lines, _) = app.read_text(0, 1000);
    lines.join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Polls the screen until it shows `want`; panics with the screen at `deadline`.
fn wait_for_text(app: &AppInstance, want: &str, deadline: std::time::Instant) -> String {
    loop {
        let t = screen_text(app);
        if t.contains(want) {
            return t;
        }
        assert!(std::time::Instant::now() < deadline, "no {want:?} before the deadline, screen: {t:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

// A full-screen app on the alternate screen that did not ask for mouse
// reporting (agy, less, many Ink TUIs) has no scrollback: the wheel must reach
// it as cursor keys, like kitty/xterm's alternate-scroll mode (DECSET 1007).
#[test]
fn wheel_on_alt_screen_without_mouse_mode_sends_arrow_keys() {
    let mut app = alt_screen_reader(false, 6);
    app.scroll(1); // wheel up one line -> ESC [ A
    app.scroll(-1); // wheel down one line -> ESC [ B
    let t = wait_for_text(&app, "1b 5b 42", std::time::Instant::now() + Duration::from_secs(3));
    assert!(t.contains("1b 5b 41 1b 5b 42"), "app read: {t:?}");
    app.kill();
}

#[test]
fn wheel_on_alt_screen_honours_application_cursor_keys() {
    let mut app = alt_screen_reader(true, 6);
    app.scroll(2); // two lines up -> ESC O A twice
    let t = wait_for_text(&app, "1b 4f 41 1b 4f 41", std::time::Instant::now() + Duration::from_secs(3));
    assert!(t.contains("1b 4f 41 1b 4f 41"), "app read: {t:?}");
    app.kill();
}

// The primary screen keeps the scrollback behaviour: nothing is typed into
// the app, the view moves into history instead.
#[test]
fn wheel_on_primary_screen_scrolls_history() {
    let mut app = AppInstance::spawn("sh", &["-c".into(), "seq 1 40; printf READY; sleep 3".into()], 20, 5, None, None, None).unwrap();
    wait_for_text(&app, "READY", std::time::Instant::now() + Duration::from_secs(5));
    let row0 = |app: &AppInstance| -> String {
        let g = app.snapshot();
        (0..g.width()).map(|x| g.get(x, 0).map(|c| c.ch).unwrap_or(' ')).collect::<String>().trim().to_string()
    };
    // 40 lines in a 5-row screen: rows show 37..40 and the empty prompt line.
    assert_eq!(row0(&app), "37");
    assert_eq!(app.scroll(3), 3, "display offset moves into scrollback");
    assert_eq!(row0(&app), "34", "the snapshot must show the scrolled-back view");
    app.scroll(-3);
    assert_eq!(row0(&app), "37", "scrolling back down returns to the live screen");
    app.kill();
}
