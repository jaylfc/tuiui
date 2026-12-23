//! The bundled app catalog — generated from the awesome-tuis list by
//! `scripts/gen_catalog.py` into `assets/catalog.json`.
//!
//! It powers two things: detecting which catalogued TUIs are already installed
//! on the user's `$PATH`, and (in the Store slice) browsing/installing apps.
//! There is no reliable way to tell whether an arbitrary executable is a TUI, so
//! detection is restricted to this curated set rather than scanning all of `$PATH`.

use crate::config::AppEntry;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// One catalogued terminal application.
#[derive(Clone, Debug, Deserialize)]
pub struct CatalogApp {
    /// Display name (from awesome-tuis).
    pub name: String,
    /// Best-effort executable name used for `$PATH` detection and launching.
    pub bin: String,
    /// Category (awesome-tuis section, e.g. "Dashboards", "Editors").
    pub category: String,
    /// One-line description.
    pub description: String,
    /// Project homepage / repository URL.
    pub homepage: String,
    /// Whether this is a CLI tool (prints output and exits, or needs
    /// subcommands) rather than a persistent full-screen TUI. Absent in the
    /// catalog JSON means `false` (TUI), so the existing entries don't churn.
    #[serde(default)]
    pub cli: bool,
    /// Alternate launch variants of this app (e.g. a "skip permissions" flavor
    /// of an AI coding agent), each surfaced as its own extra launcher entry
    /// when the app is installed. Empty for most apps.
    #[serde(default)]
    pub variants: Vec<Variant>,
}

/// An alternate way to launch a catalogued app: same binary, different
/// arguments, shown as a separate launcher entry named `"<app name> <suffix>"`.
#[derive(Clone, Debug, Deserialize)]
pub struct Variant {
    /// Appended to the app's name to label the variant entry (e.g. "⚠️").
    pub suffix: String,
    /// Extra arguments passed to the binary for this variant.
    #[serde(default)]
    pub args: Vec<String>,
    /// When set, launching this variant asks for confirmation first (see
    /// `AppEntry::warn` / `launchwarn.rs`) — e.g. a flag that skips safety
    /// prompts in the wrapped tool.
    #[serde(default)]
    pub warn: Option<String>,
}

const CATALOG_JSON: &str = include_str!("../assets/catalog.json");
const RECIPES_JSON: &str = include_str!("../assets/recipes.json");

/// A curated install recipe for a catalogued app (from `assets/recipes.json`).
#[derive(Clone, Debug, Deserialize)]
pub struct Recipe {
    /// The shell command that installs the app.
    pub install: String,
    /// Install method ("brew", "cargo", "go", …) — informational.
    #[serde(default)]
    pub method: String,
    /// Whether this recipe was verified against the app's docs.
    #[serde(default)]
    pub verified: bool,
    /// Operating systems the app runs on (e.g. `["macos","linux"]`). Empty means
    /// "any/unknown" — shown everywhere.
    #[serde(default)]
    pub os: Vec<String>,
    /// Whether launching this app should first prompt for a working directory
    /// (true for coding agents that operate on a project tree).
    #[serde(default)]
    pub requires_cwd: bool,
    /// A one-paragraph setup tip shown in the Store's detail pane (e.g. "add
    /// models/providers with `hermes model` first").
    #[serde(default)]
    pub tip: String,
}

/// The current operating system as a recipe `os` token ("macos", "linux", …).
pub fn current_os() -> &'static str {
    std::env::consts::OS
}

/// Whether an app is applicable to the current OS (true unless its recipe lists
/// operating systems that exclude this one).
pub fn runs_on_current_os(name: &str) -> bool {
    match recipe(name) {
        Some(r) if !r.os.is_empty() => r.os.iter().any(|o| o == current_os()),
        _ => true,
    }
}

/// The parsed catalog, loaded once on first use.
pub fn catalog() -> &'static [CatalogApp] {
    static CATALOG: OnceLock<Vec<CatalogApp>> = OnceLock::new();
    CATALOG.get_or_init(|| serde_json::from_str(CATALOG_JSON).unwrap_or_default())
}

/// Curated install recipes keyed by app name, loaded once.
pub fn recipes() -> &'static std::collections::HashMap<String, Recipe> {
    static RECIPES: OnceLock<std::collections::HashMap<String, Recipe>> = OnceLock::new();
    RECIPES.get_or_init(|| serde_json::from_str(RECIPES_JSON).unwrap_or_default())
}

