use crate::apphost::proto::InputOutcome;
use crate::apphost::wake::Wakers;
use crate::apphost::AppHost;
use crate::buffer::CellBuffer;
use crate::kittygfx::Placement;
use crate::ptyhost::AppInstance;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

/// Opaque handle to a hosted application. Stable for the app's lifetime; the
/// frontend stores it in `WinContent::App` and uses it for every host call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AppId(pub u64);

/// How long `respawn` waits for the killed old child to exit before moving on.
const REAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// How many exited apps' codes [`LocalAppHost`] remembers after removing them.
/// The server reaps an app on the FIRST connection that notices it, so every
/// other connection sends `Gone` for an id that is already gone from `list()`;
/// they read the code from this memory. Bounded so a flood of exits cannot grow
/// it without limit; `AppId`s never repeat within one apphost's lifetime, so a
/// dropped entry only affects an app that exited long before a late connection.
const EXIT_MEMORY_CAP: usize = 256;
/// How many exited apps `ps` keeps and how long, in seconds. Enough for a
/// script to look right after a launch, small enough that a busy desktop
/// cannot grow it without bound.
const RECENT_CAP: usize = 128;
const RECENT_AGE_SECS: u64 = 300;

/// An app that exited and was reaped, kept so `ps` can still show it (dead).
/// Only the fields `ps` displays; the live maps are untouched.
#[derive(Debug, Clone)]
struct RecentApp {
    entry: crate::apphost::proto::AppListEntry,
    exited: std::time::Instant,
}

/// Owns the live [`AppInstance`] map plus an opaque per-app metadata blob.
///
/// The metadata is never interpreted here — it is window state the frontend
/// stashes so a future restarted frontend can rebuild its windows (Phase 3).
pub struct LocalAppHost {
    apps: HashMap<AppId, AppInstance>,
    meta: HashMap<AppId, Vec<u8>>,
    /// Original `cmd` + `args` for each hosted app, so the activity monitor
    /// (`tuiui ps`, the in-app panel) can display what was actually launched
    /// even after the `AppInstance`'s internal state changes.
    cmds: HashMap<AppId, (String, Vec<String>)>,
    /// Working directory each app was spawned in (requested, else $HOME).
    cwds: HashMap<AppId, String>,
    /// Exit codes of apps that exited by themselves, kept after they are
    /// removed so a connection that reaps the app second still reports the
    /// code (see [`EXIT_MEMORY_CAP`]). Deliberate stops (`kill`) store nothing.
    /// Insertion order is the exit order; the front is the earliest exit.
    exits: VecDeque<(AppId, u32)>,
    /// How many times each app's child was replaced in place (`respawn`), so
    /// the server can broadcast a `Respawned` to every connection and each
    /// connection can tell whether it has seen the latest run (tsk-cwqmjh
    /// item 1). Monotonic per app, like the bell / clipboard counters; reset
    /// only when the app's entry is dropped. A `respawn` keeps the `AppId`, so
    /// this is how the daemon learns the run behind a window changed.
    respawns: HashMap<AppId, u64>,
    /// Apps whose dropped input is in the log already (once per app).
    full_logged: HashSet<AppId>,
    next: u64,
    /// The connection threads that wait for a change to any app.
    wakers: Wakers,
    /// How long a connection thread waits at most before it looks at the apps
    /// without having been woken. Only a safety net; tests make it very long.
    pub(crate) look_anyway: std::time::Duration,
    /// How long a connection thread waits for the apps to finish writing.
    pub(crate) settle: super::server::Settle,
    /// How often a connection thread looked at the apps.
    #[cfg(test)]
    pub(crate) looks: u64,
    /// Apps that exited and were reaped, kept for a while so `ps` still shows
    /// them (with `alive: false` and their stored window metadata) instead of
    /// vanishing the moment the child dies. Bounded by count and by age: a
    /// long-running desktop cannot grow it. This is a separate list from
    /// `apps`, so the live set and every "is it still hosted" check is
    /// unchanged; only the `ListApps` reply appends these.
    recent: VecDeque<RecentApp>,
}

