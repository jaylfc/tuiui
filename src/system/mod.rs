//! Host system state (clock, CPU/mem, battery, WiFi, Bluetooth, volume) and the
//! traits that read and control it. Portable metrics come from the `sysinfo`
//! crate; WiFi/volume/Bluetooth go through a per-OS backend.

/// A full snapshot of host state, refreshed by the poller and read each frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SystemState {
    pub clock: ClockInfo,
    pub cpu_pct: f32,
    pub mem: MemInfo,
    pub battery: Option<BatteryInfo>,
    pub wifi: Option<WifiInfo>,
    pub bluetooth: BluetoothInfo,
    pub volume: VolumeInfo,
    pub known_networks: Vec<String>,
    pub caps: BackendCaps,
    /// Reachability of the saved remote systems (name → ssh port answered),
    /// refreshed by the poller so the Systems menu can show ●/○ dots.
    pub remotes_online: Vec<(String, bool)>,
    /// Upcoming calendar events (from `khal` when installed), soonest first.
    pub events: Vec<CalEvent>,
    /// Systems named by other programs through `/etc/tuiui/systems.d`.
    /// Empty until one of them has answered. The Systems menu does not show
    /// them yet.
    pub provided: Vec<crate::systemsprov::ProvidedList>,
}

/// One upcoming calendar event for the menubar calendar popover.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CalEvent {
    /// Civil date of the event (local), for marking calendar days.
    pub year: i32,
    pub month: u32,
    pub day: u32,
    /// Display line, e.g. "09:30 Standup".
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClockInfo {
    pub time: String,
    pub date: String,
    pub uptime_secs: u64,
    /// Today's civil date (local time) for the menubar calendar; all zero until
    /// the first poll succeeds.
    pub year: i32,
    pub month: u32,
    pub day: u32,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MemInfo {
    pub used: u64,
    pub total: u64,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BatteryInfo {
    pub pct: u8,
    pub charging: bool,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WifiInfo {
    pub ssid: String,
    pub signal: u8,
    pub enabled: bool,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BtDevice {
    pub name: String,
    pub addr: String,
    pub connected: bool,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BluetoothInfo {
    pub enabled: bool,
    pub devices: Vec<BtDevice>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VolumeInfo {
    pub level: u8,
    pub muted: bool,
}
/// Which controls the active backend can actually perform (a missing helper tool
/// flips a bit off, so its popover renders read-only).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BackendCaps {
    pub volume: bool,
    pub wifi: bool,
    pub bluetooth: bool,
}

/// Four-segment signal bar, filled left-to-right for `signal` in 0..=4 (clamped).
pub fn bars_glyph(signal: u8) -> String {
    let n = signal.min(4) as usize;
    (0..4).map(|i| if i < n { '▮' } else { '·' }).collect()
}

/// Speaker glyph reflecting mute and level.
pub fn volume_glyph(v: &VolumeInfo) -> &'static str {
    if v.muted || v.level == 0 {
        "🔇"
    } else if v.level < 66 {
        "🔉"
    } else {
        "🔊"
    }
}

/// Integer percentage of `used`/`total`, guarding division by zero.
pub fn mem_pct(used: u64, total: u64) -> u8 {
    if total == 0 {
        0
    } else {
        ((used as u128 * 100) / total as u128) as u8
    }
}

/// A control action requested by a popover click, dispatched by the session to
/// the active backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlIntent {
    VolumeUp,
    VolumeDown,
    VolumeSet(u8),
    ToggleMute,
    WifiSetEnabled(bool),
    WifiConnectKnown(String),
    BtSetEnabled(bool),
    BtConnect { addr: String, connect: bool },
    /// Step the menubar calendar popover a month back/forward. Handled by the
    /// session's tray state, not the OS backend.
    CalendarPrev,
    CalendarNext,
    /// Focus the window a notification came from / clear all notifications.
    /// Handled by the session, not the OS backend.
    NotifFocus(u64),
    NotifClear,
}

/// The OS-specific slice of [`SystemState`] produced by a [`SystemMonitor`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SystemReadout {
    pub wifi: Option<WifiInfo>,
    pub bluetooth: BluetoothInfo,
    pub volume: VolumeInfo,
    pub known_networks: Vec<String>,
}

/// Reads the OS-specific parts of the snapshot. Portable metrics (CPU/mem/
/// battery) are filled in by the poller via `sysinfo`.
pub trait SystemMonitor: Send + Sync {
    fn read(&self) -> SystemReadout;
    fn caps(&self) -> BackendCaps;
}

/// Applies a [`ControlIntent`] to the host (best-effort, timeout-guarded).
pub trait SystemControl: Send + Sync {
    fn apply(&self, intent: &ControlIntent);
}

/// A backend is both a monitor and a controller.
pub trait Backend: SystemMonitor + SystemControl {}
impl<T: SystemMonitor + SystemControl> Backend for T {}

/// Fallback backend on unsupported targets: no caps, no-op control.
pub struct StubBackend;
impl SystemMonitor for StubBackend {
    fn read(&self) -> SystemReadout {
        SystemReadout::default()
    }
    fn caps(&self) -> BackendCaps {
        BackendCaps::default()
    }
}
impl SystemControl for StubBackend {
    fn apply(&self, _intent: &ControlIntent) {}
}

/// Pick the backend for the current OS. Returns a stub on unsupported targets.
pub fn backend() -> Box<dyn Backend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacBackend::new())
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxBackend::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Box::new(StubBackend)
    }
}

