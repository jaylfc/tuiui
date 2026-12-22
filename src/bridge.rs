//! `tuiui bridge --app <app> [--read-only]`: a stdio pipe to the apphost,
//! scoped to one app.

use crate::apphost::proto::{HostEvt, HostReq};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

/// Largest grid a remote `Resize` may ask for.
const MAX_COLS: i32 = 1000;
const MAX_ROWS: i32 = 500;
/// Largest scroll step either way (the emulator keeps 10k lines).
const MAX_SCROLL: i32 = 10_000;
/// Most non-frame events (and unanswered requests) before stdin is left unread.
const MAX_WAITING: usize = 64;
/// Most base64 image bytes carried over from replaced frames.
const MAX_CARRIED_IMAGE_BYTES: usize = 64 << 20;

/// Parsed `tuiui bridge` arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeOpts {
    /// The app target: an id or a name, resolved by `target::resolve_app`.
    pub app: String,
    pub read_only: bool,
}

const USAGE: &str = "usage: tuiui bridge --app <app> [--read-only]   (ids and names: `tuiui ps`)";

/// Parse `tuiui bridge --app <app> [--read-only]`.
pub fn parse_args(args: &[String]) -> Result<BridgeOpts, String> {
    let mut app = None;
    let mut read_only = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--app" if app.is_none() => match it.next() {
                Some(v) if !v.is_empty() && !v.starts_with('-') => app = Some(v.clone()),
                _ => return Err(format!("--app needs a value\n{USAGE}")),
            },
            "--read-only" => read_only = true,
            other => return Err(format!("unknown option '{other}'\n{USAGE}")),
        }
    }
    app.map(|app| BridgeOpts { app, read_only }).ok_or_else(|| USAGE.to_string())
}

/// What a remote request becomes on the apphost socket (stub).
fn filter_request(req: HostReq, _app: u64, _read_only: bool) -> Option<HostReq> {
    Some(req)
}

/// What an apphost event becomes on stdout (stub).
fn filter_event(evt: HostEvt, _app: u64) -> Option<HostEvt> {
    Some(evt)
}

/// Events waiting for stdout (stub: a plain queue).
#[derive(Default)]
struct Outbox {
    events: VecDeque<HostEvt>,
}

impl Outbox {
    fn push(&mut self, evt: HostEvt) {
        self.events.push_back(evt);
    }
    fn pop(&mut self) -> Option<HostEvt> {
        self.events.pop_front()
    }
    /// Note a forwarded request that will be answered.
    fn expect_reply(&mut self) {}
    fn is_full(&self) -> bool {
        false
    }
}

/// The size to put back on detach (stub).
fn restore_size(_original: (i32, i32), _asked: &[(i32, i32)], _newest: (i32, i32)) -> Option<(i32, i32)> {
    None
}