impl LocalAppHost {
    pub fn new() -> Self {
        LocalAppHost { apps: HashMap::new(), meta: HashMap::new(), cmds: HashMap::new(), cwds: HashMap::new(), exits: VecDeque::new(), respawns: HashMap::new(), full_logged: HashSet::new(), next: 1, wakers: Wakers::default(), look_anyway: std::time::Duration::from_secs(1), settle: super::server::SETTLE, recent: VecDeque::new(), #[cfg(test)] looks: 0 }
    }

    /// Remember an exited app's code so a connection that reaps it second still
    /// reports it (see [`EXIT_MEMORY_CAP`]). Bounded: once full, the EARLIEST
    /// exit is dropped to make room (tsk-cednkh round-2 item 8: evict by exit
    /// order, not by AppId, which is spawn order). Only ever called for apps
    /// that exited by themselves, never for deliberate stops.
    fn remember_exit(&mut self, id: AppId, code: u32) {
        if self.exits.len() >= EXIT_MEMORY_CAP {
            self.exits.pop_front();
        }
        self.exits.push_back((id, code));
    }

    /// The exit code of an app that exited by itself and was removed, if still
    /// remembered. `None` while the app is still hosted, for a deliberate stop,
    /// or once the entry has been dropped from the bounded memory.
    pub fn remembered_exit(&self, id: AppId) -> Option<u32> {
        self.exits.iter().find(|(k, _)| *k == id).map(|(_, c)| *c)
    }

    /// The original `cmd` + `args` used to spawn the app, if known.
    pub fn launch_cmd(&self, id: AppId) -> Option<(&str, &[String])> {
        self.cmds.get(&id).map(|(c, a)| (c.as_str(), a.as_slice()))
    }

    /// Queue input for `id` and say what became of it. Never blocks.
    pub fn try_input(&mut self, id: AppId, bytes: &[u8]) -> InputOutcome {
        let Some(app) = self.apps.get_mut(&id) else { return InputOutcome::Gone };
        if !app.is_alive() {
            return InputOutcome::Gone;
        }
        if app.write_input(bytes) {
            return InputOutcome::Queued;
        }
        if self.full_logged.insert(id) {
            crate::dbg_log(&format!("apphost: app {} is not reading its input; dropping new input for it (logged once)", id.0));
        }
        InputOutcome::Full
    }

    /// The working directory the app was spawned in, if known.
    pub fn cwd(&self, id: AppId) -> Option<&str> {
        self.cwds.get(&id).map(String::as_str)
    }

    /// Whoever waits for changes registers here.
    pub fn wakers(&self) -> &Wakers {
        &self.wakers
    }

    /// See [`AppInstance::change_stamp`].
    pub fn change_stamp(&self, id: AppId) -> Option<u64> {
        self.apps.get(&id).map(|a| a.change_stamp())
    }

    /// The app's terminal size.
    pub fn dims(&self, id: AppId) -> Option<(i32, i32)> {
        self.apps.get(&id).map(|a| a.dims()).map(|(cols, rows)| (cols as i32, rows as i32))
    }

    #[cfg(test)]
    pub(crate) fn copies(&self, id: AppId) -> u64 {
        self.apps.get(&id).map(|a| a.copies()).unwrap_or(0)
    }

    /// Total bell rings since spawn (monotonic; for per-frontend bookkeeping).
    pub fn bell_total(&self, id: AppId) -> u64 {
        self.apps.get(&id).map(|a| a.bell_total()).unwrap_or(0)
    }

    /// How many times the app's child was replaced in place (`respawn`), since
    /// the app was spawned (monotonic; for per-frontend bookkeeping, tsk-cwqmjh
    /// item 1). The server broadcasts a `Respawned` when this rises; 0 for an
    /// app that never respawned or is unknown.
    pub fn respawn_total(&self, id: AppId) -> u64 {
        self.respawns.get(&id).copied().unwrap_or(0)
    }

    /// Latest OSC-52 store + its sequence number (monotonic, never drained).
    pub fn clipboard_latest(&self, id: AppId) -> (u64, Option<String>) {
        self.apps.get(&id).map(|a| a.clipboard_latest()).unwrap_or((0, None))
    }

    /// Whether any hosted app's child is still running (tsk-b7wpsh). The
    /// appserver's `ReplaceIfIdle` handler calls this under the one host lock,
    /// so an app launched at that exact moment is never closed: a `Spawn` that
    /// lands before the check makes this true (the replace is refused); a
    /// `Spawn` after the appserver exited reaches the replacement appserver.
    pub fn any_alive(&mut self) -> bool {
        self.apps.values_mut().any(|a| a.is_alive())
    }

    /// The app's emulator cursor, if visible.
    pub fn cursor(&self, id: AppId) -> Option<(u16, u16)> {
        self.apps.get(&id).and_then(|a| a.cursor())
    }

    /// The `AppListEntry` ps shows for an app, built from the live maps (or the
    /// retained snapshot with `alive: false`). Shared by the `ListApps` reply
    /// and by the snapshot taken when an app is reaped, so the two cannot
    /// drift apart.
    fn entry_for(&self, id: AppId, alive: bool) -> Option<crate::apphost::proto::AppListEntry> {
        let (cmd, args) = self.launch_cmd(id)?;
        let (cols, rows) = self.dims(id).unwrap_or((0, 0));
        let age_secs = self.spawn_time(id).map(|t| t.elapsed().as_secs()).unwrap_or(0);
        Some(crate::apphost::proto::AppListEntry {
            app: id.0,
            cmd: cmd.to_string(),
            args: args.to_vec(),
            pid: self.pid(id),
            cols,
            rows,
            age_secs,
            alive,
            meta: self.meta(id).unwrap_or_default(),
            title: self.title(id),
            cwd: self.cwd(id).map(str::to_string),
        })
    }

    /// Remember an app that exited, so `ps` can still show it (dead) for a
    /// while. Drops the oldest past the cap/age first. Called before the live
    /// maps are cleared, with the app's last metadata still intact.
    fn remember_recent(&mut self, id: AppId) {
        let Some(entry) = self.entry_for(id, false) else { return };
        // Replace a stale snapshot of the same app (reaped twice) instead of
        // growing the list.
        self.recent.retain(|r| r.entry.app != id.0);
        self.recent.push_back(RecentApp { entry, exited: std::time::Instant::now() });
        self.prune_recent();
    }

    fn prune_recent(&mut self) {
        while let Some(front) = self.recent.front() {
            let expired = front.exited.elapsed().as_secs() > RECENT_AGE_SECS;
            let too_many = self.recent.len() > RECENT_CAP;
            if expired || too_many {
                self.recent.pop_front();
            } else {
                break;
            }
        }
    }

    /// The retained (exited) apps for the `ListApps` reply, oldest first, each
    /// marked `alive: false`. The live set is separate; the reply merges the
    /// two and skips any app that is live again.
    pub fn recent_entries(&self) -> Vec<crate::apphost::proto::AppListEntry> {
        // An idle desktop removes nothing, so the age counts here too.
        self.recent.iter().filter(|r| r.exited.elapsed().as_secs() <= RECENT_AGE_SECS).map(|r| r.entry.clone()).collect()
    }
}

impl Default for LocalAppHost {
    fn default() -> Self {
        Self::new()
    }
}

impl AppHost for LocalAppHost {
    fn spawn(
        &mut self,
        cmd: &str,
        args: &[String],
        cwd: Option<&Path>,
        cols: i32,
        rows: i32,
    ) -> std::io::Result<AppId> {
        // AppInstance::spawn signature: (cmd, args, cols, rows, cwd)
        let app = AppInstance::spawn_waking(cmd, args, cols, rows, cwd, self.wakers.clone())?;
        let id = AppId(self.next);
        self.next += 1;
        self.apps.insert(id, app);
        self.cmds.insert(id, (cmd.to_string(), args.to_vec()));
        // Mirror AppInstance::spawn: no cwd means the user's home.
        let eff = cwd.map(Path::to_path_buf).or_else(dirs::home_dir);
        if let Some(d) = eff {
            self.cwds.insert(id, d.to_string_lossy().into_owned());
        }
        Ok(id)
    }

