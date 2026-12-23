use serde::{Deserialize, Serialize};

/// A single application entry in the config file.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct AppEntry {
    /// Human-readable name shown in the dock.
    pub name: String,
    /// Executable to launch (resolved via `$PATH`).
    pub command: String,
    /// Optional extra arguments passed to the executable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Optional launcher category (e.g. "System", "Git"). Apps without one are
    /// grouped under "Apps".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Prompt for a working directory on launch (overrides the catalog flag).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_cwd: Option<bool>,
    /// Fixed working directory; when set, launches there and skips the picker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Whether this is a CLI tool rather than a persistent TUI (overrides the
    /// catalog flag); shown with a `CLI` badge and launched via a shell wrapper
    /// so its `--help` output stays visible before dropping into a shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<bool>,
    /// When set, launching this entry first shows a confirmation dialog with
    /// this message (see `launchwarn.rs`) instead of launching immediately —
    /// e.g. a variant that skips a tool's own safety prompts. User config
    /// entries can set this directly, not just catalog variants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn: Option<String>,
}

/// Top-level configuration for tuiui.
///
/// All fields have sensible defaults; missing keys in the TOML file
/// fall back to [`Default::default`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// Whether dragging a window to a screen edge snaps it.
    pub snapping_enabled: bool,
    /// Distance in cells from the screen edge that triggers snapping.
    pub snap_threshold: i32,
    /// Whether windows draw drop shadows.
    pub window_shadows: bool,
    /// Tiling grid rows (1..=6).
    #[serde(default = "default_grid_rows")]
    pub grid_rows: u8,
    /// Tiling grid columns (1..=6).
    #[serde(default = "default_grid_cols")]
    pub grid_cols: u8,
    /// Cells of gutter between tiled windows.
    #[serde(default)]
    pub tile_gap: i32,
    /// Auto-arrange all windows into the grid.
    #[serde(default)]
    pub auto_tile: bool,
    /// Open new app windows maximized (filling the work area).
    #[serde(default)]
    pub launch_maximized: bool,
    /// Provisional desktop size ("COLSxROWS") the daemon uses until a client
    /// attaches and reports its real terminal size. Cols 40..=1000, rows
    /// 10..=500; anything else logs and falls back to 160x45. Read it via
    /// [`Config::headless_size`].
    #[serde(default = "default_headless_size")]
    pub headless_size: String,
    /// Active color theme name (one of the preset names in `theme::PRESETS`).
    #[serde(default = "default_theme")]
    pub theme: String,
    /// Root directory the working-directory picker opens at (default `~`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_project_dir: Option<String>,
    /// Recently chosen working directories (most-recent first, capped).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_dirs: Vec<String>,
    /// Show hidden (dot) directories in the picker by default.
    #[serde(default)]
    pub show_hidden_dirs: bool,
    /// Ordered list of apps auto-started at launch (and shown in the dock).
    pub apps: Vec<AppEntry>,
    /// Apps offered in the launcher menu / spotlight. Falls back to `apps`
    /// (via [`Config::launcher_apps`]) when left empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launcher: Vec<AppEntry>,
    /// File-role → handler map for opening files (see `openwith`).
    #[serde(default)]
    pub default_apps: std::collections::BTreeMap<String, String>,
    /// Persisted default file-manager view (`"icon"` or `"list"`); wired fully in
    /// a later stage — stored here so the config round-trips.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filemanager_view: Option<String>,
    /// Whether desktop icons are shown on the wallpaper.
    #[serde(default = "default_true")]
    pub desktop_enabled: bool,
    /// PageUp/PageDown (and Home/End while scrolled back) page through an
    /// inline app's history instead of reaching the app. Alt-screen apps
    /// (vim, less) always get the keys; Shift+PageUp/PageDown always scroll.
    #[serde(default = "default_true")]
    pub page_keys_scroll: bool,
    /// Pinned desktop shortcuts (reuses AppEntry); shown alongside ~/Desktop files.
    /// Seeded with Files + Store for existing configs that predate this field.
    #[serde(default = "default_desktop_pins", skip_serializing_if = "Vec::is_empty")]
    pub desktop_pins: Vec<AppEntry>,
    /// Saved grid positions: key (abs path or pin command) → (col, row).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub desktop_positions: std::collections::BTreeMap<String, (u16, u16)>,
    /// Agent CLI for the ✦ assistant panel (default: `opencode`). The Assistant
    /// settings switch flips this between the two supported agents (`opencode`
    /// and `hermes`); a hand-edited value may name any binary or wrapper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_command: Option<String>,
    /// Optional hook: argv that prints the places apps can open in, as a JSON
    /// array (e.g. `["taos","term","places","--json"]`). Off while unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub places_command: Option<Vec<String>>,
    /// Optional hook: argv template that runs a command in a place, e.g.
    /// `["taos","term","open","--place","{place}","--"]`. `{place}` is replaced
    /// in any element; the app's command and args are appended. No shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_launch: Option<Vec<String>>,
    /// Extra arguments passed to the assistant CLI.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assistant_args: Vec<String>,
    /// How the ✦ assistant opens: "panel" (right-docked) or "window" (floating).
    #[serde(default = "default_assistant_mode")]
    pub assistant_mode: String,
    /// Git branch the in-app updater tracks ("main" = stable prebuilt releases;
    /// any other = build that branch from source, e.g. a "dev" test channel).
    #[serde(default = "default_update_branch")]
    pub update_branch: String,
    /// Per-app dock badge colors: keyword (matched case-insensitively as a
    /// substring of the app name/command) → color (named or `#rrggbb`).
    #[serde(default = "default_dock_badges", skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub dock_badges: std::collections::BTreeMap<String, String>,
    /// Let every app window's label follow the app's own terminal title
    /// (OSC 0/2), not just Claude Code windows (which always do). Off by
    /// default: most shells retitle on every prompt. A window the user renamed
    /// keeps its name either way.
    #[serde(default)]
    pub follow_app_titles: bool,
    /// Seconds between two saved seats when `tuiui start` or `tuiui seat start
    /// --all` brings them up, so several heavy programs do not start at once.
    #[serde(default = "default_seat_stagger_secs")]
    pub seat_stagger_secs: u64,
}

