//! The Systems menu down to the file: what is chosen there is what is saved.
//! One test on its own, because it points the settings folder at its own place.
use tuiui::config::Config;
use tuiui::geometry::Point;
use tuiui::session::{ClientMsg, SessionCore};

const W: i32 = 120;
const H: i32 = 40;

/// Click the first cell of `text` on the screen, as a person would find it.
fn click(core: &mut SessionCore, text: &str) {
    let frame = core.build_frame();
    let mut comp = tuiui::compositor::Compositor::new(W, H);
    let buf = comp.composite(&frame.layers, None);
    let want: Vec<char> = text.chars().collect();
    let at = |x: i32, y: i32| buf.get(x, y).map_or(' ', |c| c.ch);
    let hit = (0..H)
        .flat_map(|y| (0..W).map(move |x| (x, y)))
        .find(|&(x, y)| want.iter().enumerate().all(|(i, c)| at(x + i as i32, y) == *c));
    let (x, y) = hit.unwrap_or_else(|| panic!("{text:?} is not on the screen"));
    core.apply(ClientMsg::MouseDown(Point::new(x, y)));
}

fn open_connection_dialog(core: &mut SessionCore) {
    core.apply(ClientMsg::MouseDown(Point::new(W - 1, 0)));
    click(core, "Systems");
    click(core, "⚙");
}

#[test]
fn always_use_ssh_is_kept_in_the_file_until_mosh_is_wanted() {
    let dir = std::env::temp_dir().join(format!("tuiui-systems-menu-{}", std::process::id()));
    let file = dir.join("tuiui/systems.toml");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "[[systems]]\nname = \"pi\"\nhost = \"me@pi.example\"\nport = 2222\ntheme = \"nord\"\n\n[[systems]]\nname = \"pi\"\nhost = \"me@other.example\"\n").unwrap();
    std::env::set_var("XDG_CONFIG_HOME", &dir);
    std::env::set_var("HOME", &dir);
    let saved = || tuiui::systems::load();
    let before = saved();
    assert_eq!(before.len(), 2, "two of the same name");
    assert!(!before[0].ssh_only);

    let mut core = SessionCore::new(W, H, Config::default());
    open_connection_dialog(&mut core);
    click(&mut core, "☐ Always use ssh");
    assert_eq!(saved(), before, "nothing is kept before Save");
    let mut old = std::fs::File::open(&file).unwrap();
    click(&mut core, "Save");
    let mut text = String::new();
    std::io::Read::read_to_string(&mut old, &mut text).unwrap();
    assert!(text.contains("theme = \"nord\"") && !text.contains("ssh_only"), "the old file was written over in place: {text}");
    let after = saved();
    assert!(after[0].ssh_only, "Save keeps it");
    assert_eq!(after[1], before[1], "the other one of that name is left alone");
    let same = tuiui::systems::RemoteSystem { ssh_only: false, ..after[0].clone() };
    assert_eq!(same, before[0], "nothing else about the machine changes");
    assert!(!core.quit_requested());
    core.shutdown();

    // A new daemon knows it, and connects with ssh.
    let mut core = SessionCore::new(W, H, Config::default());
    open_connection_dialog(&mut core);
    click(&mut core, "▣ Always use ssh");
    click(&mut core, "Install mosh and connect");
    let spec = core.switch_spec().expect("it connects");
    assert!(spec.offer_mosh && !spec.ssh_only);
    assert_eq!((spec.host.as_str(), spec.port), ("me@pi.example", Some(2222)));
    assert!(core.quit_requested());
    assert_eq!(saved(), after, "asking alone takes nothing back: the person can still say no");
    let works = |host: &str, port| ClientMsg::MoshWorks { name: "pi".into(), host: host.into(), port };
    core.apply(works("me@other.example", None));
    core.apply(works("me@pi.example", None));
    assert_eq!(saved(), after, "only for that machine");
    core.apply(works("me@pi.example", Some(2222)));
    assert_eq!(saved(), before, "mosh works there, so the ssh setting is taken back");
    core.shutdown();

    // The keyboard belongs to the dialog, not to the app behind it.
    let mut core = SessionCore::new(W, H, Config::default());
    open_connection_dialog(&mut core);
    assert!(core.frame_flags().confirm_close);
    click(&mut core, "☐ Always use ssh");
    core.apply(ClientMsg::ConfirmCloseNo);
    assert!(!core.frame_flags().confirm_close && core.power_menu_open(), "Esc goes back to the list");
    assert_eq!(saved(), before, "and saves nothing");
    click(&mut core, "⚙");
    click(&mut core, "☐ Always use ssh");
    core.apply(ClientMsg::ConfirmCloseYes);
    assert_eq!(saved(), after, "Enter saves");
    click(&mut core, "✕");
    assert!(core.frame_flags().confirm_close, "so it is in the one that removes a machine");
    core.apply(ClientMsg::ConfirmCloseYes);
    assert!(core.frame_flags().confirm_close, "Enter alone removes nothing");
    core.apply(ClientMsg::ConfirmCloseNo);
    assert_eq!(saved(), after);
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
