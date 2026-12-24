use tuiui::system::{ClockInfo, MemInfo, SystemState, VolumeInfo, WifiInfo};
use tuiui::tray::{tray_segments, SegmentKind};

fn sample() -> SystemState {
    SystemState {
        clock: ClockInfo {
            time: "09:41".into(),
            date: "Wed 04 Jun".into(),
            uptime_secs: 0,
            year: 2026,
            month: 6,
            day: 4,
        },
        cpu_pct: 32.0,
        mem: MemInfo { used: 6, total: 10 },
        wifi: Some(WifiInfo { ssid: "wlan".into(), signal: 3, enabled: true }),
        volume: VolumeInfo { level: 60, muted: false },
        ..Default::default()
    }
}

#[test]
fn segments_are_right_aligned_and_on_row_zero() {
    let segs = tray_segments(&sample(), 100, 9, 0);
    let clock = segs.iter().find(|s| s.kind == SegmentKind::Clock).unwrap();
    let max_x = segs.iter().map(|s| s.rect.x + s.rect.w).max().unwrap();
    assert_eq!(clock.rect.x + clock.rect.w, max_x);
    assert!(segs.iter().all(|s| s.rect.y == 0));
}

#[test]
fn narrow_width_drops_cpu_but_keeps_clock() {
    let wide = tray_segments(&sample(), 100, 9, 0);
    let narrow = tray_segments(&sample(), 24, 9, 0);
    assert!(narrow.iter().any(|s| s.kind == SegmentKind::Clock));
    assert!(!narrow.iter().any(|s| s.kind == SegmentKind::Cpu));
    assert!(wide.iter().any(|s| s.kind == SegmentKind::Cpu));
}

#[test]
fn segments_do_not_overlap() {
    let segs = tray_segments(&sample(), 100, 9, 0);
    for pair in segs.windows(2) {
        assert!(pair[0].rect.x + pair[0].rect.w <= pair[1].rect.x);
    }
}

use tuiui::geometry::Point;
use tuiui::system::ControlIntent;
use tuiui::tray::Tray;

#[test]
fn clicking_a_segment_opens_then_closes_its_popover() {
    let mut tray = Tray::new();
    let segs = tray_segments(&sample(), 100, 9, 0);
    let vol = segs.iter().find(|s| s.kind == SegmentKind::Volume).unwrap();
    assert!(tray.on_menubar_click(Point::new(vol.rect.x, 0), &segs));
    assert_eq!(tray.open(), Some(SegmentKind::Volume));
    // Clicking the same segment again closes it.
    assert!(tray.on_menubar_click(Point::new(vol.rect.x, 0), &segs));
    assert_eq!(tray.open(), None);
}

#[test]
fn volume_popover_arrows_yield_intents() {
    let mut tray = Tray::new();
    tray.force_open(SegmentKind::Volume);
    let r = tray.render(100, 30, &sample());
    let up = r.hits.iter().find(|h| h.intent == ControlIntent::VolumeUp).unwrap();
    assert_eq!(tray.on_popover_click(up.rect.center(), &r), Some(ControlIntent::VolumeUp));
    let down = r.hits.iter().find(|h| h.intent == ControlIntent::VolumeDown).unwrap();
    assert_eq!(tray.on_popover_click(down.rect.center(), &r), Some(ControlIntent::VolumeDown));
}

#[test]
fn closed_tray_renders_nothing() {
    let tray = Tray::new();
    let r = tray.render(100, 30, &sample());
    assert!(r.layers.is_empty());
    assert!(r.bounds.is_none());
}

#[test]
fn clock_segment_shows_date_and_time_when_wide() {
    let segs = tray_segments(&sample(), 100, 9, 0);
    let clock = segs.iter().find(|s| s.kind == SegmentKind::Clock).unwrap();
    assert_eq!(clock.text, "Wed 04 Jun 09:41");
    // When space is tight the clock narrows to time-only instead of vanishing.
    let narrow = tray_segments(&sample(), 24, 9, 0);
    let clock = narrow.iter().find(|s| s.kind == SegmentKind::Clock).unwrap();
    assert_eq!(clock.text, "09:41");
}