/// The curated install recipe for `name`, if one exists.
pub fn recipe(name: &str) -> Option<&'static Recipe> {
    recipes().get(name)
}

/// Count of verified recipes (progress indicator).
pub fn verified_count() -> usize {
    recipes().values().filter(|r| r.verified).count()
}

/// Look up the category for a known app by its display name or binary.
pub fn category_for(name_or_bin: &str) -> Option<String> {
    catalog()
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(name_or_bin) || c.bin.eq_ignore_ascii_case(name_or_bin))
        .map(|c| c.category.clone())
}

/// Whether a known app wants a working-directory prompt on launch, by display
/// name or binary. `None` when the app isn't in the catalog (so callers can keep
/// an explicitly-configured flag instead of overriding it).
pub fn requires_cwd_for(name_or_bin: &str) -> Option<bool> {
    let c = catalog().iter().find(|c| {
        c.name.eq_ignore_ascii_case(name_or_bin) || c.bin.eq_ignore_ascii_case(name_or_bin)
    })?;
    Some(recipe(&c.name).map(|r| r.requires_cwd).unwrap_or(false))
}

/// Whether a known app is a CLI tool (not a persistent TUI), by display name or
/// binary. Apps not in the catalog default to `false` (unknown apps launch as-is).
pub fn is_cli(name_or_bin: &str) -> bool {
    catalog()
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(name_or_bin) || c.bin.eq_ignore_ascii_case(name_or_bin))
        .map(|c| c.cli)
        .unwrap_or(false)
}

/// What is installed here.
#[derive(Default)]
struct Installed {
    /// `$PATH` executable names, lowercased.
    bins: HashSet<String>,
    /// Apps of [`crate::installs`] whose program is proven to be theirs: the
    /// app's name and what starts it.
    proven: HashMap<&'static str, String>,
    /// Program names that start one of these apps, so no other app of the
    /// same program name.
    taken: HashSet<&'static str>,
}

impl Installed {
    fn scan() -> Installed {
        let mut found = Installed { bins: path_executables(), ..Default::default() };
        let dirs = crate::system::exec_search_dirs();
        for app in crate::installs::all() {
            let crate::installs::Found::Proven(path) = app.find() else { continue };
            let bin = app.programs[0].as_str();
            // The bare name where it starts the right program, as for all other
            // apps. Else the whole path: the program is in a folder of its own,
            // or behind another one of the same name.
            let command = if crate::installs::first_in(&dirs, bin).is_some_and(|first| first == path) {
                found.taken.insert(bin);
                bin.to_string()
            } else {
                path.to_string_lossy().into_owned()
            };
            found.proven.insert(&app.name, command);
        }
        found
    }

    /// The command that starts `app`, if it is installed.
    fn command(&self, app: &CatalogApp) -> Option<String> {
        if let Some(command) = self.proven.get(app.name.as_str()) {
            return Some(command.clone());
        }
        let there = self.bins.contains(&app.bin.to_lowercase()) || self.bins.contains(&app.name.to_lowercase());
        (there && !self.taken.contains(app.bin.as_str())).then(|| app.bin.clone())
    }
}

/// Cached scan. `None` until first use; replaced by [`refresh_installed`] after
/// an install so newly-added binaries are detected without restarting the daemon.
static INSTALLED: std::sync::RwLock<Option<Installed>> = std::sync::RwLock::new(None);

/// Ask the cached scan (scanning on first use).
fn with_installed<T>(ask: impl Fn(&Installed) -> T) -> T {
    if let Some(found) = INSTALLED.read().unwrap().as_ref() {
        return ask(found);
    }
    let found = Installed::scan();
    let answer = ask(&found);
    *INSTALLED.write().unwrap() = Some(found);
    answer
}

/// Re-scan `$PATH`, replacing the cache. Call after an install completes so the
/// store and launcher pick up the newly-installed binary.
pub fn refresh_installed() {
    let found = Installed::scan();
    *INSTALLED.write().unwrap() = Some(found);
}

/// Whether an executable `bin` is present on `$PATH` (or `~/.local/bin`).
pub fn is_installed(bin: &str) -> bool {
    with_installed(|i| i.bins.contains(&bin.to_lowercase()))
}

/// The command that starts `app`, or `None` if it is not installed. Told apart
/// from another app with the same program name where [`crate::installs`] can.
pub fn command_of(app: &CatalogApp) -> Option<String> {
    with_installed(|i| i.command(app))
}

