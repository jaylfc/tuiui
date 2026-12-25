//! Background poller that refreshes a shared [`SystemState`] on throttled
//! cadences. Clock + CPU/memory update ~every second; the shell-backed metrics
//! (WiFi/volume/Bluetooth) refresh ~every three seconds. Saved systems and
//! provider lists refresh about every 20 seconds, each on its own thread. All
//! shell-outs are timeout-guarded, so the poller can never hang the desktop.
//! While no desktop is attached nobody sees any of it, and nothing is polled.

use crate::apphost::wake::Wakers;
use crate::system::{backend, BatteryInfo, ClockInfo, SystemState};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

/// Owns a background thread that periodically refreshes a shared snapshot.
pub struct SystemPoller {
    state: Arc<RwLock<SystemState>>,
    clock: Arc<Mutex<Clock>>,
    gate: Arc<Gate>,
}

/// Shut while no desktop is attached. The poller's threads pass it before each round.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    opened: Condvar,
}

impl Gate {
    fn set(&self, open: bool) {
        *self.open.lock().unwrap_or_else(|e| e.into_inner()) = open;
        self.opened.notify_all();
    }

    fn pass(&self) {
        let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let _open = self.opened.wait_while(open, |open| !*open).unwrap_or_else(|e| e.into_inner());
    }
}

/// The clock starts `date` only when the minute has changed: every time zone is
/// a whole number of minutes away from UTC. Another time zone, or another
/// language, shows with the next minute.
#[derive(Default)]
struct Clock {
    minute: Option<u64>,
    shown: ClockInfo,
}

impl Clock {
    fn now(&mut self) -> ClockInfo {
        let since_1970 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        self.at(since_1970.map_or(0, |d| d.as_secs() / 60), ask_date);
        ClockInfo { uptime_secs: sysinfo::System::uptime(), ..self.shown.clone() }
    }

    fn at(&mut self, minute: u64, ask: impl FnOnce() -> ClockInfo) {
        // Without an answer it asks again the next time.
        if self.minute != Some(minute) || self.shown.time.is_empty() {
            self.shown = ask();
            self.minute = Some(minute);
        }
    }
}

impl SystemPoller {
    /// Spawn the poller thread and return a handle whose `state()` is updated in
    /// place. The thread runs for the lifetime of the process (daemon), and rests
    /// until [`Self::set_attached`] says that somebody looks.
    /// It wakes `wakers` when something in the snapshot changed.
    pub fn start(wakers: Wakers) -> Self {
        let state = Arc::new(RwLock::new(SystemState::default()));
        let (clock, gate) = (Arc::<Mutex<Clock>>::default(), Arc::<Gate>::default());
        let (worker, its_clock, its_gate) = (state.clone(), clock.clone(), gate.clone());
        std::thread::spawn(move || run(worker, wakers, its_clock, its_gate));
        SystemPoller { state, clock, gate }
    }

    /// Whether a desktop is attached. Call it before the first look for a new
    /// one: that look writes the time next to the bells that rang meanwhile.
    pub fn set_attached(&self, attached: bool) {
        if attached {
            let clock = self.clock.lock().unwrap_or_else(|e| e.into_inner()).now();
            if let Ok(mut s) = self.state.write() {
                s.clock = clock;
            }
        }
        self.gate.set(attached);
    }

    /// The shared snapshot handle (cloned into the session).
    pub fn state(&self) -> Arc<RwLock<SystemState>> {
        self.state.clone()
    }
}

/// Change the shared snapshot, and wake the desktop only if that made a difference.
fn update(state: &RwLock<SystemState>, wakers: &Wakers, change: impl FnOnce(&mut SystemState)) {
    let changed = {
        let Ok(mut s) = state.write() else { return };
        let before = s.clone();
        change(&mut s);
        *s != before
    };
    if changed {
        wakers.wake_all();
    }
}