/// Run the bridge (stub: copies lines both ways, numeric id only).
pub fn run(opts: BridgeOpts) -> std::io::Result<i32> {
    let _ = (opts.app, opts.read_only);
    let Ok(stream) = UnixStream::connect(crate::protocol::apphost_socket_path()) else {
        eprintln!("tuiui bridge: no apphost running (start it with `tuiui`)");
        return Ok(1);
    };
    let mut writer = stream.try_clone()?;
    std::thread::spawn(move || {
        let mut r = BufReader::new(stream);
        let mut line = String::new();
        let mut out = std::io::stdout();
        while r.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
            if out.write_all(line.as_bytes()).and_then(|_| out.flush()).is_err() {
                break;
            }
            line.clear();
        }
    });
    std::io::copy(&mut std::io::stdin().lock(), &mut writer)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apphost::proto::{ImgBlob, RosterEntry};
    use crate::apphost::AppListEntry;
    use crate::buffer::CellBuffer;
    use crate::kittygfx::Placement;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_bridge_args() {
        assert_eq!(parse_args(&s(&["--app", "7"])), Ok(BridgeOpts { app: "7".into(), read_only: false }));
        assert!(parse_args(&s(&["--read-only", "--app", "x"])).unwrap().read_only);
        for bad in [
            &[][..],
            &["--app"],
            &["--app", "--read-only"],
            &["--app", ""],
            &["7"],
            &["--desktop"],
            &["--app", "1", "--desktop"],
            &["--app", "1", "--app", "2"],
        ] {
            assert!(parse_args(&s(bad)).is_err(), "{bad:?} must be refused");
        }
    }

    /// Every `HostReq` variant aimed at app `a`. The match makes a new variant
    /// fail to compile here too.
    fn requests(a: u64) -> Vec<HostReq> {
        let all = vec![
            HostReq::Spawn { req_id: 1, cmd: "sh".into(), args: vec![], cwd: None, cols: 80, rows: 24 },
            HostReq::Input { app: a, bytes: vec![b'x'] },
            HostReq::Resize { app: a, cols: 80, rows: 24 },
            HostReq::Scroll { app: a, lines: 3 },
            HostReq::SetMeta { app: a, meta: vec![1] },
            HostReq::Kill { app: a },
            HostReq::ListApps,
            HostReq::Shutdown,
            HostReq::Watch { apps: vec![a] },
            HostReq::ReadText { req_id: 1, app: a, from: 0, count: 10 },
            HostReq::Respawn { req_id: 1, app: a, cmd: None, args: None, cwd: None },
        ];
        for r in &all {
            match r {
                HostReq::Spawn { .. }
                | HostReq::Input { .. }
                | HostReq::Resize { .. }
                | HostReq::Scroll { .. }
                | HostReq::SetMeta { .. }
                | HostReq::Kill { .. }
                | HostReq::ListApps
                | HostReq::Shutdown
                | HostReq::Watch { .. }
                | HostReq::ReadText { .. }
                | HostReq::Respawn { .. } => {}
            }
        }
        all
    }

    fn name(r: &HostReq) -> String {
        format!("{r:?}").split([' ', '{', '(']).next().unwrap_or_default().to_string()
    }

    #[test]
    fn request_filter_covers_every_variant_mode_and_app() {
        const APP: u64 = 7;
        for read_only in [true, false] {
            for target in [APP, 8] {
                for req in requests(target) {
                    let what = format!("{} ro={read_only} app={target}", name(&req));
                    let own = target == APP;
                    let expect: Option<HostReq> = match &req {
                        // Rewritten whatever it asked for.
                        HostReq::Watch { .. } => Some(HostReq::Watch { apps: vec![APP] }),
                        HostReq::ListApps => Some(HostReq::ListApps),
                        HostReq::ReadText { .. } => own.then(|| req.clone()),
                        HostReq::Input { .. } | HostReq::Resize { .. } | HostReq::Scroll { .. } => {
                            (own && !read_only).then(|| req.clone())
                        }
                        _ => None,
                    };
                    let got = filter_request(req, APP, read_only);
                    assert_eq!(format!("{got:?}"), format!("{expect:?}"), "{what}");
                }
            }
        }
    }

    #[test]
    fn request_filter_rewrites_any_watch() {
        for apps in [vec![], vec![8], vec![7, 8, 9]] {
            let got = filter_request(HostReq::Watch { apps }, 7, true);
            assert_eq!(format!("{got:?}"), format!("{:?}", Some(HostReq::Watch { apps: vec![7] })));
        }
    }

    #[test]
    fn request_filter_bounds_the_numbers_it_forwards() {
        let pass = |r| filter_request(r, 1, false);
        for (cols, rows) in [(1, 10), (0, 10), (10, 0), (-1, 10), (MAX_COLS + 1, 10), (10, MAX_ROWS + 1), (i32::MAX, i32::MAX), (65537, 24)] {
            assert!(pass(HostReq::Resize { app: 1, cols, rows }).is_none(), "resize {cols}x{rows}");
        }
        assert!(pass(HostReq::Resize { app: 1, cols: 2, rows: 1 }).is_some());
        assert!(pass(HostReq::Resize { app: 1, cols: MAX_COLS, rows: MAX_ROWS }).is_some());
        for (asked, sent) in [(i32::MAX, MAX_SCROLL), (i32::MIN, -MAX_SCROLL), (-3, -3)] {
            match pass(HostReq::Scroll { app: 1, lines: asked }) {
                Some(HostReq::Scroll { lines, .. }) => assert_eq!(lines, sent),
                other => panic!("scroll {asked}: {other:?}"),
            }
        }
    }

    fn frame(app: u64, mark: &str, images: &[(u32, &str)], bells: u32, clip: Option<&str>) -> HostEvt {
        HostEvt::Frame {
            app,
            grid: CellBuffer::new(2, 1),
            placements: vec![],
            images: images.iter().map(|(i, d)| ImgBlob { image_id: *i, png_b64: d.to_string() }).collect(),
            alive: true,
            mouse: Default::default(),
            bells,
            clip: clip.map(str::to_string),
            title: Some(mark.into()),
            cursor: None,
            bracketed_paste: false,
            scroll_offset: 0,
        }
    }

    fn list_entry(app: u64) -> AppListEntry {
        AppListEntry { app, cmd: "sh".into(), args: vec![], pid: None, cols: 80, rows: 24, age_secs: 0, alive: true, meta: vec![], title: None, cwd: None }
    }

    #[test]
    fn event_filter_passes_only_the_granted_app() {
        const APP: u64 = 7;
        for target in [APP, 8] {
            let own = target == APP;
            let events = vec![
                frame(target, "f", &[], 0, None),
                HostEvt::Gone { app: target, exit: Some(0) },
                HostEvt::Text { req_id: 1, app: target, lines: vec![], total: 0 },
                HostEvt::Respawned { req_id: 0, app: target, pid: None },
                HostEvt::Spawned { req_id: 1, app: target, pid: None },
                HostEvt::SpawnFailed { req_id: 1, error: "no".into() },
            ];
            for evt in events {
                let keep = own && !matches!(evt, HostEvt::Spawned { .. } | HostEvt::SpawnFailed { .. });
                let what = format!("{evt:?} app={target}");
                assert_eq!(filter_event(evt, APP).is_some(), keep, "{what}");
            }
        }
    }

    #[test]
    fn event_filter_cuts_roster_and_app_list() {
        let entry = |app| RosterEntry { app, meta: vec![], pid: None };
        match filter_event(HostEvt::Roster { apps: vec![entry(8), entry(7), entry(9)], proto: 10 }, 7) {
            Some(HostEvt::Roster { apps, proto }) => {
                assert_eq!(apps.iter().map(|a| a.app).collect::<Vec<_>>(), [7]);
                assert_eq!(proto, 10);
            }
            other => panic!("{other:?}"),
        }
        match filter_event(HostEvt::AppList { apps: vec![list_entry(8), list_entry(7)] }, 7) {
            Some(HostEvt::AppList { apps }) => assert_eq!(apps.iter().map(|a| a.app).collect::<Vec<_>>(), [7]),
            other => panic!("{other:?}"),
        }
    }

    fn drain(o: &mut Outbox) -> Vec<String> {
        std::iter::from_fn(|| o.pop())
            .map(|e| match e {
                HostEvt::Frame { title, .. } => title.unwrap_or_default(),
                HostEvt::Gone { .. } => "Gone".into(),
                HostEvt::Respawned { .. } => "Respawned".into(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn only_the_newest_frame_is_kept_and_it_moves_to_the_end() {
        let mut o = Outbox::default();
        for m in ["F1", "F2", "F3"] {
            o.push(frame(1, m, &[], 0, None));
        }
        o.push(HostEvt::Gone { app: 1, exit: None });
        assert_eq!(drain(&mut o), ["F3", "Gone"]);
        o.push(frame(1, "F1", &[], 0, None));
        o.push(HostEvt::Respawned { req_id: 0, app: 1, pid: None });
        o.push(frame(1, "F2", &[], 0, None));
        assert_eq!(drain(&mut o), ["Respawned", "F2"]);
    }

    fn popped(o: &mut Outbox) -> (Vec<(u32, String)>, u32, Option<String>) {
        match o.pop() {
            Some(HostEvt::Frame { images, bells, clip, .. }) => {
                (images.into_iter().map(|b| (b.image_id, b.png_b64)).collect(), bells, clip)
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_replaced_frame_hands_on_images_bells_and_clip() {
        let mut o = Outbox::default();
        o.push(frame(1, "F1", &[(1, "old1"), (2, "two")], 2, Some("first")));
        o.push(frame(1, "F2", &[(1, "new1")], 3, None));
        o.push(frame(1, "F3", &[(3, "three")], 0, None));
        let (images, bells, clip) = popped(&mut o);
        let want = [(2, "two"), (1, "new1"), (3, "three")].map(|(i, d)| (i, d.to_string()));
        assert_eq!(images, want);
        assert_eq!(bells, 5);
        assert_eq!(clip.as_deref(), Some("first"));
        // A newer clip wins; bells saturate.
        o.push(frame(1, "F1", &[], u32::MAX, Some("a")));
        o.push(frame(1, "F2", &[], 4, Some("b")));
        let (_, bells, clip) = popped(&mut o);
        assert_eq!((bells, clip.as_deref()), (u32::MAX, Some("b")));
    }

    #[test]
    fn carried_images_are_bounded_and_unplaced_ones_go_first() {
        let big = "A".repeat(MAX_CARRIED_IMAGE_BYTES / 2);
        let mut o = Outbox::default();
        // 1 is placed by the newest frame, 2 and 3 are not.
        o.push(frame(1, "F1", &[(1, &big), (2, &big), (3, "small")], 0, None));
        let mut newest = frame(1, "F2", &[(4, "new")], 0, None);
        if let HostEvt::Frame { placements, .. } = &mut newest {
            placements.push(Placement { image_id: 1, col: 0, row: 0, cols: 1, rows: 1 });
        }
        o.push(newest);
        let (images, _, _) = popped(&mut o);
        assert_eq!(images.iter().map(|b| b.0).collect::<Vec<_>>(), [1, 3, 4]);
        // A blob over the bound on its own is dropped once it is carried.
        let huge = "A".repeat(MAX_CARRIED_IMAGE_BYTES + 1);
        o.push(frame(1, "F1", &[(1, &huge)], 0, None));
        o.push(frame(1, "F2", &[], 0, None));
        assert!(popped(&mut o).0.is_empty());
    }

    #[test]
    fn stdin_waits_on_unanswered_requests_and_queued_events() {
        let reply = |n| HostEvt::Text { req_id: n, app: 1, lines: vec![], total: 0 };
        let mut o = Outbox::default();
        for _ in 0..MAX_WAITING {
            o.expect_reply();
        }
        assert!(!o.is_full(), "exactly the bound is not over it");
        o.expect_reply();
        assert!(o.is_full(), "unanswered requests count before any reply arrives");
        o.push(reply(1));
        assert!(o.is_full(), "a queued reply is still waiting");
        let _ = o.pop();
        assert!(!o.is_full());
        // Events nobody asked for count while they wait; frames do not.
        let mut o = Outbox::default();
        o.push(frame(1, "F", &[], 0, None));
        for _ in 0..MAX_WAITING {
            o.push(HostEvt::Respawned { req_id: 0, app: 1, pid: None });
        }
        assert!(!o.is_full());
        o.push(HostEvt::Respawned { req_id: 0, app: 1, pid: None });
        assert!(o.is_full());
    }

    #[test]
    fn restores_the_size_only_if_the_remote_changed_it_and_nobody_else_did() {
        let was = (80, 24);
        assert_eq!(restore_size(was, &[], was), None, "never resized");
        assert_eq!(restore_size(was, &[], (100, 30)), None, "someone else resized");
        assert_eq!(restore_size(was, &[(50, 10)], (50, 10)), Some(was));
        assert_eq!(restore_size(was, &[(50, 10)], was), Some(was), "the frame may lag behind");
        assert_eq!(restore_size(was, &[(50, 10), (60, 12)], (50, 10)), Some(was), "an earlier ask");
        assert_eq!(restore_size(was, &[(50, 10)], (100, 30)), None, "changed by someone else since");
        assert_eq!(restore_size(was, &[was], was), None, "asked for what it already was");
    }
}