    fn respawn(
        &mut self,
        id: AppId,
        cmd: Option<&str>,
        args: Option<&[String]>,
        cwd: Option<&Path>,
    ) -> std::io::Result<Option<u32>> {
        // Every step below runs under the caller's host lock (the server locks
        // the whole `LocalAppHost` per request), so no other connection can
        // observe the slot half-swapped or ever see `is_alive == false`.
        let (cols, rows) = match self.apps.get(&id) {
            Some(app) => app.dims(),
            None => return Err(std::io::Error::other(format!("no app {}", id.0))),
        };
        // None means "reuse the previous launch value".
        let (prev_cmd, prev_args) = self.cmds.get(&id).cloned().unwrap_or_default();
        let cmd = cmd.map(str::to_string).unwrap_or(prev_cmd);
        let args = args.map(<[String]>::to_vec).unwrap_or(prev_args);
        let cwd = cwd.map(Path::to_path_buf).or_else(|| self.cwds.get(&id).map(std::path::PathBuf::from));
        // Spawn the new child FIRST, at the app's current size. A failure
        // returns here with the old child and all bookkeeping untouched.
        let new_app = AppInstance::spawn_waking(&cmd, &args, cols as i32, rows as i32, cwd.as_deref(), self.wakers.clone())?;
        let pid = new_app.process_id();
        // Swap the new PTY and a fresh emulator into the SAME slot in one
        // map operation, then retire the old child. The window meta is not
        // touched, so the daemon's window survives.
        let old = self.apps.insert(id, new_app);
        self.cmds.insert(id, (cmd, args));
        // Note the run change so the server broadcasts a `Respawned` to every
        // connection and each frontend can end its pending `--answer` rules
        // (tsk-cwqmjh item 1). Monotonic per app, like the bell / clipboard
        // counters; only bumped on a SUCCESSFUL swap (this runs after the new
        // child spawned, so a failed respawn never bumps it).
        *self.respawns.entry(id).or_insert(0) += 1;
        let eff = cwd.or_else(dirs::home_dir);
        if let Some(d) = eff {
            self.cwds.insert(id, d.to_string_lossy().into_owned());
        }
        if let Some(mut old) = old {
            old.kill();
            // Reap, but never spin forever under the lock on a child that
            // ignores the kill: give up after REAP_TIMEOUT (the slot is
            // already swapped, so nothing depends on the old child exiting).
            let deadline = std::time::Instant::now() + REAP_TIMEOUT;
            while old.is_alive() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if old.is_alive() {
                crate::dbg_log(&format!("apphost: respawn app {}: old child did not exit within {REAP_TIMEOUT:?}", id.0));
            }
        }
        crate::dbg_log(&format!("apphost: respawn app {} -> pid {pid:?}", id.0));
        Ok(pid)
    }