fn run(state: Arc<RwLock<SystemState>>, wakers: Wakers, clock: Arc<Mutex<Clock>>, gate: Arc<Gate>) {
    gate.pass();
    let backend = backend();
    let mut sys = sysinfo::System::new_all();
    let mut last_slow = Instant::now()
        .checked_sub(Duration::from_secs(10))
        .unwrap_or_else(Instant::now);

    // Remote reachability + calendar events refresh on their own (slowest)
    // cadence, on a separate thread so a slow ssh-port probe or `khal` run can
    // never delay the clock/CPU updates.
    {
        let state = state.clone();
        let wakers = wakers.clone();
        let gate = gate.clone();
        std::thread::spawn(move || loop {
            gate.pass();
            let online = probe_remotes();
            let events = read_khal_events();
            update(&state, &wakers, |s| {
                s.remotes_online = online;
                s.events = events;
            });
            std::thread::sleep(Duration::from_secs(20));
        });
    }

    // Its own thread: a slow provider must not hold up the dots of the saved
    // systems. The desktop wakes only when the list changed; `update` does that.
    {
        let state = state.clone();
        let wakers = wakers.clone();
        let gate = gate.clone();
        std::thread::spawn(move || {
            let mut providers =
                crate::systemsprov::Providers::new("/etc/tuiui/systems.d".into(), 0);
            loop {
                gate.pass();
                let provided = providers.round(Instant::now(), &|program, args| {
                    crate::system::run_capped(program, args, 3)
                });
                update(&state, &wakers, |s| s.provided = provided);
                std::thread::sleep(Duration::from_secs(20));
            }
        });
    }

    loop {
        gate.pass();
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        let cpu_pct = sys.global_cpu_usage();
        let (used, total) = (sys.used_memory(), sys.total_memory());
        let clock = clock.lock().unwrap_or_else(|e| e.into_inner()).now();
        let battery = read_battery();

        // The shell-backed metrics refresh less often than CPU/clock.
        let slow = last_slow.elapsed() >= Duration::from_secs(3);
        let readout = if slow {
            last_slow = Instant::now();
            Some((backend.read(), backend.caps()))
        } else {
            None
        };

        update(&state, &wakers, |s| {
            s.clock = clock;
            s.cpu_pct = cpu_pct;
            s.mem.used = used;
            s.mem.total = total;
            s.battery = battery;
            if let Some((r, caps)) = readout {
                s.wifi = r.wifi;
                s.bluetooth = r.bluetooth;
                s.volume = r.volume;
                s.known_networks = r.known_networks;
                s.caps = caps;
            }
        });

        std::thread::sleep(Duration::from_secs(1));
    }
}

/// The local time, asked for now: the snapshot stands still while no desktop is attached.
pub fn local_time() -> String {
    crate::system::run_capped("date", &["+%H:%M"], 1).unwrap_or_default().trim().to_string()
}

/// Local time via `date`: it knows the time zone and the language, without a dependency.
fn ask_date() -> ClockInfo {
    let time = local_time();
    let date = crate::system::run_capped("date", &["+%a %d %b"], 1)
        .unwrap_or_default()
        .trim()
        .to_string();
    // Civil date for the menubar calendar (one call, parsed locally).
    let ymd = crate::system::run_capped("date", &["+%Y-%m-%d"], 1).unwrap_or_default();
    let mut parts = ymd.trim().splitn(3, '-');
    let year = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let month = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let day = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    ClockInfo { time, date, uptime_secs: 0, year, month, day }
}

/// Battery is reported only on hosts that have one; `None` hides the segment.
/// Linux reads sysfs directly; macOS shells out to `pmset` (timeout-guarded).
fn read_battery() -> Option<BatteryInfo> {
    #[cfg(target_os = "linux")]
    {
        let rd = std::fs::read_dir("/sys/class/power_supply").ok()?;
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with("BAT") {
                continue;
            }
            let p = e.path();
            let cap = std::fs::read_to_string(p.join("capacity"))
                .ok()
                .and_then(|s| s.trim().parse::<u8>().ok());
            if let Some(pct) = cap {
                let charging = std::fs::read_to_string(p.join("status"))
                    .map(|s| matches!(s.trim(), "Charging" | "Full"))
                    .unwrap_or(false);
                return Some(BatteryInfo { pct: pct.min(100), charging });
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        let out = crate::system::run_capped("pmset", &["-g", "batt"], 1)?;
        parse_pmset_batt(&out)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Probe each saved remote system's ssh port (TCP connect, 400ms cap) so the
/// Systems menu can show a live ●/○ reachability dot.
fn probe_remotes() -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for sys in crate::systems::load() {
        let host = sys.host.rsplit('@').next().unwrap_or(&sys.host).to_string();
        let port = sys.port.unwrap_or(22);
        let online = std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port))
            .ok()
            .and_then(|mut addrs| addrs.next())
            .map(|addr| {
                std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(400)).is_ok()
            })
            .unwrap_or(false);
        out.push((sys.name, online));
    }
    out
}

/// Upcoming events for the calendar popover, via `khal` when installed (the
/// catalog's terminal calendar). Missing khal → empty, popover shows none.
fn read_khal_events() -> Vec<crate::system::CalEvent> {
    let Some(out) = crate::system::run_capped(
        "khal",
        &["list", "--format", "{start-date-full}|{start-time} {title}", "today", "30d"],
        4,
    ) else {
        return Vec::new();
    };
    parse_khal_events(&out)
}

/// Parse khal `--format "{start-date-full}|{start-time} {title}"` lines. Day
/// headers and anything without the `|` or a parseable Y-M-D date are skipped,
/// so an unexpected khal config degrades to fewer events, never garbage.
fn parse_khal_events(out: &str) -> Vec<crate::system::CalEvent> {
    let mut events = Vec::new();
    for line in out.lines() {
        let Some((date, text)) = line.split_once('|') else { continue };
        let Some((y, m, d)) = parse_ymd(date.trim()) else { continue };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        events.push(crate::system::CalEvent { year: y, month: m, day: d, text: text.to_string() });
        if events.len() >= 30 {
            break;
        }
    }
    events
}