impl Config {
    /// The apps the launcher should offer: the explicit `launcher` list, or the
    /// autostart `apps` when no launcher list is configured.
    pub fn launcher_apps(&self) -> Vec<AppEntry> {
        if self.launcher.is_empty() {
            self.apps.clone()
        } else {
            self.launcher.clone()
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            snapping_enabled: true,
            snap_threshold: 3,
            window_shadows: true,
            grid_rows: 2,
            grid_cols: 2,
            tile_gap: 0,
            auto_tile: false,
            launch_maximized: false,
            headless_size: default_headless_size(),
            theme: "midnight".into(),
            default_project_dir: None,
            recent_dirs: Vec::new(),
            show_hidden_dirs: false,
            // No apps auto-start by default — launch from the menu/desktop instead.
            apps: vec![],
            launcher: vec![],
            default_apps: crate::openwith::default_handlers(),
            filemanager_view: None,
            desktop_enabled: true,
            page_keys_scroll: true,
            desktop_pins: default_desktop_pins(),
            desktop_positions: std::collections::BTreeMap::new(),
            assistant_command: None,
            places_command: None,
            remote_launch: None,
            assistant_args: Vec::new(),
            assistant_mode: default_assistant_mode(),
            update_branch: default_update_branch(),
            dock_badges: default_dock_badges(),
            follow_app_titles: false,
            seat_stagger_secs: default_seat_stagger_secs(),
        }
    }
}

fn default_true() -> bool { true }

/// Default desktop shortcuts, also used by serde to seed configs that predate the
/// `desktop_pins` field (so existing users still get Files + Store on the desktop).
fn default_desktop_pins() -> Vec<AppEntry> {
    vec![
        AppEntry { name: "Files".into(), command: "@files".into(), args: vec![], category: None, requires_cwd: None, cwd: None, cli: None, warn: None },
        AppEntry { name: "Store".into(), command: "@store".into(), args: vec![], category: None, requires_cwd: None, cwd: None, cli: None, warn: None },
    ]
}