    fn input(&mut self, id: AppId, bytes: &[u8]) {
        self.try_input(id, bytes);
    }

    fn resize(&mut self, id: AppId, cols: i32, rows: i32) {
        if let Some(app) = self.apps.get_mut(&id) {
            app.resize(cols, rows);
        }
    }

    fn scroll(&mut self, id: AppId, lines: i32) {
        if let Some(app) = self.apps.get_mut(&id) {
            app.scroll(lines);
        }
    }

    fn kill(&mut self, id: AppId) {
        if let Some(app) = self.apps.get_mut(&id) {
            app.kill();
        }
    }

    fn is_alive(&mut self, id: AppId) -> bool {
        self.apps.get_mut(&id).map(|a| a.is_alive()).unwrap_or(false)
    }

    fn take_exit_code(&mut self, id: AppId) -> Option<u32> {
        // Live app first (its reap point captured the code), then the bounded
        // memory left behind by `remove` (the app this connection did not reap).
        // Drains: a second read returns `None`.
        if let Some(code) = self.apps.get_mut(&id).and_then(|a| a.take_exit_code()) {
            return Some(code);
        }
        let pos = self.exits.iter().position(|(k, _)| *k == id)?;
        self.exits.remove(pos).map(|(_, code)| code)
    }

    fn take_bells(&mut self, id: AppId) -> u32 {
        self.apps.get(&id).map(|a| a.take_bells()).unwrap_or(0)
    }

    fn take_clipboard(&mut self, id: AppId) -> Option<String> {
        self.apps.get(&id).and_then(|a| a.take_clipboard())
    }

    fn snapshot(&self, id: AppId) -> Option<CellBuffer> {
        self.apps.get(&id).map(|a| a.snapshot())
    }