#[test]
fn clock_popover_is_a_calendar_with_month_nav() {
    let mut tray = Tray::new();
    tray.force_open(SegmentKind::Clock);
    let r = tray.render(100, 30, &sample());
    assert!(!r.layers.is_empty());
    let prev = r.hits.iter().find(|h| h.intent == ControlIntent::CalendarPrev);
    let next = r.hits.iter().find(|h| h.intent == ControlIntent::CalendarNext);
    assert!(prev.is_some() && next.is_some(), "calendar has ◂ ▸ month navigation");
    // Stepping a month changes the rendered grid (bounds stay a calendar box).
    tray.calendar_step(1);
    let r2 = tray.render(100, 30, &sample());
    assert!(r2.bounds.is_some());
}

#[test]
fn calendar_grid_marks_today() {
    // June 2026: the 4th is a Thursday — the calendar must place it in column 3.
    let weeks = tuiui::calendar::month_grid(2026, 6);
    assert_eq!(weeks[0][3], Some(4));
}

#[test]
fn bell_segment_appears_with_notifications() {
    let none = tray_segments(&sample(), 100, 9, 0);
    assert!(!none.iter().any(|s| s.kind == SegmentKind::Bell));
    let some = tray_segments(&sample(), 100, 9, 3);
    let bell = some.iter().find(|s| s.kind == SegmentKind::Bell).unwrap();
    assert!(bell.text.contains('3'));
}

#[test]
fn bell_popover_rows_focus_and_clear() {
    let mut tray = Tray::new();
    tray.notify(7, "claude".into(), "09:41".into());
    tray.notify(9, "btop".into(), "09:42".into());
    assert_eq!(tray.notif_count(), 2);
    tray.force_open(SegmentKind::Bell);
    let r = tray.render(100, 30, &sample());
    let focus = r.hits.iter().find(|h| h.intent == ControlIntent::NotifFocus(9));
    assert!(focus.is_some(), "newest notification row focuses its window");
    let clear = r.hits.iter().find(|h| h.intent == ControlIntent::NotifClear);
    assert!(clear.is_some(), "clear-all row present");
    tray.clear_notifs_for(9);
    assert!(!tray.has_notif_for(9));
    assert!(tray.has_notif_for(7));
    tray.clear_notifs();
    assert_eq!(tray.notif_count(), 0);
}

#[test]
fn calendar_lists_upcoming_events() {
    let mut st = sample();
    st.events = vec![
        tuiui::system::CalEvent { year: 2026, month: 6, day: 10, text: "09:30 Standup".into() },
    ];
    let mut tray = Tray::new();
    tray.force_open(SegmentKind::Clock);
    let r = tray.render(100, 30, &st);
    let buf = &r.layers[0].buf;
    let mut found = false;
    for y in 0..buf.height() {
        let row: String = (0..buf.width()).filter_map(|x| buf.get(x, y).map(|c| c.ch)).collect();
        if row.contains("Standup") {
            found = true;
        }
    }
    assert!(found, "event line rendered in the calendar popover");
}

/// A notice is read to its end. In one row, "Nothing was stopped" was cut off,
/// and "clear all" stood on top of the last notice.
#[test]
fn a_long_notice_is_shown_whole_and_every_row_of_it_is_the_notice() {
    let mut tray = Tray::new();
    for n in 0..12 {
        tray.notify(n, "older".into(), "09:40".into());
    }
    let said = "pid 4194304 (systemd-executor) asked tuiui to stop without a confirmation. Nothing was stopped.";
    tray.notify(77, said.into(), "09:41".into());
    tray.force_open(SegmentKind::Bell);
    for h in [6, 10, 13, 30] {
        let r = tray.render(100, h, &sample());
        let (buf, bounds) = (&r.layers[0].buf, r.bounds.unwrap());
        assert!(bounds.y + bounds.h <= h, "{h} rows: {bounds:?}");
        let rows: Vec<String> = (0..bounds.h).map(|y| (2..bounds.w - 2).map(|x| buf.get(x, y).unwrap().ch).collect()).collect();
        assert!(rows.iter().any(|r| r.starts_with("clear all")), "{rows:?}");
        if h == 6 {
            continue; // no room for all of it
        }
        let text = rows.join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(text.contains(&format!("09:41 {said}")), "{h} rows: {rows:?}");
        let zone = r.hits.iter().find(|z| z.intent == ControlIntent::NotifFocus(77)).unwrap().rect;
        let last = rows.iter().position(|r| r.contains("stopped.")).unwrap() as i32;
        assert!(zone.contains(tuiui::geometry::Point::new(bounds.x + 3, bounds.y + last)), "{h} rows: {zone:?}");
    }
}