fn default_dock_badges() -> std::collections::BTreeMap<String, String> {
    [("claude", "orange"), ("kilo", "yellow")]
        .iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn default_headless_size() -> String { "160x45".into() }

/// Built-in headless desktop size, used when `headless_size` is invalid.
pub const DEFAULT_HEADLESS_SIZE: (i32, i32) = (160, 45);

/// Parse a strict "COLSxROWS" string; `None` unless both numbers are plain
/// digits and within the headless bounds (cols 40..=1000, rows 10..=500).
pub fn parse_size(s: &str) -> Option<(i32, i32)> {
    let (c, r) = s.split_once('x')?;
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(c) || !digits(r) {
        return None;
    }
    let (c, r): (i32, i32) = (c.parse().ok()?, r.parse().ok()?);
    ((40..=1000).contains(&c) && (10..=500).contains(&r)).then_some((c, r))
}

fn default_theme() -> String { "midnight".into() }
fn default_assistant_mode() -> String { "panel".into() }
fn default_update_branch() -> String { "main".into() }

/// Branches the Updates-section switcher cycles through.
pub const UPDATE_BRANCHES: &[&str] = &["main", "dev"];

fn default_seat_stagger_secs() -> u64 { 20 }
fn default_grid_rows() -> u8 { 2 }
fn default_grid_cols() -> u8 { 2 }

/// Resolve the config file path from `$XDG_CONFIG_HOME` (if set) else
/// `<home>/.config`, on every platform.
///
/// Note: we deliberately do **not** use `dirs::config_dir()` — on macOS that
/// returns `~/Library/Application Support`, but tuiui standardises on the
/// XDG-style `~/.config/tuiui/config.toml` across all platforms.
fn config_file_path(
    xdg_config_home: Option<std::ffi::OsString>,
    home: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    let base = xdg_config_home
        .map(std::path::PathBuf::from)
        .or_else(|| home.map(|h| h.join(".config")))?;
    Some(base.join("tuiui").join("config.toml"))
}

impl Config {
    /// The provisional headless desktop size as (cols, rows). An invalid
    /// `headless_size` is logged and replaced by 160x45.
    pub fn headless_size(&self) -> (i32, i32) {
        parse_size(&self.headless_size).unwrap_or_else(|| {
            crate::dbg_log(&format!(
                "config: invalid headless_size {:?} (want COLSxROWS, cols 40-1000, rows 10-500); using 160x45",
                self.headless_size
            ));
            DEFAULT_HEADLESS_SIZE
        })
    }

    /// Where the config file is, whether or not it exists: `None` only without
    /// a home directory.
    pub fn path() -> Option<std::path::PathBuf> {
        // The unit tests run in one process, with the environment of whoever
        // runs them: they must not write into that person's settings.
        #[cfg(test)]
        return Some(unit_test_dir().join("config.toml"));
        #[cfg(not(test))]
        config_file_path(std::env::var_os("XDG_CONFIG_HOME"), dirs::home_dir())
    }

    /// Parse a `Config` from a TOML string.
    pub fn from_toml_str(s: &str) -> Result<Config, toml::de::Error> { toml::from_str(s) }

    /// Load from `$XDG_CONFIG_HOME/tuiui/config.toml` (or `~/.config/tuiui/config.toml`),
    /// falling back to defaults on any error.
    pub fn load() -> Config {
        if let Some(p) = Config::path() {
            if let Ok(text) = std::fs::read_to_string(&p) {
                if let Ok(cfg) = Config::from_toml_str(&text) { return cfg; }
            }
        }
        Config::default()
    }

    /// Write the config back to `$XDG_CONFIG_HOME/tuiui/config.toml` (or
    /// `~/.config/tuiui/config.toml`), creating the directory if needed.
    ///
    /// Note: this serialises the live config, so any hand-written comments in the
    /// file are not preserved.
    pub fn save(&self) -> std::io::Result<()> {
        let path = Config::path()
            .ok_or_else(|| std::io::Error::other("no config directory"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let toml = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(path, toml)
    }
}

/// The settings folder of the unit tests: made by this run, for this user only.
#[cfg(test)]
fn unit_test_dir() -> &'static std::path::Path {
    use std::os::unix::fs::DirBuilderExt;
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("tuiui-unit-{}-{now}", std::process::id()));
        // An error if anything is there already.
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        dir
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn config_path_prefers_xdg_config_home() {
        let p = config_file_path(Some("/x/cfg".into()), Some(PathBuf::from("/home/u")));
        assert_eq!(p.unwrap(), PathBuf::from("/x/cfg/tuiui/config.toml"));
    }

    #[test]
    fn config_path_falls_back_to_dotconfig_on_all_platforms() {
        let p = config_file_path(None, Some(PathBuf::from("/home/u")));
        assert_eq!(p.unwrap(), PathBuf::from("/home/u/.config/tuiui/config.toml"));
    }
}