    fn placements(&self, id: AppId) -> Vec<Placement> {
        // Placements sit at live-screen coords: hide them (not delete them)
        // while the view is scrolled back into history.
        self.apps
            .get(&id)
            .filter(|a| a.scroll_state().0 == 0)
            .map(|a| a.graphics().placements.clone())
            .unwrap_or_default()
    }

    fn image_png(&self, id: AppId, image_id: u32) -> Option<Vec<u8>> {
        self.apps.get(&id).and_then(|a| a.graphics().png(image_id).map(|b| b.to_vec()))
    }

    fn list(&self) -> Vec<AppId> {
        self.apps.keys().copied().collect()
    }

    fn set_meta(&mut self, id: AppId, meta: Vec<u8>) {
        // The name of an app that ended at once may arrive after its end.
        if !self.apps.contains_key(&id) {
            if let Some(r) = self.recent.iter_mut().find(|r| r.entry.app == id.0) {
                r.entry.meta = meta.clone();
            }
        }
        self.meta.insert(id, meta);
    }

    fn meta(&self, id: AppId) -> Option<Vec<u8>> {
        self.meta.get(&id).cloned()
    }

    fn remove(&mut self, id: AppId) {
        // Remember it for `ps` BEFORE dropping the live maps and metadata: the
        // snapshot keeps the window metadata (group / launch name) so `ps`
        // still names an app that exited at once. Bounded by count and age.
        self.remember_recent(id);
        // Capture the exit code BEFORE dropping the instance: the app may have
        // exited by itself (the code is remembered so a connection that reaps
        // it second still reports it). A deliberate stop captured nothing, so
        // nothing is remembered and a later `Gone` reports `None`.
        if let Some(app) = self.apps.get(&id) {
            if let Some(code) = app.exit_code() {
                self.remember_exit(id, code);
            }
        }
        self.apps.remove(&id);
        self.full_logged.remove(&id);
        self.meta.remove(&id);
        self.cmds.remove(&id);
        self.cwds.remove(&id);
        self.respawns.remove(&id);
        // Every other connection still has to tell its frontend.
        self.wakers.wake_all();
    }

    fn pid(&self, id: AppId) -> Option<u32> {
        self.apps.get(&id).and_then(|a| a.process_id())
    }

    fn spawn_time(&self, id: AppId) -> Option<std::time::Instant> {
        self.apps.get(&id).map(|a| a.spawned_at())
    }

    fn launch_cmd(&self, id: AppId) -> Option<(String, Vec<String>)> {
        self.launch_cmd(id).map(|(c, a)| (c.to_string(), a.to_vec()))
    }

    fn cursor(&self, id: AppId) -> Option<(u16, u16)> {
        self.apps.get(&id).and_then(|a| a.cursor())
    }

    fn read_text(&self, id: AppId, from: u32, count: u32) -> Option<(Vec<String>, u32)> {
        self.apps.get(&id).map(|a| a.read_text(from, count))
    }

    fn bracketed_paste(&self, id: AppId) -> bool {
        self.apps.get(&id).map(|a| a.bracketed_paste()).unwrap_or(false)
    }

    fn scroll_offset(&self, id: AppId) -> u32 {
        self.apps.get(&id).map(|a| a.scroll_state().0.min(u32::MAX as usize) as u32).unwrap_or(0)
    }
    fn mouse_mode(&self, id: AppId) -> crate::mouse::AppMouse {
        self.apps.get(&id).map(|a| a.mouse_mode()).unwrap_or_default()
    }

    fn title(&self, id: AppId) -> Option<String> {
        self.apps.get(&id).and_then(|a| a.title())
    }