/// Return catalog apps whose binary is present on the current `$PATH`, plus
/// one extra entry per declared [`Variant`] of each installed app (e.g. the
/// Claude Code "⚠️" skip-permissions flavor) — data-driven, no per-app
/// special-casing here.
pub fn detect_installed() -> Vec<AppEntry> {
    let mut entries = Vec::new();
    let installed = with_installed(|i| catalog().iter().filter_map(|c| Some((c, i.command(c)?))).collect::<Vec<_>>());
    for (c, command) in installed {
        let requires_cwd = Some(recipe(&c.name).map(|r| r.requires_cwd).unwrap_or(false));
        entries.push(AppEntry {
            name: c.name.clone(),
            command: command.clone(),
            args: Vec::new(),
            category: Some(c.category.clone()),
            requires_cwd,
            cwd: None,
            cli: Some(c.cli),
            warn: None,
        });
        for v in &c.variants {
            entries.push(AppEntry {
                name: format!("{} {}", c.name, v.suffix),
                command: command.clone(),
                args: v.args.clone(),
                category: Some(c.category.clone()),
                requires_cwd,
                cwd: None,
                // Variants launch exactly as declared, not through the CLI
                // help-then-shell wrapper.
                cli: None,
                warn: v.warn.clone(),
            });
        }
    }
    entries
}

/// The set of executable names found across `$PATH` (lowercased), scanned once.
fn path_executables() -> HashSet<String> {
    let mut set = HashSet::new();
    for dir in crate::system::exec_search_dirs() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if let Ok(name) = entry.file_name().into_string() {
                    set.insert(name.to_lowercase());
                }
            }
        }
    }
    set
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `detect_installed` emits a base entry plus one extra entry per declared
    /// variant, carrying the variant's args/warn through and leaving `cli`
    /// unset (variants launch exactly as declared). Fakes the `$PATH` scan via
    /// the private `INSTALLED` cache — real `is_installed`/`detect_installed`
    /// callers elsewhere have no inline tests, so this can't race them.
    #[test]
    fn detect_installed_emits_variant_entry_for_claude_code() {
        let bins = HashSet::from(["claude".to_string()]);
        *INSTALLED.write().unwrap() = Some(Installed { bins, ..Default::default() });

        let entries = detect_installed();

        let base = entries.iter().find(|e| e.name == "Claude Code").expect("base entry present");
        assert_eq!(base.command, "claude");
        assert!(base.args.is_empty());
        assert_eq!(base.warn, None, "the plain entry carries no warning");

        let variant = entries.iter().find(|e| e.name == "Claude Code ⚠️").expect("variant entry present");
        assert_eq!(variant.command, "claude");
        assert_eq!(variant.args, vec!["--dangerously-skip-permissions".to_string()]);
        assert_eq!(variant.cli, None, "variants launch as given, not through the CLI wrapper");
        assert_eq!(variant.category, base.category);
        assert_eq!(variant.requires_cwd, base.requires_cwd);
        assert!(variant.warn.as_deref().unwrap_or("").contains("--dangerously-skip-permissions"));

        // Leave the cache empty so a later real scan repopulates it lazily.
        *INSTALLED.write().unwrap() = None;
    }

    fn app(name: &str) -> &'static CatalogApp {
        catalog().iter().find(|c| c.name == name).unwrap()
    }

    /// Two apps, one program name: the proven one gets it, or its whole path if
    /// the other one's program comes first. Nothing proven: both, as before.
    #[test]
    fn one_program_name_does_not_list_two_apps() {
        let bins = HashSet::from(["kilo".to_string()]);
        let mut i = Installed { bins, ..Default::default() };
        assert_eq!(i.command(app("Kilo Code")).as_deref(), Some("kilo"));
        assert_eq!(i.command(app("kilo")).as_deref(), Some("kilo"));
        i.proven.insert("Kilo Code", "kilo".into());
        i.taken.insert("kilo");
        assert_eq!(i.command(app("Kilo Code")).as_deref(), Some("kilo"));
        assert_eq!(i.command(app("kilo")), None);
        i.proven.insert("Kilo Code", "/x/kilo".into());
        i.taken.clear();
        assert_eq!(i.command(app("Kilo Code")).as_deref(), Some("/x/kilo"));
        assert_eq!(i.command(app("kilo")).as_deref(), Some("kilo"));
        assert_eq!(i.command(app("btop++")), None);
    }
}
