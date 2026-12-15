//! `tuiui launch` scriptctl: cwd plumbing and the reported app id.

use std::time::Duration;

use tuiui::compositor::Compositor;
use tuiui::config::Config;
use tuiui::session::{ClientMsg, SessionCore};

fn contains(buf: &tuiui::buffer::CellBuffer, s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    for y in 0..buf.height() {
        'x: for x in 0..buf.width() {
            for (i, c) in chars.iter().enumerate() {
                if buf.get(x + i as i32, y).map(|cell| cell.ch) != Some(*c) {
                    continue 'x;
                }
            }
            return true;
        }
    }
    false
}

#[test]
fn old_launch_json_without_cwd_parses() {
    let msg: ClientMsg =
        serde_json::from_str(r#"{"Launch":{"name":"sh","command":"sh","args":[]}}"#)
            .expect("a Launch from an older client still parses");
    match msg {
        ClientMsg::Launch { name, command, args, cwd } => {
            assert_eq!(name, "sh");
            assert_eq!(command, "sh");
            assert!(args.is_empty());
            assert_eq!(cwd, None);
        }
        other => panic!("expected Launch, got {other:?}"),
    }
}

#[test]
fn launch_with_cwd_spawns_the_app_in_that_directory() {
    let dir = std::env::temp_dir().join(format!("tuiui-launch-cwd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    let want = dir.to_string_lossy().into_owned();

    let mut core = SessionCore::new(120, 30, Config { apps: vec![], desktop_enabled: false, ..Config::default() });
    core.apply(ClientMsg::Launch {
        name: "pwd".into(),
        command: "sh".into(),
        args: vec!["-c".into(), "pwd".into()],
        cwd: Some(want.clone()),
    });
    let mut comp = Compositor::new(120, 30);
    let mut found = false;
    for _ in 0..150 {
        let frame = core.build_frame();
        let buf = comp.composite(&frame.layers, None).clone();
        if contains(&buf, &want) {
            found = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    core.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(found, "the app never printed its cwd ({want})");
}