    fn inject_test_image(&self, id: AppId, png: &[u8]) {
        if let Some(app) = self.apps.get(&id) {
            app.inject_test_image(1, png, Placement { image_id: 1, col: 0, row: 0, cols: 2, rows: 1 });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apphost::AppHost;

    #[test]
    fn spawn_then_list_then_remove() {
        let mut host = LocalAppHost::new();
        let id = host
            .spawn("true", &[], None, 80, 24)
            .expect("spawn true");
        assert_eq!(host.list(), vec![id]);
        host.remove(id);
        assert!(host.list().is_empty());
    }

    #[test]
    fn ids_are_unique_and_increasing() {
        let mut host = LocalAppHost::new();
        let a = host.spawn("true", &[], None, 80, 24).unwrap();
        let b = host.spawn("true", &[], None, 80, 24).unwrap();
        assert_ne!(a, b);
    }

    // Placements sit at live-screen coords, so they are hidden (not deleted)
    // while the view is scrolled back, and come back at the bottom.
    #[test]
    fn placements_hidden_while_scrolled_back() {
        let mut host = LocalAppHost::new();
        let id = host.spawn("sh", &["-c".into(), "seq 1 40; exec cat".into()], None, 20, 5).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while host.read_text(id, 0, 100).map(|(_, n)| n).unwrap_or(0) < 40 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        host.inject_test_image(id, b"png");
        assert_eq!(host.placements(id).len(), 1);
        host.scroll(id, 3);
        assert_eq!(host.scroll_offset(id), 3);
        assert!(host.placements(id).is_empty(), "hidden while scrolled back");
        host.scroll(id, -3);
        assert_eq!(host.scroll_offset(id), 0);
        assert_eq!(host.placements(id).len(), 1, "restored at the bottom");
        host.kill(id);
    }

    #[test]
    fn snapshot_unknown_is_none() {
        let host = LocalAppHost::new();
        assert!(host.snapshot(AppId(999)).is_none());
    }

    #[test]
    fn is_alive_tracks_child_exit() {
        let mut host = LocalAppHost::new();
        let id = host.spawn("true", &[], None, 80, 24).unwrap();
        let mut alive_after = true;
        for _ in 0..50 {
            if !host.is_alive(id) {
                alive_after = false;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!alive_after, "child `true` should be reaped as not-alive");
    }

    #[test]
    fn snapshot_after_spawn_has_requested_dimensions() {
        let mut host = LocalAppHost::new();
        let id = host.spawn("cat", &[], None, 80, 24).unwrap();
        let snap = host.snapshot(id).expect("snapshot");
        assert_eq!(snap.width(), 80);
        assert_eq!(snap.height(), 24);
        host.kill(id);
    }

    #[test]
    fn meta_round_trips() {
        let mut host = LocalAppHost::new();
        let id = host.spawn("true", &[], None, 80, 24).unwrap();
        assert!(host.meta(id).is_none());
        host.set_meta(id, vec![1, 2, 3]);
        assert_eq!(host.meta(id), Some(vec![1, 2, 3]));
        host.set_meta(id, vec![9]);
        assert_eq!(host.meta(id), Some(vec![9]));
    }

    #[test]
    fn remove_clears_meta() {
        let mut host = LocalAppHost::new();
        let id = host.spawn("true", &[], None, 80, 24).unwrap();
        host.set_meta(id, vec![1]);
        host.remove(id);
        assert!(host.meta(id).is_none());
    }

    // ---- respawn (tuiui restart) ----

    fn sh(script: &str) -> Vec<String> {
        vec!["-c".into(), script.into()]
    }

    /// Poll `read_text` until a line equal to `want` appears (3 s cap).
    fn wait_for_line(host: &LocalAppHost, id: AppId, want: &str) -> Vec<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let (lines, _) = host.read_text(id, 0, 50).unwrap_or_default();
            if lines.iter().any(|l| l.trim_end() == want) {
                return lines;
            }
            assert!(std::time::Instant::now() < deadline, "never saw {want:?}; screen: {lines:?}");
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }

    fn pid_exists(pid: u32) -> bool {
        // SAFETY: signal 0 only probes for existence.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    /// (b) Same AppId, new pid, old pid gone and reaped, new emulator shows
    /// only the new output, and the app is NEVER observed dead by another
    /// thread sampling `is_alive` in a tight loop while the respawn runs.
    #[test]
    fn respawn_swaps_in_place_and_never_looks_dead() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::sync::{Arc, Mutex};
        let mut host = LocalAppHost::new();
        let id = host.spawn("sh", &sh("echo one; sleep 30"), None, 80, 24).unwrap();
        let old_pid = host.pid(id).unwrap();
        wait_for_line(&host, id, "one");
        let host = Arc::new(Mutex::new(host));

        let stop = Arc::new(AtomicBool::new(false));
        let saw_dead = Arc::new(AtomicBool::new(false));
        let samples = Arc::new(AtomicU64::new(0));
        let sampler = {
            let (host, stop, saw_dead, samples) = (host.clone(), stop.clone(), saw_dead.clone(), samples.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if !host.lock().unwrap().is_alive(id) {
                        saw_dead.store(true, Ordering::Relaxed);
                    }
                    samples.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        // Let the sampler get going so samples straddle the respawn.
        while samples.load(Ordering::Relaxed) < 50 {
            std::thread::yield_now();
        }
        let new_pid = host
            .lock()
            .unwrap()
            .respawn(id, Some("sh"), Some(&sh("echo two; sleep 30")), None)
            .unwrap()
            .expect("pid");
        let at_swap = samples.load(Ordering::Relaxed);
        while samples.load(Ordering::Relaxed) < at_swap + 50 {
            std::thread::yield_now();
        }
        stop.store(true, Ordering::Relaxed);
        sampler.join().unwrap();
        assert!(!saw_dead.load(Ordering::Relaxed), "app looked dead during respawn");

        let mut host = host.lock().unwrap();
        assert_ne!(new_pid, old_pid);
        assert_eq!(host.pid(id), Some(new_pid));
        assert_eq!(host.list(), vec![id], "same AppId slot, no new app");
        assert!(!pid_exists(old_pid), "old child must be killed and reaped");
        assert!(pid_exists(new_pid));
        let lines = wait_for_line(&host, id, "two");
        assert!(!lines.iter().any(|l| l.trim_end() == "one"), "old output leaked: {lines:?}");
        host.kill(id);
    }

    /// (c) A failing spawn leaves the old child alive with the same pid.
    #[test]
    fn respawn_bad_command_keeps_old_child() {
        let mut host = LocalAppHost::new();
        let id = host.spawn("sh", &sh("sleep 30"), None, 80, 24).unwrap();
        let old_pid = host.pid(id).unwrap();
        let before = host.launch_cmd(id).map(|(c, a)| (c.to_string(), a.to_vec()));
        let err = host.respawn(id, Some("/nonexistent/cmd-xyz"), Some(&[]), None).unwrap_err();
        assert!(!err.to_string().contains("not supported"), "must be a real spawn error: {err}");
        assert!(host.is_alive(id));
        assert_eq!(host.pid(id), Some(old_pid));
        assert!(pid_exists(old_pid));
        let after = host.launch_cmd(id).map(|(c, a)| (c.to_string(), a.to_vec()));
        assert_eq!(before, after, "stored command must not change on failure");
        host.kill(id);
    }

    #[test]
    fn respawn_unknown_app_is_an_error() {
        let mut host = LocalAppHost::new();
        let err = host.respawn(AppId(99), None, None, None).unwrap_err();
        assert_eq!(err.to_string(), "no app 99");
    }

    /// (d) All None relaunches the previous command in the previous cwd, and
    /// keeps the app's current size.
    #[test]
    fn respawn_all_none_reuses_command_cwd_and_size() {
        let dir = std::env::temp_dir().join(format!("tuiui-respawn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let mut host = LocalAppHost::new();
        let id = host.spawn("sh", &sh("pwd; echo again; sleep 30"), Some(&dir), 80, 24).unwrap();
        host.resize(id, 100, 30);
        let old_pid = host.pid(id).unwrap();
        let new_pid = host.respawn(id, None, None, None).unwrap().unwrap();
        assert_ne!(new_pid, old_pid);
        assert_eq!(host.dims(id), Some((100, 30)));
        assert_eq!(host.cwd(id), Some(dir.to_str().unwrap()));
        let lines = wait_for_line(&host, id, "again");
        assert!(lines.iter().any(|l| l.trim_end() == dir.to_str().unwrap()), "cwd not reused: {lines:?}");
        // An explicit new cwd + command updates what ps reports.
        let other = std::env::temp_dir().canonicalize().unwrap();
        host.respawn(id, Some("sh"), Some(&sh("pwd; sleep 30")), Some(&other)).unwrap();
        assert_eq!(host.cwd(id), Some(other.to_str().unwrap()));
        let (c, a) = host.launch_cmd(id).unwrap();
        assert_eq!((c, a), ("sh", &sh("pwd; sleep 30")[..]));
        host.kill(id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// tsk-cednkh: an app that exits by itself has its code captured at the reap
    /// point and remembered after removal, so a connection that reaps it second
    /// still reports it. A deliberate stop reports nothing, and the code is
    /// drained once read.
    #[test]
    fn exit_code_captured_on_reap_and_remembered_after_remove() {
        let mut host = LocalAppHost::new();
        let sh = |c: &str| vec!["-c".to_string(), c.to_string()];
        // Self-exit with code 3: captured at the reap point, then remembered.
        let id = host.spawn("sh", &sh("exit 3"), None, 40, 10).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while host.is_alive(id) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!host.is_alive(id), "child must have exited");
        assert_eq!(host.take_exit_code(id), Some(3), "code 3 captured on self-exit");
        assert_eq!(host.take_exit_code(id), None, "the code is drained once read");
        // Removed with the code remembered: a second connection still reads it.
        let id2 = host.spawn("sh", &sh("exit 3"), None, 40, 10).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while host.is_alive(id2) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        host.remove(id2); // what the FIRST connection does in the TRAP
        assert_eq!(host.remembered_exit(id2), Some(3), "code survives removal for the second connection");
        assert_eq!(host.take_exit_code(id2), Some(3), "take_exit_code reads the remembered code");
        // A deliberate stop reports nothing, even after removal.
        let id3 = host.spawn("sh", &sh("sleep 30"), None, 40, 10).unwrap();
        host.kill(id3);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while host.is_alive(id3) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(host.take_exit_code(id3), None, "a killed app reports no code");
        host.remove(id3);
        assert_eq!(host.remembered_exit(id3), None, "a killed app leaves nothing behind");
    }

    #[test]
    fn a_name_that_comes_after_the_end_reaches_the_ended_app() {
        let mut host = LocalAppHost::new();
        let id = host.spawn("true", &[], None, 20, 5).expect("spawn");
        host.remove(id);
        host.set_meta(id, b"named".to_vec());
        let ended = host.recent_entries();
        assert_eq!(ended.iter().map(|e| (e.app, e.alive, e.meta.as_slice())).collect::<Vec<_>>(), [(id.0, false, b"named".as_slice())]);
        // Nothing else has to end before an old one goes.
        if let Some(old) = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(RECENT_AGE_SECS + 2)) {
            host.recent[0].exited = old;
            assert!(host.recent_entries().is_empty());
        }
    }

    /// tsk-cednkh round-2 item 8: the bounded exit memory evicts by EXIT order
    /// (insertion order), not by AppId. AppId is spawn order, not exit order: a
    /// long-running low-id app that exits LAST would otherwise have its code
    /// evicted while a later-spawned app that exited FIRST is kept.
    #[test]
    fn exit_memory_evicts_by_exit_order_not_app_id() {
        let mut host = LocalAppHost::new();
        // Exit order differs from spawn order: id 200 exits FIRST (the earliest
        // exit), then every other id 1..=CAP exits later. Fill to exactly the
        // cap (200 plus the CAP-1 other ids), so the memory holds
        // [200, 1, 2, ..., 199, 201, ..., CAP], id 200 is the FRONT (earliest
        // exit) even though it is not id 1.
        host.remember_exit(AppId(200), 3); // the earliest exit
        for id in 1..=(EXIT_MEMORY_CAP as u64) {
            if id != 200 {
                host.remember_exit(AppId(id), 3); // later exits
            }
        }
        assert_eq!(
            host.exits.len(),
            EXIT_MEMORY_CAP,
            "filled to the cap without overflowing"
        );
        // Overflow: one more exit. The EARLIEST exit (id 200, the front) must be
        // evicted; id 1 (a low id, but a later exit) must survive.
        host.remember_exit(AppId(300), 3);
        assert_eq!(host.exits.len(), EXIT_MEMORY_CAP, "still bounded after the overflow");
        assert_eq!(
            host.remembered_exit(AppId(200)),
            None,
            "the earliest exit is evicted, not the lowest id"
        );
        assert_eq!(
            host.remembered_exit(AppId(1)),
            Some(3),
            "a low id that exited later survives the eviction"
        );
        assert_eq!(host.remembered_exit(AppId(300)), Some(3), "the newest exit survives");
    }
}
