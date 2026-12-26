use tuiui::chrome::DockKind;
use tuiui::session::{SessionCore, ClientMsg, ClientCapsInfo};
use tuiui::config::{AppEntry, Config};
use tuiui::geometry::Point;

#[test]
fn launching_app_creates_window_and_dock_entry() {
    let mut core = SessionCore::new(80, 24, Config::default());
    core.apply(ClientMsg::Launch { name: "shell".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 2".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    let frame = core.build_frame();
    // a window layer + menubar + dock present
    assert!(frame.layers.len() >= 3);
    assert_eq!(core.window_count(), 1);
    core.shutdown();
}

#[test]
fn click_dock_focuses_window() {
    let mut core = SessionCore::new(80, 24, Config::default());
    core.apply(ClientMsg::Launch { name: "a".into(), command: "sh".into(), args: vec!["-c".into(),"sleep 2".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    core.apply(ClientMsg::Launch { name: "b".into(), command: "sh".into(), args: vec!["-c".into(),"sleep 2".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    // dock_regions returns (pill_index, Rect); apps "a" and "b" each get their own pill
    let items = core.dock_items_for_test();
    let regions = core.dock_regions();
    let (idx, r) = regions[0];
    // Extract the WindowId from the first pill (must be a Single since names differ)
    let first_id = match &items[idx].kind {
        DockKind::Single(id) => *id,
        DockKind::Group(_, ids) => ids[0],
    };
    core.apply(ClientMsg::MouseDown(Point::new(r.x, r.y)));
    assert_eq!(core.focused(), Some(first_id));
    core.shutdown();
}

#[test]
fn clicking_power_button_opens_menu_without_quitting() {
    let mut core = SessionCore::new(80, 24, Config::default());
    assert!(!core.quit_requested());
    assert!(!core.power_menu_open());
    // The power button (host name + ▾) is right-aligned, so the far-right cell of
    // the menubar is always inside it regardless of the host-name length.
    core.apply(ClientMsg::MouseDown(Point::new(79, 0)));
    assert!(core.power_menu_open(), "power button should open the menu");
    assert!(!core.quit_requested(), "opening the menu must not quit immediately");
    // A click elsewhere dismisses the menu.
    core.apply(ClientMsg::MouseDown(Point::new(1, 12)));
    assert!(!core.power_menu_open(), "click outside should dismiss the menu");
    core.shutdown();
}

#[test]
fn spotlight_launches_selected_app() {
    let mut core = SessionCore::new(80, 24, Config::default());
    assert!(!core.spotlight_open());
    core.apply(ClientMsg::ToggleSpotlight);
    assert!(core.spotlight_open());
    let before = core.window_count();
    core.apply(ClientMsg::LauncherEnter); // launch highlighted (the default shell)
    assert!(!core.launcher_open());
    assert_eq!(core.window_count(), before + 1);
    core.shutdown();
}

#[test]
fn open_store_creates_focused_store_window() {
    let mut core = SessionCore::new(120, 40, Config::default());
    assert!(!core.focused_is_store());
    core.apply(ClientMsg::OpenStore);
    assert!(core.focused_is_store());
    let n = core.window_count();
    // opening again focuses the same window, doesn't make a second
    core.apply(ClientMsg::OpenStore);
    assert_eq!(core.window_count(), n);
    core.apply(ClientMsg::StoreClose);
    assert!(!core.focused_is_store());
    core.shutdown();
}

#[test]
fn open_settings_creates_focused_settings_window() {
    let mut core = SessionCore::new(120, 40, Config::default());
    assert!(!core.focused_is_settings());
    core.apply(ClientMsg::OpenSettings);
    assert!(core.focused_is_settings());
    core.apply(ClientMsg::SettingsClose);
    assert!(!core.focused_is_settings());
    core.shutdown();
}

#[test]
fn image_window_emits_a_visible_placement() {
    // Write a tiny real PNG to a temp file.
    let dir = std::env::temp_dir().join(format!("tuiui-img-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("x.png");
    let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 255]));
    image::DynamicImage::ImageRgba8(img).save(&path).unwrap();

    // Disable the desktop so the only image placement is the ImageView's (desktop
    // icons now emit their own image placements).
    let mut core = SessionCore::new(80, 24, Config { apps: vec![], desktop_enabled: false, ..Config::default() });
    core.apply(ClientMsg::OpenImage(path.to_string_lossy().to_string()));
    let frame = core.build_frame();
    assert_eq!(frame.images.len(), 1, "one image placement");
    assert!(frame.images[0].visible, "unobstructed → visible");
    assert!(frame.images[0].cols >= 1 && frame.images[0].rows >= 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_manager_emits_thumbnail_placement_for_image() {
    let dir = std::env::temp_dir().join(format!("tuiui-fmthumb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([1, 2, 3, 255]));
    image::DynamicImage::ImageRgba8(img).save(dir.join("p.png")).unwrap();

    let mut core = SessionCore::new(100, 30, Config::default());
    core.apply(ClientMsg::OpenFileManager);
    // navigate the FM into our temp dir by faking it: open at temp via a second open
    core.open_filemanager_at(dir.clone()); // test helper below
    // Thumbnails load on a background thread now; pump until it arrives.
    let frame = pump_until_image(&mut core);
    assert!(frame.images.iter().any(|p| p.cols >= 1), "expected a thumbnail placement");
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_manager_emits_role_icon_placement_for_non_image_entry() {
    // A folder with only non-image entries (a text file and a subfolder) —
    // these have no real thumbnail, so the Icon view should place the shared
    // per-role tile (same image id for every entry of that role) instead of
    // falling back to a bare glyph.
    let dir = std::env::temp_dir().join(format!("tuiui-fmrole-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("note.txt"), b"hello").unwrap();
    std::fs::create_dir(dir.join("sub")).unwrap();

    let mut core = SessionCore::new(100, 30, Config::default());
    core.apply(ClientMsg::OpenFileManager);
    core.open_filemanager_at(dir.clone());
    // Role icons are pre-generated (no background loader involved), so a
    // single build_frame right after opening should already carry them.
    let frame = core.build_frame();
    assert!(
        frame.images.iter().any(|p| p.cols >= 1),
        "expected a role-icon placement for the non-image entries"
    );
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Drive the background thumbnail loader until `build_frame` emits an image
/// placement (or a timeout), returning that frame.
fn pump_until_image(core: &mut SessionCore) -> tuiui::session::Frame {
    for _ in 0..200 {
        core.pump_thumbnails();
        let frame = core.build_frame();
        if frame.images.iter().any(|p| p.cols >= 1) {
            return frame;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    core.build_frame()
}

#[test]
fn desktop_click_selects_and_double_click_opens_files() {
    let dir = std::env::temp_dir().join(format!("tuiui-deskwire-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir(dir.join("proj")).unwrap();

    // Point the desktop at our temp dir via a test helper.
    let mut core = SessionCore::new(100, 30, Config { desktop_pins: vec![], ..Config::default() });
    core.set_desktop_dir_for_test(dir.clone()); // reloads desktop at `dir`
    // "proj" is the only icon (idx 0); derive a point inside its tile (the layout
    // is right-aligned, so don't assume top-left).
    let tr = core.desktop_icon_tile_for_test(0);
    let p = tuiui::geometry::Point::new(tr.x + 1, tr.y + 1);
    core.apply(ClientMsg::MouseDown(p));
    assert_eq!(core.desktop_selection_len_for_test(), 1);
    let before = core.window_count();
    core.apply(ClientMsg::MouseDouble(p));
    assert_eq!(core.window_count(), before + 1); // a Files window opened on the folder
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn desktop_new_folder_via_menu_creates_dir() {
    let dir = std::env::temp_dir().join(format!("tuiui-deskmk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut core = SessionCore::new(100, 30, Config { desktop_pins: vec![], ..Config::default() });
    core.set_desktop_dir_for_test(dir.clone());
    core.apply(ClientMsg::MouseRightDown(tuiui::geometry::Point::new(60, 20))); // empty desktop menu
    // Drive new-folder directly via the editing messages (menu click tested in unit tests):
    core.begin_desktop_new_folder_for_test();
    for c in "Stuff".chars() {
        core.apply(ClientMsg::DesktopChar(c));
    }
    core.apply(ClientMsg::DesktopCommit);
    assert!(dir.join("Stuff").is_dir());
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn right_click_fm_entry_opens_context_menu() {
    let dir = std::env::temp_dir().join(format!("tuiui-fmctx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("entry.txt"), b"hi").unwrap();

    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::OpenFileManager);
    core.open_filemanager_at(dir.clone());
    assert!(!core.focused_fm_context_open_for_test());
    // The FM window opens at rect (15, 2, 90, 30) for a 120x40 screen, so its
    // content rect is (16, 3, 88, 28). Icon view's first tile sits at local
    // (16, 2)..(30, 8); (18, 2) lands inside it (row 0, col 0 → entry 0).
    let p = Point::new(16 + 18, 3 + 2);
    core.apply(ClientMsg::MouseRightDown(p));
    assert!(core.focused_fm_context_open_for_test(), "right-click on the entry opens the context menu");
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn right_click_fm_toolbar_does_not_open_context_menu() {
    let dir = std::env::temp_dir().join(format!("tuiui-fmctx2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("entry.txt"), b"hi").unwrap();

    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::OpenFileManager);
    core.open_filemanager_at(dir.clone());
    // The toolbar row (local y = 0) is a non-entry hit — v1 does nothing.
    let p = Point::new(16 + 18, 3);
    core.apply(ClientMsg::MouseRightDown(p));
    assert!(!core.focused_fm_context_open_for_test());
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn open_file_manager_creates_focused_window_and_is_single_instance() {
    let mut core = SessionCore::new(120, 40, Config::default());
    assert!(!core.focused_is_filemanager());
    core.apply(ClientMsg::OpenFileManager);
    assert!(core.focused_is_filemanager());
    let n = core.window_count();
    core.apply(ClientMsg::OpenFileManager);
    assert_eq!(core.window_count(), n); // re-focus, not a second window
    core.apply(ClientMsg::FileManagerClose);
    assert!(!core.focused_is_filemanager());
    core.shutdown();
}

#[test]
fn desktop_image_icon_emits_thumbnail_placement() {
    let dir = std::env::temp_dir().join(format!("tuiui-deskthumb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([9, 9, 9, 255]));
    image::DynamicImage::ImageRgba8(img).save(dir.join("p.png")).unwrap();

    let mut core = SessionCore::new(100, 30, Config { desktop_pins: vec![], ..Config::default() });
    core.set_desktop_dir_for_test(dir.clone());
    // Thumbnails load on a background thread now; pump until it arrives.
    let frame = pump_until_image(&mut core);
    assert!(frame.images.iter().any(|pl| pl.cols >= 1), "expected a desktop thumbnail placement");
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn app_graphics_placement_is_emitted_in_frame() {
    // Drive an AppInstance's GraphicsState directly, then assert build_frame emits it.
    let mut core = SessionCore::new(100, 30, Config::default());
    core.apply(ClientMsg::Launch { name: "sh".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    // Inject a placement+image into the launched app's graphics state via a test helper.
    let png = {
        let i = image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255]));
        let mut b = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(i).write_to(&mut b, image::ImageFormat::Png).unwrap();
        b.into_inner()
    };
    core.inject_app_graphics_for_test(&png);
    let frame = core.build_frame();
    assert!(frame.images.iter().any(|p| p.cols >= 1), "expected an app graphics placement");
    core.shutdown();
}

#[test]
fn restore_rebuilds_app_window_from_meta() {
    // Launch an app, push its meta, then simulate a fresh frontend over the SAME
    // in-process host by constructing a new SessionCore around a host that already
    // owns the app. We approximate this by reusing the same core: drop its window
    // mapping, then restore.
    let mut core = SessionCore::new(100, 30, Config::default());
    core.apply(ClientMsg::Launch { name: "shell".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    core.sync_app_meta();
    let before = core.window_count();
    assert_eq!(before, 1);
    // Forget the window (as a fresh frontend would) but keep the app in the host.
    core.forget_windows_for_test();
    assert_eq!(core.window_count(), 0);
    let restored = core.restore_windows_from_host();
    assert_eq!(restored, 1);
    assert_eq!(core.window_count(), 1);
    core.shutdown();
}

#[test]
fn sync_app_meta_records_window_state() {
    let mut core = SessionCore::new(100, 30, Config::default());
    core.apply(ClientMsg::Launch { name: "shell".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    core.sync_app_meta();
    // The app's meta is now populated (non-empty) for restore.
    assert!(core.app_meta_count_for_test() > 0);
    core.shutdown();
}

#[test]
fn cascade_keyboard_launches_app_from_submenu() {
    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::ToggleMenu);
    assert!(core.launcher_open_for_test());
    let before = core.window_count();
    core.apply(ClientMsg::LauncherRight); // descend into the first category
    core.apply(ClientMsg::LauncherEnter); // launch the first app in it
    assert!(!core.launcher_open_for_test()); // menu closed after launch
    assert_eq!(core.window_count(), before + 1);
    core.shutdown();
}

#[test]
fn mode_toggle_switches_view() {
    use tuiui::chrome::menubar_mode_region;
    let mut core = SessionCore::new(120, 40, Config::default());
    assert!(!core.simple_mode());
    let r = menubar_mode_region();
    core.apply(ClientMsg::MouseDown(Point::new(r.x, 0)));
    assert!(core.simple_mode(), "clicking the toggle enters simple mode");
    core.apply(ClientMsg::MouseDown(Point::new(r.x, 0)));
    assert!(!core.simple_mode(), "clicking again returns to desktop");
    core.shutdown();
}

#[test]
fn simple_mode_renders_focused_app_fullscreen_without_desktop() {
    use tuiui::chrome::menubar_mode_region;
    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::Launch { name: "shell".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    core.apply(ClientMsg::MouseDown(Point::new(menubar_mode_region().x, 0)));
    assert!(core.simple_mode());
    let frame = core.build_frame();
    // The focused app's content layer originates at the work area top (row 1),
    // i.e. there is a content layer at y=1 spanning the width.
    assert!(frame.layers.iter().any(|l| l.origin.y == 1 && l.buf.width() == 120),
        "focused app should fill the work-area width at row 1");
    core.shutdown();
}

#[test]
fn app_mouse_area_none_without_mouse_mode() {
    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::Launch { name: "shell".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    // A bare shell hasn't enabled mouse reporting → no app area, passthrough off.
    assert!(core.app_mouse_area().is_none());
    core.shutdown();
}

#[test]
fn app_mouse_area_suppressed_while_launcher_open() {
    // An open overlay (the Go launcher) must take the mouse — even over a focused
    // app — so clicking an app in the menu is never swallowed by passthrough.
    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::Launch { name: "shell".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    core.apply(ClientMsg::ToggleMenu); // open the Go launcher
    assert!(core.launcher_open());
    assert!(core.app_mouse_area().is_none(), "no app passthrough area while the launcher is open");
    core.shutdown();
}

#[test]
fn two_same_app_windows_group_in_dock() {
    let mut core = SessionCore::new(120, 40, Config::default());
    let launch = |c: &mut SessionCore| c.apply(ClientMsg::Launch { name: "Claude".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    launch(&mut core);
    assert_eq!(core.dock_pill_count_for_test(), 1); // one window → one pill
    launch(&mut core);
    assert_eq!(core.dock_pill_count_for_test(), 1); // two Claude → still ONE grouped pill
    assert_eq!(core.window_count(), 2);
    core.shutdown();
}

#[test]
fn rename_changes_label_not_grouping() {
    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::Launch { name: "Claude".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    core.apply(ClientMsg::RenameFocused);
    for c in "appname".chars() { core.apply(ClientMsg::RenameChar(c)); }
    core.apply(ClientMsg::RenameCommit);
    assert_eq!(core.focused_label_for_test(), "appname");
    // a second Claude still groups with the renamed one (same app_key)
    core.apply(ClientMsg::Launch { name: "Claude".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    assert_eq!(core.dock_pill_count_for_test(), 1);
    core.shutdown();
}

#[test]
fn clicking_titlebar_does_not_move_tiled_window() {
    // Regression: a plain click on a tiled window's titlebar (e.g. to rename it)
    // must NOT untile/move the window — only a real drag should.
    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::Launch { name: "a".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    core.apply(ClientMsg::SendToCell(1)); // tile into a grid cell
    let before = core.focused_window_rect_for_test().unwrap();
    // Click (down then up at the SAME titlebar point — no drag motion).
    let p = Point::new(before.x + 2, before.y);
    core.apply(ClientMsg::MouseDown(p));
    core.apply(ClientMsg::MouseUp(p));
    let after = core.focused_window_rect_for_test().unwrap();
    assert_eq!(before, after, "a plain titlebar click must not move/untile a tiled window");
    core.shutdown();
}

#[test]
fn double_click_titlebar_full_sequence_keeps_tiled_window_put() {
    // Faithful repro of a real double-click on a tiled window's titlebar with
    // all-motion mouse: Down, Drag(same p), Up, Double, Up.
    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::Launch { name: "a".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    core.apply(ClientMsg::SendToCell(1));
    let before = core.focused_window_rect_for_test().unwrap();
    let p = Point::new(before.x + 2, before.y);
    core.apply(ClientMsg::MouseDown(p));
    core.apply(ClientMsg::MouseDrag(p));   // all-motion Moved at same cell
    core.apply(ClientMsg::MouseUp(p));
    core.apply(ClientMsg::MouseDouble(p)); // second click → rename
    core.apply(ClientMsg::MouseUp(p));
    let after = core.focused_window_rect_for_test().unwrap();
    assert_eq!(before, after, "double-click titlebar must not move the tiled window (before={before:?} after={after:?})");
    core.shutdown();
}

#[test]
fn spurious_teleport_drag_does_not_fling_window() {
    // Repro of the real bug: while dragging, a single stray mouse report jumped
    // >half the screen (a click at the top yielded a drag to the bottom),
    // flinging the window off-screen. Such teleports must be ignored.
    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::Launch { name: "a".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    core.apply(ClientMsg::SendToCell(1));
    let before = core.focused_window_rect_for_test().unwrap();
    let p = Point::new(before.x + 2, before.y);
    core.apply(ClientMsg::MouseDown(p));
    // Stray report teleporting to row 30 (jump > h/2 = 20) — impossible for a real drag.
    core.apply(ClientMsg::MouseDrag(Point::new(p.x, 30)));
    core.apply(ClientMsg::MouseUp(Point::new(p.x, 30)));
    let after = core.focused_window_rect_for_test().unwrap();
    assert_eq!(before, after, "a spurious teleport drag must not move the window (before={before:?} after={after:?})");
    core.shutdown();
}

#[test]
fn dock_plus_button_opens_a_shell_window() {
    use tuiui::chrome::dock_new_shell_region;
    let mut core = SessionCore::new(120, 40, Config::default());
    let before = core.window_count();
    let r = dock_new_shell_region(40); // bottom-left of a height-40 screen
    core.apply(ClientMsg::MouseDown(Point::new(r.x, r.y)));
    assert_eq!(core.window_count(), before + 1, "clicking + should open a new shell window");
    core.shutdown();
}

#[test]
fn closing_launcher_by_clicking_brand_does_not_launch_shell() {
    // Open the launcher (click the brand), then click the brand again to close it.
    // Closing must NOT activate the auto-selected first row (now "Shell").
    use tuiui::chrome::menubar_brand_region;
    let mut core = SessionCore::new(120, 40, Config::default());
    let before = core.window_count();
    let p = Point::new(menubar_brand_region().x + 1, 0);
    core.apply(ClientMsg::MouseDown(p)); // open
    assert!(core.launcher_open());
    core.apply(ClientMsg::MouseDown(p)); // click brand again → close
    assert!(!core.launcher_open(), "clicking the brand again should close the launcher");
    assert_eq!(core.window_count(), before, "closing the launcher must not open a shell");
    core.shutdown();
}

#[test]
fn closing_app_window_requires_confirmation() {
    // Clicking the titlebar ✕ on an app window opens a modal confirm dialog and
    // does NOT kill the app until the user confirms (it kills the process).
    let mut core = SessionCore::new(
        80,
        24,
        Config { apps: vec![], desktop_enabled: false, ..Config::default() },
    );
    core.apply(ClientMsg::Launch {
        name: "shell".into(),
        command: "sh".into(),
        args: vec!["-c".into(), "sleep 5".into()],
        cwd: None,
        maximized: false,
        answers: vec![],
        answer_timeout: 60,
        token: None,
    });
    assert_eq!(core.window_count(), 1);
    let r = core.focused_window_rect_for_test().unwrap();
    let close = Point::new(r.x + r.w - 3, r.y); // close glyph column

    // First click: dialog opens, window stays.
    core.apply(ClientMsg::MouseDown(close));
    assert!(core.confirm_close_open(), "closing an app window opens the confirm dialog");
    assert_eq!(core.window_count(), 1, "window must not close until confirmed");

    // Cancel keeps the window.
    core.apply(ClientMsg::ConfirmCloseNo);
    assert!(!core.confirm_close_open());
    assert_eq!(core.window_count(), 1);

    // Enter (ConfirmCloseYes) is Detach: the window is minimized, the app runs on.
    core.apply(ClientMsg::MouseDown(close));
    assert!(core.confirm_close_open());
    let apps = core.host_app_count();
    core.apply(ClientMsg::ConfirmCloseYes);
    assert!(!core.confirm_close_open());
    assert_eq!(core.window_count(), 1, "detach keeps the window");
    assert_eq!(core.minimized_count_for_test(), 1, "detach minimizes it");
    assert_eq!(core.host_app_count(), apps, "detach keeps the app alive");
    assert!(core.close_log_for_test().is_empty(), "detach is not a close");
    core.shutdown();
}

/// Open the confirm dialog on a fresh `sleep` app window; returns the core and
/// the titlebar close point.
fn confirm_dialog_core() -> (SessionCore, Point) {
    let mut core = SessionCore::new(
        100,
        30,
        Config { apps: vec![], desktop_enabled: false, ..Config::default() },
    );
    core.apply(ClientMsg::Launch {
        name: "shell".into(),
        command: "sh".into(),
        args: vec!["-c".into(), "sleep 5".into()],
        cwd: None,
        maximized: false,
        answers: vec![],
        answer_timeout: 60,
        token: None,
    });
    let r = core.focused_window_rect_for_test().unwrap();
    let close = Point::new(r.x + r.w - 3, r.y);
    core.apply(ClientMsg::MouseDown(close));
    assert!(core.confirm_close_open());
    (core, close)
}

#[test]
fn confirm_dialog_kill_click_closes_and_logs_once() {
    let (mut core, _) = confirm_dialog_core();
    let before = core.host_app_count();
    let kill = core.confirm_close_button_for_test(1);
    core.apply(ClientMsg::MouseDown(kill));
    assert!(!core.confirm_close_open());
    assert_eq!(core.window_count(), 0, "Kill closes the window");
    assert_eq!(core.host_app_count(), before - 1, "Kill removes the app");
    let log = core.close_log_for_test();
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].contains("cause=confirm-click"), "{}", log[0]);
    core.shutdown();
}

#[test]
fn confirm_dialog_detach_click_minimizes_without_close_log() {
    let (mut core, _) = confirm_dialog_core();
    let before = core.host_app_count();
    let detach = core.confirm_close_button_for_test(0);
    core.apply(ClientMsg::MouseDown(detach));
    assert_eq!(core.window_count(), 1);
    assert_eq!(core.minimized_count_for_test(), 1);
    assert_eq!(core.host_app_count(), before);
    assert!(core.close_log_for_test().is_empty());
    core.shutdown();
}

#[test]
fn confirm_dialog_esc_closes_nothing_and_logs_nothing() {
    let (mut core, _) = confirm_dialog_core();
    let before = core.host_app_count();
    core.apply(ClientMsg::ConfirmCloseNo);
    assert!(!core.confirm_close_open());
    assert_eq!(core.window_count(), 1);
    assert_eq!(core.minimized_count_for_test(), 0);
    assert_eq!(core.host_app_count(), before);
    assert!(core.close_log_for_test().is_empty());
    core.shutdown();
}

#[test]
fn confirm_dialog_keyboard_right_then_confirm_kills_and_logs_confirm_key() {
    let (mut core, _) = confirm_dialog_core();
    let before = core.host_app_count();
    // Right arrow moves selection to Kill (index 1)
    core.apply(ClientMsg::Key(b"\x1b[C".to_vec()));
    // ConfirmCloseYes acts on the selected button (Kill)
    core.apply(ClientMsg::ConfirmCloseYes);
    assert!(!core.confirm_close_open());
    assert_eq!(core.window_count(), 0, "Kill closes the window");
    assert_eq!(core.host_app_count(), before - 1, "Kill removes the app");
    let log = core.close_log_for_test();
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].contains("cause=confirm-key"), "log: {}", log[0]);
    core.shutdown();
}

#[test]
fn confirm_dialog_keyboard_confirm_default_detach_minimizes_no_close_log() {
    let (mut core, _) = confirm_dialog_core();
    let before = core.host_app_count();
    // Default selection is Detach (index 0), ConfirmCloseYes detaches
    core.apply(ClientMsg::ConfirmCloseYes);
    assert!(!core.confirm_close_open());
    assert_eq!(core.window_count(), 1, "detach keeps the window");
    assert_eq!(core.minimized_count_for_test(), 1, "detach minimizes it");
    assert_eq!(core.host_app_count(), before, "detach keeps the app alive");
    assert!(core.close_log_for_test().is_empty(), "detach is not a close");
    core.shutdown();
}

#[test]
fn confirm_dialog_keyboard_left_wraps_to_cancel_confirm_closes_nothing() {
    let (mut core, _) = confirm_dialog_core();
    let before = core.host_app_count();
    // Left arrow from Detach (0) wraps to Cancel (2)
    core.apply(ClientMsg::Key(b"\x1b[D".to_vec()));
    // ConfirmCloseYes on Cancel does nothing
    core.apply(ClientMsg::ConfirmCloseYes);
    assert!(!core.confirm_close_open());
    assert_eq!(core.window_count(), 1, "Cancel keeps the window");
    assert_eq!(core.minimized_count_for_test(), 0, "Cancel does not minimize");
    assert_eq!(core.host_app_count(), before, "Cancel keeps the app alive");
    assert!(core.close_log_for_test().is_empty(), "Cancel logs nothing");
    core.shutdown();
}

#[test]
fn confirm_dialog_keyboard_other_key_never_reaches_the_app() {
    // Lead review 11844 (blocker 1): the old version of this test only checked
    // that the dialog stayed open and the counts were unchanged, which passes
    // even when the key is forwarded to the app and ignored. This version proves
    // NON-DELIVERY with an app that reports every byte it reads (the same
    // od-reader pattern as the page-key tests): the app prints what `dd` saw,
    // so a leaked 'x' would show up as 78 on screen.
    let mut core = SessionCore::new(
        100,
        30,
        Config { apps: vec![], desktop_enabled: false, ..Config::default() },
    );
    launch_script(
        &mut core,
        "stty raw -echo; printf READY; echo got:$(dd bs=1 count=1 2>/dev/null | od -An -tx1); sleep 5",
    );
    assert!(wait_frame(&core, "READY", true), "app prints its READY banner");

    // Open the confirm dialog on the app window (titlebar close glyph).
    let r = core.focused_window_rect_for_test().unwrap();
    let close = Point::new(r.x + r.w - 3, r.y);
    core.apply(ClientMsg::MouseDown(close));
    assert!(core.confirm_close_open(), "closing an app window opens the confirm dialog");

    // Send a key that is NOT a navigation key while the modal is open. The
    // session must swallow it: it must never be routed to the app.
    core.apply(ClientMsg::Key(b"x".to_vec()));
    assert!(core.confirm_close_open(), "a swallowed key leaves the dialog open");

    // Close the dialog, then send 'y' so the app's `dd` sees a byte and prints.
    core.apply(ClientMsg::ConfirmCloseNo);
    assert!(!core.confirm_close_open(), "ConfirmCloseNo dismisses the dialog");
    core.apply(ClientMsg::Key(b"y".to_vec()));

    // The app read exactly one byte: 'y' = 0x79. It must NEVER have read 'x'
    // (0x78) while the dialog was open. `got:` keeps the check on the app's own
    // line: the menubar shows percentages, and 78% is one of them.
    assert!(
        wait_frame(&core, "got: 79", true),
        "the app received the post-dialog 'y' (0x79)"
    );
    assert!(
        !frame_has(&core, "got: 78"),
        "the app must NEVER receive 'x' (0x78) while the dialog is open"
    );
    core.shutdown();
}

#[test]
fn app_that_exits_logs_one_close_with_its_command() {
    let mut core = SessionCore::new(
        100,
        30,
        Config { apps: vec![], desktop_enabled: false, ..Config::default() },
    );
    core.apply(ClientMsg::Launch {
        name: "shell".into(),
        command: "sh".into(),
        args: vec!["-c".into(), "exit 0".into()],
        cwd: None,
        maximized: false,
        answers: vec![],
        answer_timeout: 60,
        token: None,
    });
    for _ in 0..100 {
        core.reap_dead();
        if core.window_count() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(core.window_count(), 0, "the exited app's window is reaped");
    let log = core.close_log_for_test();
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].contains("cause=app-exited"), "{}", log[0]);
    assert!(log[0].contains("cmd=sh"), "{}", log[0]);
    assert!(!log[0].contains("shell"), "the name must not stand in for the command: {}", log[0]);
    core.shutdown();
}

#[test]
fn closing_a_panel_logs_one_panel_close() {
    let mut core = SessionCore::new(
        100,
        30,
        Config { apps: vec![], desktop_enabled: false, ..Config::default() },
    );
    core.apply(ClientMsg::OpenSettings);
    assert_eq!(core.window_count(), 1);
    core.apply(ClientMsg::SettingsClose);
    assert_eq!(core.window_count(), 0);
    let log = core.close_log_for_test();
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].contains("cause=panel"), "{}", log[0]);
    core.shutdown();
}

#[test]
fn closing_filemanager_does_not_confirm() {
    // Built-in panels (File Manager / Store / Settings) have no process to lose,
    // so the titlebar ✕ closes them immediately with no confirm dialog.
    let mut core = SessionCore::new(
        100,
        30,
        Config { apps: vec![], desktop_enabled: false, ..Config::default() },
    );
    core.apply(ClientMsg::OpenFileManager);
    assert_eq!(core.window_count(), 1);
    let r = core.focused_window_rect_for_test().unwrap();
    core.apply(ClientMsg::MouseDown(Point::new(r.x + r.w - 3, r.y)));
    assert!(!core.confirm_close_open(), "built-in panels close without a prompt");
    assert_eq!(core.window_count(), 0, "file manager closes immediately");
    core.shutdown();
}

#[test]
fn dock_right_click_ignored_while_another_overlay_is_open() {
    use tuiui::session::dock_ctx_row_rect;
    // With the launcher open, right-clicking a dock pill must NOT open the dock
    // context menu underneath it: its click-capture runs before the launcher's,
    // so a hidden menu would silently eat the next click.
    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::Launch { name: "shell".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    let before = core.focused_window_rect_for_test().unwrap();
    let items = core.dock_items_for_test();
    let (_, pill) = tuiui::chrome::dock_hit_regions(120, 40, &items)[0];
    core.apply(ClientMsg::ToggleMenu); // open the launcher (a blocking overlay)
    assert!(core.launcher_open());
    core.apply(ClientMsg::MouseRightDown(Point::new(pill.x, 39)));
    // The menu never opened, so clicking its Reset row does nothing — the click
    // routes to the launcher instead, and the window is untouched.
    let row = dock_ctx_row_rect(pill.x, 120, 40, 3);
    core.apply(ClientMsg::MouseDown(Point::new(row.x + 1, row.y)));
    assert_eq!(core.focused_window_rect_for_test().unwrap(), before);
    core.shutdown();
}

#[test]
fn dock_ctx_menu_stays_on_screen_on_tiny_terminal() {
    use tuiui::session::dock_ctx_rect;
    // On a terminal shorter than the menu box, y must clamp to 0 (never
    // negative) so the rows stay rendered and clickable — render and hit-test
    // share this fn, so the clamp keeps them aligned.
    let d = dock_ctx_rect(0, 80, 4);
    assert_eq!(d.y, 0, "menu pinned to the top, not pushed off-screen: {d:?}");
    assert!(d.x >= 0 && d.x + d.w <= 80, "fits horizontally: {d:?}");
}

#[test]
fn dock_right_click_reset_centres_at_half_size() {
    use tuiui::session::dock_ctx_row_rect;
    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::Launch { name: "shell".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    let items = core.dock_items_for_test();
    let (_, pill) = tuiui::chrome::dock_hit_regions(120, 40, &items)[0];
    core.apply(ClientMsg::MouseRightDown(Point::new(pill.x, 39)));
    // Click row 3 (Reset size) using the same geometry the session renders with.
    let row = dock_ctx_row_rect(pill.x, 120, 40, 3);
    core.apply(ClientMsg::MouseDown(Point::new(row.x + 1, row.y)));
    let r = core.focused_window_rect_for_test().unwrap();
    assert_eq!((r.w, r.h), (60, 19), "half of the 120x38 work area");
    assert_eq!((r.x, r.y), ((120 - 60) / 2, 1 + (38 - 19) / 2), "centred: {r:?}");
    core.shutdown();
}

#[test]
fn dock_right_click_elsewhere_dismisses_without_acting() {
    use tuiui::session::dock_ctx_row_rect;
    let mut core = SessionCore::new(120, 40, Config::default());
    core.apply(ClientMsg::Launch { name: "shell".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    let before = core.focused_window_rect_for_test().unwrap();
    let items = core.dock_items_for_test();
    let (_, pill) = tuiui::chrome::dock_hit_regions(120, 40, &items)[0];
    core.apply(ClientMsg::MouseRightDown(Point::new(pill.x, 39)));
    // A click far from the menu dismisses it and must not move/close anything.
    core.apply(ClientMsg::MouseDown(Point::new(2, 5)));
    assert_eq!(core.focused_window_rect_for_test().unwrap(), before);
    assert_eq!(core.window_count(), 1);
    // And the menu really is gone: clicking a row rect now does nothing either.
    let row = dock_ctx_row_rect(pill.x, 120, 40, 3);
    core.apply(ClientMsg::MouseDown(Point::new(row.x + 1, row.y)));
    assert_eq!(core.focused_window_rect_for_test().unwrap(), before);
    core.shutdown();
}

/// Launcher entries flagged `cli` (prints-and-exits tools like himalaya, gum,
/// khard) spawn through the `sh -lc '<bin> --help; exec "${SHELL:-sh}"'`
/// wrapper instead of the bare binary, so the user sees usage then lands in a
/// normal shell with the tool on `$PATH`.
#[test]
fn cli_flagged_launcher_app_wraps_in_shell() {
    let mut cfg = Config::default();
    cfg.launcher.push(AppEntry {
        name: "himalaya".into(),
        command: "himalaya".into(),
        args: vec![],
        category: None,
        requires_cwd: None,
        cwd: None,
        cli: Some(true),
        warn: None,
    });
    let mut core = SessionCore::new(80, 24, cfg);
    core.apply(ClientMsg::ToggleSpotlight);
    for c in "himalaya".chars() {
        core.apply(ClientMsg::LauncherChar(c));
    }
    core.apply(ClientMsg::LauncherEnter);
    let (cmd, args) = core.focused_app_launch_cmd_for_test().expect("app launched");
    assert_eq!(cmd, "sh");
    assert_eq!(args.first().map(String::as_str), Some("-lc"));
    let script = args.get(1).cloned().unwrap_or_default();
    assert!(script.contains("'himalaya' --help"), "script: {script}");
    assert!(script.contains("exec \"${SHELL:-sh}\""), "script: {script}");
    core.shutdown();
}

/// A launcher entry with no `cli` flag (the common TUI case) launches the bare
/// binary unchanged — no shell wrapper.
#[test]
fn non_cli_launcher_app_launches_bare_binary() {
    let mut cfg = Config::default();
    cfg.launcher.push(AppEntry {
        name: "true".into(),
        command: "true".into(),
        args: vec![],
        category: None,
        requires_cwd: None,
        cwd: None,
        cli: Some(false),
        warn: None,
    });
    let mut core = SessionCore::new(80, 24, cfg);
    core.apply(ClientMsg::ToggleSpotlight);
    for c in "true".chars() {
        core.apply(ClientMsg::LauncherChar(c));
    }
    core.apply(ClientMsg::LauncherEnter);
    let (cmd, args) = core.focused_app_launch_cmd_for_test().expect("app launched");
    assert_eq!(cmd, "true");
    assert!(args.is_empty());
    core.shutdown();
}

/// A launcher entry flagged `warn` opens the launch-warning dialog instead of
/// launching immediately; confirming (`LaunchWarnYes`) then runs the exact
/// same launch.
#[test]
fn warn_flagged_launcher_app_opens_dialog_then_launches_on_confirm() {
    let mut cfg = Config::default();
    cfg.launcher.push(AppEntry {
        name: "true".into(),
        command: "true".into(),
        args: vec![],
        category: None,
        requires_cwd: None,
        cwd: None,
        cli: None,
        warn: Some("careful?".into()),
    });
    let mut core = SessionCore::new(80, 24, cfg);
    assert!(!core.launch_warn_open());
    core.apply(ClientMsg::ToggleSpotlight);
    for c in "true".chars() {
        core.apply(ClientMsg::LauncherChar(c));
    }
    core.apply(ClientMsg::LauncherEnter);
    assert!(core.launch_warn_open(), "a warn-flagged entry opens the dialog first");
    assert!(core.focused_app_launch_cmd_for_test().is_none(), "not launched yet");

    core.apply(ClientMsg::LaunchWarnYes);
    assert!(!core.launch_warn_open());
    let (cmd, args) = core.focused_app_launch_cmd_for_test().expect("confirming launches the pending entry");
    assert_eq!(cmd, "true");
    assert!(args.is_empty());
    core.shutdown();
}

/// Cancelling the launch-warning dialog (`LaunchWarnNo`) never launches.
#[test]
fn warn_flagged_launcher_app_cancel_does_not_launch() {
    let mut cfg = Config::default();
    cfg.launcher.push(AppEntry {
        name: "true".into(),
        command: "true".into(),
        args: vec![],
        category: None,
        requires_cwd: None,
        cwd: None,
        cli: None,
        warn: Some("careful?".into()),
    });
    let mut core = SessionCore::new(80, 24, cfg);
    core.apply(ClientMsg::ToggleSpotlight);
    for c in "true".chars() {
        core.apply(ClientMsg::LauncherChar(c));
    }
    core.apply(ClientMsg::LauncherEnter);
    assert!(core.launch_warn_open());
    core.apply(ClientMsg::LaunchWarnNo);
    assert!(!core.launch_warn_open());
    assert!(core.focused_app_launch_cmd_for_test().is_none(), "cancelling never launches");
    core.shutdown();
}

/// The `tuiui launch` escape hatch (ClientMsg::Launch) applies the same
/// help-then-shell wrapper to a bare launch of a catalog-flagged CLI tool
/// (gum is `"cli": true` in the embedded catalog) — previously it spawned the
/// bare binary, which printed usage and instantly died (the gap flagged by
/// PR #46).
#[test]
fn bare_cli_launch_via_client_msg_wraps_in_shell() {
    let mut core = SessionCore::new(80, 24, Config::default());
    core.apply(ClientMsg::Launch {
        name: "gum".into(),
        command: "gum".into(),
        args: vec![],
        cwd: None,
        maximized: false,
        answers: vec![],
        answer_timeout: 60,
        token: None,
    });
    let (cmd, args) = core.focused_app_launch_cmd_for_test().expect("app launched");
    assert_eq!(cmd, "sh");
    assert_eq!(args.first().map(String::as_str), Some("-lc"));
    let script = args.get(1).cloned().unwrap_or_default();
    assert!(script.contains("'gum' --help"), "script: {script}");
    assert!(script.contains("exec \"${SHELL:-sh}\""), "script: {script}");
    core.shutdown();
}

/// Explicit args mean an intentional invocation — `tuiui launch gum choose a`
/// must run exactly as given, no wrapper. (The window is named after the
/// catalog CLI app "gum" but runs `true` so the spawn succeeds on any
/// machine — the point is that the CLI flag must NOT rewrite an invocation
/// that carries args.)
#[test]
fn cli_launch_with_args_via_client_msg_runs_bare() {
    let mut core = SessionCore::new(80, 24, Config::default());
    core.apply(ClientMsg::Launch {
        name: "gum".into(),
        command: "true".into(),
        args: vec!["choose".into(), "a".into()],
        cwd: None,
        maximized: false,
        answers: vec![],
        answer_timeout: 60,
        token: None,
    });
    let (cmd, args) = core.focused_app_launch_cmd_for_test().expect("app launched");
    assert_eq!(cmd, "true");
    assert_eq!(args, vec!["choose".to_string(), "a".to_string()]);
    core.shutdown();
}

/// Wait (bounded) until the focused window's label equals `want`.
fn wait_for_label(core: &mut SessionCore, want: &str) -> bool {
    for _ in 0..150 {
        core.sync_app_titles();
        if core.focused_label_for_test() == want {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

#[test]
fn claude_window_label_follows_osc_title_until_user_renames() {
    let mut core = SessionCore::new(100, 30, Config { apps: vec![], desktop_enabled: false, ..Config::default() });
    // A stand-in "Claude Code" window: sets the title the way Claude does,
    // later changes it (spinner + new name).
    core.apply(ClientMsg::Launch {
        name: "Claude Code".into(),
        command: "sh".into(),
        args: vec!["-c".into(), "printf '\\033]0;✳ First name\\007'; sleep 1; printf '\\033]0;⠂ Second\\007'; sleep 30".into()],
        cwd: None,
        maximized: false,
        answers: vec![],
        answer_timeout: 60,
        token: None,
    });
    assert!(wait_for_label(&mut core, "First name"), "label follows Claude's title, glyph stripped");
    assert!(wait_for_label(&mut core, "Second"), "and keeps following it");
    // An explicit rename pins the label.
    core.apply(ClientMsg::RenameFocused);
    for c in "Mine".chars() {
        core.apply(ClientMsg::RenameChar(c));
    }
    core.apply(ClientMsg::RenameCommit);
    core.sync_app_titles();
    assert_eq!(core.focused_label_for_test(), "Mine");
}

#[test]
fn other_apps_keep_their_label_unless_follow_app_titles() {
    let script = vec!["-c".into(), "printf '\\033]2;user@host: ~\\007'; sleep 30".into()];
    let mut core = SessionCore::new(100, 30, Config { apps: vec![], desktop_enabled: false, ..Config::default() });
    core.apply(ClientMsg::Launch { name: "Shell".into(), command: "sh".into(), args: script.clone(), cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    assert!(!wait_for_label(&mut core, "user@host: ~"), "a plain app's label is left alone by default");
    assert_eq!(core.focused_label_for_test(), "Shell");

    let cfg = Config { apps: vec![], desktop_enabled: false, follow_app_titles: true, ..Config::default() };
    let mut core = SessionCore::new(100, 30, cfg);
    core.apply(ClientMsg::Launch { name: "Shell".into(), command: "sh".into(), args: script, cwd: None, maximized: false, answers: vec![], answer_timeout: 60, token: None });
    assert!(wait_for_label(&mut core, "user@host: ~"), "follow_app_titles opts every app in");
}

#[test]
fn frame_flags_carry_client_proto() {
    // Drive the same frame path the daemon uses; flags are built from the core
    // state and must always advertise the daemon's client protocol version.
    let core = SessionCore::new(80, 24, Config::default());
    let _frame = core.build_frame();
    let flags = core.frame_flags();
    assert_eq!(flags.proto, tuiui::protocol::CLIENT_PROTO);
    assert_eq!(tuiui::protocol::CLIENT_PROTO, 1);
}

/// Test that applying `ClientMsg::ClientCaps` stores caps and the accessor reports them.
#[test]
fn client_caps_stored_and_retrieved() {
    let mut core = SessionCore::new(80, 24, Config::default());
    core.apply(ClientMsg::ClientCaps {
        proto: 1,
        client: "pocketcommander".into(),
        touch: true,
        kitty_graphics: true,
    });
    let caps = core.client_caps();
    assert_eq!(caps.proto, 1);
    assert_eq!(caps.client, "pocketcommander");
    assert!(caps.touch);
    assert!(caps.kitty_graphics);
    core.shutdown();
}

/// Test that a client string with a newline and 100 chars is stored without the newline
/// and at most 64 chars.
#[test]
fn client_caps_sanitises_long_name_with_newline() {
    let mut core = SessionCore::new(80, 24, Config::default());
    let name_with_newline = format!("{}\n", "a".repeat(100));
    core.apply(ClientMsg::ClientCaps {
        proto: 1,
        client: name_with_newline,
        touch: false,
        kitty_graphics: false,
    });
    let caps = core.client_caps();
    let client_client = &caps.client;
    // No newline should be present
    assert!(!client_client.contains('\n'), "client name should not contain newline");
    // Should be at most 64 chars
    assert_eq!(client_client.chars().count(), 64, "client name should be capped at 64 chars: {:?}", client_client);
    core.shutdown();
}

/// Test that after the detach/takeover path the accessor is back to Default.
#[test]
fn client_caps_reset_after_detach() {
    let mut core = SessionCore::new(80, 24, Config::default());
    // First attach a client with caps
    core.apply(ClientMsg::ClientCaps {
        proto: 1,
        client: "pocketcommander".into(),
        touch: true,
        kitty_graphics: true,
    });
    assert_eq!(core.client_caps().client, "pocketcommander");
    // Simulate detach/takeover
    core.apply(ClientMsg::DetachClient);
    // Accessor should be back to Default
    assert_eq!(core.client_caps(), &ClientCapsInfo::default());
    core.shutdown();
}

fn launch_max(core: &mut SessionCore, maximized: bool) {
    core.apply(ClientMsg::Launch {
        name: "seat".into(),
        command: "sh".into(),
        args: vec!["-c".into(), "sleep 5".into()],
        cwd: None,
        maximized,
        answers: vec![],
        answer_timeout: 60,
        token: None,
    });
}

#[test]
fn launch_maximized_sizes_pty_to_work_area_and_refits_on_resize() {
    let mut core = SessionCore::new(200, 50, Config::default());
    launch_max(&mut core, true);
    let sizes = core.app_sizes_for_test();
    assert_eq!(sizes.len(), 1);
    let (cols, rows) = sizes[0];
    // Work area is 200x48; content is the window minus its border/titlebar.
    assert!(cols >= 190 && rows >= 40, "got {cols}x{rows}");
    assert!(cols > 82 && rows > 24);

    core.apply(ClientMsg::Resize { w: 120, h: 40 });
    let (cols, rows) = core.app_sizes_for_test()[0];
    assert!((110..=120).contains(&cols) && (30..=38).contains(&rows), "after resize got {cols}x{rows}");
    core.shutdown();
}

#[test]
fn launch_not_maximized_keeps_cascaded_size() {
    let mut core = SessionCore::new(200, 50, Config::default());
    launch_max(&mut core, false);
    let (cols, rows) = core.app_sizes_for_test()[0];
    assert!(cols <= 84 && rows <= 30, "got {cols}x{rows}");
    core.shutdown();
}

#[test]
fn old_launch_json_without_maximized_parses_as_false() {
    let msg: ClientMsg = serde_json::from_str(r#"{"Launch":{"name":"a","command":"sh","args":[]}}"#).unwrap();
    match msg {
        ClientMsg::Launch { maximized, cwd, .. } => {
            assert!(!maximized);
            assert_eq!(cwd, None);
        }
        _ => panic!("not a Launch"),
    }
}

#[test]
fn restore_keeps_a_maximized_window_maximized() {
    // A `launch --max` seat must stay maximized across a frontend reload: after
    // restore, a resize to a smaller desktop re-fits it to the work area.
    let mut core = SessionCore::new(160, 45, Config::default());
    core.apply(ClientMsg::Launch { name: "seat".into(), command: "sh".into(), args: vec!["-c".into(), "sleep 5".into()], cwd: None, maximized: true, answers: vec![], answer_timeout: 60, token: None });
    core.sync_app_meta();
    core.forget_windows_for_test();
    assert_eq!(core.restore_windows_from_host(), 1);
    core.apply(ClientMsg::Resize { w: 120, h: 40 });
    let r = core.focused_window_rect_for_test().expect("restored window");
    assert!(r.w <= 120 && r.w >= 110, "a restored maximized window follows the work area, got {r:?}");
    core.shutdown();
}

fn frame_has(core: &SessionCore, needle: &str) -> bool {
    core.build_frame().layers.iter().any(|l| {
        (0..l.buf.height()).any(|y| {
            let row: String = (0..l.buf.width()).map(|x| l.buf.get(x, y).map(|c| c.ch).unwrap_or(' ')).collect();
            row.contains(needle)
        })
    })
}

// Jay 2026-12-16: the wheel over a plain (primary-screen, no mouse mode) app
// like agy must page back through its scrollback.
#[test]
fn wheel_over_app_window_shows_its_scrollback() {
    let mut core = SessionCore::new(120, 40, Config { desktop_pins: vec![], ..Config::default() });
    let script = "seq -f 'OLDLINE %03g' 1 160; seq -f 'newline %03g' 161 200; sleep 5";
    core.apply(ClientMsg::Launch {
        name: "hist".into(),
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        maximized: true,
        answers: vec![],
        answer_timeout: 60,
        token: None,
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !frame_has(&core, "newline 200") && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(frame_has(&core, "newline 200"), "app output drawn");
    assert!(!frame_has(&core, "OLDLINE"), "history not visible before scrolling");
    core.apply(ClientMsg::ScrollAt { p: Point::new(60, 20), lines: 30 });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !frame_has(&core, "OLDLINE") && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(frame_has(&core, "OLDLINE"), "wheel-up should show scrollback");
    core.shutdown();
}

fn launch_script(core: &mut SessionCore, script: &str) {
    core.apply(ClientMsg::Launch {
        name: "k".into(),
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        maximized: true,
        answers: vec![],
        answer_timeout: 60,
        token: None,
    });
}

fn wait_frame(core: &SessionCore, needle: &str, want: bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let has = frame_has(core, needle);
        if has == want || std::time::Instant::now() >= deadline {
            return has;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

const HISTORY_APP: &str = "seq -f 'OLDLINE %03g' 1 160; seq -f 'newline %03g' 161 200; sleep 5";

// Jay 2026-12-16 (MX Keys Mini Fn+Up/Down): PageUp/PageDown scroll an inline
// app's history; any other key returns to the live screen.
#[test]
fn page_up_scrolls_an_inline_app_and_typing_returns_to_live() {
    let mut core = SessionCore::new(120, 40, Config { desktop_pins: vec![], ..Config::default() });
    launch_script(&mut core, HISTORY_APP);
    assert!(wait_frame(&core, "newline 200", true));
    core.apply(ClientMsg::Key(b"\x1b[5~".to_vec())); // PageUp
    assert!(wait_frame(&core, "OLDLINE", true), "PageUp shows history");
    core.apply(ClientMsg::Key(b"\x1b[6~".to_vec())); // PageDown
    core.apply(ClientMsg::Key(b"\x1b[F".to_vec())); // End: back to live
    assert!(!wait_frame(&core, "OLDLINE", false), "End returns to the live screen");
    core.apply(ClientMsg::Key(b"\x1b[5;2~".to_vec())); // Shift+PageUp
    assert!(wait_frame(&core, "OLDLINE", true), "Shift+PageUp shows history");
    core.apply(ClientMsg::Key(b"x".to_vec()));
    assert!(!wait_frame(&core, "OLDLINE", false), "a typed key returns to live");
    core.shutdown();
}

#[test]
fn page_keys_reach_an_alt_screen_app_and_obey_the_setting() {
    // An alt-screen app (vim, less, htop) gets PageUp itself.
    let mut core = SessionCore::new(120, 40, Config { desktop_pins: vec![], ..Config::default() });
    launch_script(&mut core, "printf '\\033[?1049h'; stty raw -echo; dd bs=1 count=4 2>/dev/null | od -An -tx1; sleep 5");
    std::thread::sleep(std::time::Duration::from_millis(500));
    core.apply(ClientMsg::Key(b"\x1b[5~".to_vec()));
    assert!(wait_frame(&core, "35 7e", true) || wait_frame(&core, "35  7e", true), "alt-screen app got PageUp");
    core.shutdown();

    // With the setting off, plain PageUp goes to an inline app too.
    let mut core = SessionCore::new(120, 40, Config { desktop_pins: vec![], page_keys_scroll: false, ..Config::default() });
    launch_script(&mut core, "seq -f 'OLDLINE %03g' 1 160; stty raw -echo; dd bs=1 count=4 2>/dev/null | od -An -tx1; sleep 5");
    std::thread::sleep(std::time::Duration::from_millis(500));
    core.apply(ClientMsg::Key(b"\x1b[5~".to_vec()));
    assert!(wait_frame(&core, "35 7e", true) || wait_frame(&core, "35  7e", true), "setting off: app got PageUp");
    core.shutdown();
}

// Lead review 11565: the scrolled-back state must be the apphost's real,
// clamped offset. A fresh app has no history, so PageUp scrolls nothing and
// End must still reach the app (line editing) instead of being swallowed.
#[test]
fn end_reaches_an_app_with_no_history_after_page_up() {
    let mut core = SessionCore::new(120, 40, Config { desktop_pins: vec![], ..Config::default() });
    launch_script(&mut core, "stty raw -echo; printf READY; dd bs=1 count=3 2>/dev/null | od -An -tx1; sleep 5");
    assert!(wait_frame(&core, "READY", true));
    core.apply(ClientMsg::Key(b"\x1b[5~".to_vec())); // PageUp: nothing to scroll
    core.apply(ClientMsg::Key(b"\x1b[F".to_vec())); // End
    assert!(wait_frame(&core, "1b 5b 46", true) || wait_frame(&core, "1b  5b  46", true), "End reached the app");
    core.shutdown();
}

// Home jumps to the oldest line and End returns to the live screen while
// scrolled back (the Top/Bottom paths, not just PageUp/PageDown).
#[test]
fn home_and_end_jump_while_scrolled_back() {
    let mut core = SessionCore::new(120, 40, Config { desktop_pins: vec![], ..Config::default() });
    launch_script(&mut core, HISTORY_APP);
    assert!(wait_frame(&core, "newline 200", true));
    core.apply(ClientMsg::Key(b"\x1b[5;2~".to_vec())); // Shift+PageUp
    assert!(wait_frame(&core, "OLDLINE", true), "scrolled back");
    core.apply(ClientMsg::Key(b"\x1b[H".to_vec())); // Home
    assert!(wait_frame(&core, "OLDLINE 001", true), "Home shows the oldest line");
    core.apply(ClientMsg::Key(b"\x1b[F".to_vec())); // End
    assert!(!wait_frame(&core, "OLDLINE", false), "End returns to the live screen");
    assert!(frame_has(&core, "newline 200"));
    core.shutdown();
}

/// A cancelled `--answer` rule leaves its window's `answers_unmatched` entry,
/// and closing the window drops it: the pump only revisits windows that still
/// have pending rules, so the close is the one place a finished window's entry
/// can be cleaned up.
#[test]
fn closing_a_window_drops_its_unmatched_answers() {
    let mut core = SessionCore::new(100, 30, Config { apps: vec![], desktop_enabled: false, ..Config::default() });
    core.apply(ClientMsg::Launch {
        name: "shell".into(),
        command: "sh".into(),
        args: vec!["-c".into(), "sleep 5".into()],
        cwd: None,
        maximized: false,
        answers: vec![tuiui::autoanswer::AnswerSpec {
            text: "Proceed".to_string(),
            keys: tuiui::sendkeys::encode_keys("Enter").unwrap(),
        }],
        answer_timeout: 60,
        token: None,
    });
    let id = core.focused().expect("the launched window is focused");
    assert_eq!(core.auto_answers_for_test(id), 1, "the rule is pending");

    // The person types into the app: the rule ends cancelled, unmatched.
    core.apply(ClientMsg::Key(b"x".to_vec()));
    core.pump_auto_answers();
    assert_eq!(core.auto_answers_for_test(id), 0, "the rule has ended");
    assert_eq!(
        core.auto_unmatched_for_test(id),
        &["Proceed".to_string()][..],
        "a cancelled rule is listed as unmatched"
    );

    // Kill the window: its unmatched entry must go with it.
    let r = core.focused_window_rect_for_test().unwrap();
    core.apply(ClientMsg::MouseDown(Point::new(r.x + r.w - 3, r.y)));
    assert!(core.confirm_close_open());
    core.apply(ClientMsg::MouseDown(core.confirm_close_button_for_test(1)));
    assert_eq!(core.window_count(), 0, "Kill closes the window");
    assert!(
        core.auto_unmatched_for_test(id).is_empty(),
        "closing the window drops its unmatched answers, got {:?}",
        core.auto_unmatched_for_test(id)
    );
    core.shutdown();
}

/// `Ctrl+Space` then `Q` once ended everything at a single key. It opens the
/// Shut Down dialog now, and Enter alone keeps the apps.
#[test]
fn shutting_down_from_the_keyboard_asks_first() {
    let mut core = SessionCore::new(100, 30, Config::default());
    let enter = || ClientMsg::ConfirmCloseYes;
    core.apply(ClientMsg::AskShutdown);
    let flags = core.frame_flags();
    assert!(flags.confirm_close && flags.confirm_close_nav, "the keys go to the dialog");
    core.apply(enter());
    assert!(!core.shutdown_requested() && !core.frame_flags().confirm_close, "Enter is Cancel");

    core.apply(ClientMsg::AskShutdown);
    core.apply(ClientMsg::Key(b"\x1b[C".to_vec()));
    core.apply(ClientMsg::ConfirmCloseNo);
    assert!(!core.shutdown_requested(), "Esc is Cancel, whatever is selected");

    core.apply(ClientMsg::AskShutdown);
    core.apply(enter());
    core.apply(ClientMsg::AskShutdown);
    core.apply(ClientMsg::Key(b"\t".to_vec()));
    core.apply(enter());
    assert!(core.shutdown_requested(), "Shut Down was selected and confirmed");
    core.shutdown();
}