/// Parse a date as `YYYY-MM-DD` or `DD.MM.YYYY` (khal's `start-date-full`
/// honours the user's locale dateformat; these cover the common defaults).
fn parse_ymd(s: &str) -> Option<(i32, u32, u32)> {
    let parts: Vec<&str> = if s.contains('-') {
        s.splitn(3, '-').collect()
    } else if s.contains('.') {
        let mut v: Vec<&str> = s.splitn(3, '.').collect();
        v.reverse(); // DD.MM.YYYY → YYYY MM DD
        v
    } else {
        return None;
    };
    if parts.len() != 3 {
        return None;
    }
    let y: i32 = parts[0].trim().parse().ok()?;
    let m: u32 = parts[1].trim().parse().ok()?;
    let d: u32 = parts[2].trim().parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || y < 1970 {
        return None;
    }
    Some((y, m, d))
}

/// Parse `pmset -g batt` output, e.g.
/// `Now drawing from 'AC Power'\n -InternalBattery-0 (id=…)  85%; charging; …`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_pmset_batt(out: &str) -> Option<BatteryInfo> {
    let pct = out
        .split_whitespace()
        .find_map(|w| w.strip_suffix("%;").or_else(|| w.strip_suffix('%')))
        .and_then(|n| n.parse::<u8>().ok())?;
    // "discharging" contains "charging", so match the delimited token.
    let charging = out.contains("AC Power") || out.contains("; charging") || out.contains("; charged");
    Some(BatteryInfo { pct: pct.min(100), charging })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_different_snapshot_wakes_the_desktop() {
        let (state, wakers) = (RwLock::new(SystemState::default()), Wakers::default());
        let waiter = wakers.register();
        waiter.clear();
        update(&state, &wakers, |s| s.cpu_pct = 0.0);
        assert!(!waiter.is_set(), "nothing changed");
        update(&state, &wakers, |s| s.cpu_pct = 12.0);
        assert!(waiter.is_set(), "a new number");
    }

    #[test]
    fn the_clock_asks_only_when_the_minute_changed() {
        let mut clock = Clock::default();
        let mut asked = 0;
        let mut at = |minute, answer: &str| {
            clock.at(minute, || {
                asked += 1;
                ClockInfo { time: answer.into(), ..Default::default() }
            });
            (clock.shown.time.clone(), asked)
        };
        assert_eq!(at(7, ""), (String::new(), 1));
        assert_eq!(at(7, "10:07"), ("10:07".into(), 2), "no answer before");
        assert_eq!(at(7, "wrong"), ("10:07".into(), 2));
        assert_eq!(at(8, "10:08"), ("10:08".into(), 3));
        assert_eq!(at(3, "10:03"), ("10:03".into(), 4), "somebody set the clock back");
    }

    #[test]
    fn a_new_desktop_has_the_time_before_the_first_round() {
        // Without its threads, so that nothing else can write the time.
        let poller = SystemPoller { state: Default::default(), clock: Default::default(), gate: Default::default() };
        poller.set_attached(true);
        let clock = poller.state().read().unwrap().clock.clone();
        assert!(clock.time.len() == 5 && clock.year >= 2026, "{clock:?}");
    }

    #[test]
    fn pmset_output_parses_pct_and_charging() {
        let charging = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=123)\t85%; charging; 0:42 remaining present: true";
        let b = parse_pmset_batt(charging).unwrap();
        assert_eq!(b.pct, 85);
        assert!(b.charging);

        let discharging = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=123)\t47%; discharging; 3:10 remaining present: true";
        let b = parse_pmset_batt(discharging).unwrap();
        assert_eq!(b.pct, 47);
        assert!(!b.charging, "'discharging' must not read as charging");

        assert!(parse_pmset_batt("Now drawing from 'AC Power'").is_none(), "no battery line → None");
    }

    #[test]
    fn khal_lines_parse_and_headers_skip() {
        let out = "Today, 2026-06-10\n2026-06-10|09:30 Standup\n2026-06-11| All-day thing\nnot an event\n15.06.2026|14:00 Dentist\n";
        let ev = parse_khal_events(out);
        assert_eq!(ev.len(), 3);
        assert_eq!((ev[0].year, ev[0].month, ev[0].day), (2026, 6, 10));
        assert_eq!(ev[0].text, "09:30 Standup");
        assert_eq!((ev[2].year, ev[2].month, ev[2].day), (2026, 6, 15), "DD.MM.YYYY accepted");
    }

    #[test]
    fn bad_dates_rejected() {
        assert!(parse_ymd("garbage").is_none());
        assert!(parse_ymd("2026-13-01").is_none());
        assert_eq!(parse_ymd("2026-06-10"), Some((2026, 6, 10)));
        assert_eq!(parse_ymd("10.06.2026"), Some((2026, 6, 10)));
    }
}