/// Directories searched for executables: `$PATH` in order, then
/// `$HOME/.local/bin` when `$PATH` lacks it. Per-user installers (Claude
/// Code, the Antigravity CLI `agy`, pipx) put binaries there, and a non-login
/// shell (tuiui started in a container or by a service) often has no such
/// entry. App detection and PTY launch both use this list so they agree.
pub fn exec_search_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME") {
        let local = std::path::Path::new(&home).join(".local/bin");
        if !dirs.contains(&local) {
            dirs.push(local);
        }
    }
    dirs
}

/// Run a command with a hard timeout, returning stdout on success.
/// Never blocks longer than `secs`; kills the child on timeout. This is the
/// **only** sanctioned way to shell out. It keeps a hung tool from freezing
/// any caller (the poller or a control dispatch).
pub fn run_capped(program: &str, args: &[&str], secs: u64) -> Option<String> {
    String::from_utf8(run_capped_bytes(program, args, secs)?).ok()
}

/// [`run_capped`] for output that may hold text in another encoding, such as
/// the greeting of a login: what is not UTF-8 is replaced.
pub fn run_capped_lossy(program: &str, args: &[&str], secs: u64) -> Option<String> {
    run_capped_bytes(program, args, secs).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// One byte more than this and the run is refused, so a program that never
/// stops writing cannot fill memory.
const MAX_OUTPUT: usize = 8 * 1024 * 1024;

fn run_capped_bytes(program: &str, args: &[&str], secs: u64) -> Option<Vec<u8>> {
    use std::os::fd::AsRawFd;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const POLL_MS: u64 = 20;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let end = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    let mut pipe = child.stdout.take()?;
    let fd = pipe.as_raw_fd();
    // Our end only: the program's end of a pipe has flags of its own.
    // SAFETY: `fd` is open for as long as `pipe` lives.
    let set = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    };
    if !set {
        end(&mut child);
        return None;
    }

    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut out = Vec::new();
    let mut open = true;
    loop {
        // Asked BEFORE reading: everything an ended program wrote is in the
        // pipe by then, so one read until it is empty has the whole answer. A
        // process it left in the background may keep the pipe open; it is not
        // ours, so it is neither waited for nor killed.
        let ended = match child.try_wait() {
            Ok(e) => e,
            Err(_) => {
                end(&mut child);
                return None;
            }
        };
        if open {
            match read_ready(&mut pipe, &mut out) {
                Some(more) => open = more,
                None => {
                    if ended.is_none() {
                        end(&mut child);
                    }
                    return None;
                }
            }
        }
        if let Some(status) = ended {
            return status.success().then_some(out);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            end(&mut child);
            return None;
        }
        let nap = left.min(Duration::from_millis(POLL_MS));
        if open {
            let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd, and the count says one.
            unsafe { libc::poll(&mut p, 1, nap.as_millis().max(1) as libc::c_int) };
        } else {
            std::thread::sleep(nap);
        }
    }
}

/// Read what is in the pipe now. `Some(true)`: empty for the moment,
/// `Some(false)`: closed, `None`: more than [`MAX_OUTPUT`].
fn read_ready(pipe: &mut std::process::ChildStdout, out: &mut Vec<u8>) -> Option<bool> {
    use std::io::{ErrorKind, Read};
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => return Some(false),
            Ok(n) if out.len() + n > MAX_OUTPUT => return None,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Some(true),
            Err(_) => return Some(false),
        }
    }
}

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(test)]
mod tests {
    use super::{run_capped, run_capped_bytes};
    use std::time::{Duration, Instant};

    #[test]
    fn a_background_process_does_not_hold_up_the_answer() {
        let started = Instant::now();
        let got = run_capped("sh", &["-c", "sleep 5 & printf ok"], 1);
        let took = started.elapsed();
        assert_eq!(got.as_deref(), Some("ok"));
        assert!(took < Duration::from_secs(3), "took {took:?}");
    }

    #[test]
    fn a_long_answer_comes_whole() {
        let got = run_capped_bytes("sh", &["-c", "yes x | head -c 300000"], 10);
        assert_eq!(got.as_ref().map(Vec::len), Some(300000));
    }

    #[test]
    fn a_program_that_hangs_ends_at_the_limit() {
        let started = Instant::now();
        let got = run_capped("sleep", &["5"], 1);
        let took = started.elapsed();
        assert_eq!(got, None);
        assert!(took < Duration::from_secs(3), "took {took:?}");
    }

    #[test]
    fn an_endless_answer_is_refused() {
        let started = Instant::now();
        let got = run_capped("sh", &["-c", "yes x"], 10);
        let took = started.elapsed();
        assert_eq!(got, None);
        assert!(took < Duration::from_secs(5), "took {took:?}");

        let started = Instant::now();
        let _got = run_capped("sh", &["-c", "yes x & exit 0"], 10);
        let took = started.elapsed();
        assert!(took < Duration::from_secs(3), "took {took:?}");
    }

    /// Every byte written before the end counts, also with the pipe held open.
    #[test]
    fn the_last_bytes_are_not_lost() {
        for _ in 0..30 {
            let got = run_capped_bytes("sh", &["-c", "sleep 2 & head -c 60000 /dev/zero"], 10);
            assert_eq!(got.map(|b| b.len()), Some(60000));
        }
    }
}
