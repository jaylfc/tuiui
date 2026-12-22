//! Pure terminfo lookup: does a terminfo entry exist for a terminal, without
//! shelling out to `infocmp`. Mirrors ncurses' search order using only the
//! filesystem.

use std::path::Path;

/// Look up a terminfo entry the way ncurses does, using only the filesystem
/// (no `infocmp`/shell).
///
/// Search order:
///   1. `$TERMINFO` (a single directory)
///   2. `~/.terminfo`
///   3. each entry of `$TERMINFO_DIRS` (an empty entry means the system defaults)
///   4. `/etc/terminfo`, `/lib/terminfo`, `/usr/share/terminfo`, `/usr/lib/terminfo`
///
/// Both the `<first-char>/<name>` layout and the hex `<2-hex-digits>/<name>`
/// layout (macOS) are checked in each directory.
///
/// `env` is a list of `(name, value)` pairs, e.g. from `std::env::vars()`.
pub fn terminfo_exists(term: &str, env: &[(String, String)]) -> bool {
    let get = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());

    // 1. $TERMINFO
    if let Some(dir) = get("TERMINFO") {
        if entry_exists(dir, term) {
            return true;
        }
    }
    // 2. ~/.terminfo
    if let Some(home) = get("HOME").filter(|h| !h.is_empty()) {
        if let Some(dir) = Path::new(home).join(".terminfo").to_str() {
            if entry_exists(dir, term) {
                return true;
            }
        }
    }
    // 3. $TERMINFO_DIRS (empty entry = the system defaults below)
    if let Some(dirs) = get("TERMINFO_DIRS") {
        for entry in dirs.split(':') {
            if entry.is_empty() {
                if system_defaults(term) {
                    return true;
                }
            } else if entry_exists(entry, term) {
                return true;
            }
        }
    }
    // 4. system defaults
    system_defaults(term)
}

/// Does `term` have a compiled terminfo entry in `dir`, in the
/// `<first-char>/<name>` layout, the hex `<2-hex>/<name>` (macOS) layout, or a
/// flat `<name>` file (some Nix-style `$TERMINFO` directories)?
fn entry_exists(dir: &str, term: &str) -> bool {
    if term.is_empty() || term.contains('/') {
        return false;
    }
    if Path::new(dir).join(term).is_file() {
        return true;
    }
    let first = term
        .chars()
        .next()
        .map_or_else(String::new, |c| c.to_string());
    if Path::new(dir).join(&first).join(term).is_file() {
        return true;
    }
    let hex = term
        .chars()
        .next()
        .map(|c| format!("{:02x}", c as u32))
        .unwrap_or_default();
    if hex.is_empty() {
        return false;
    }
    Path::new(dir).join(&hex).join(term).is_file()
}

fn system_defaults(term: &str) -> bool {
    for dir in [
        "/etc/terminfo",
        "/lib/terminfo",
        "/usr/share/terminfo",
        "/usr/lib/terminfo",
    ] {
        if entry_exists(dir, term) {
            return true;
        }
    }
    false
}

/// Given the current `TERM` and whether a terminfo entry exists for it, decide
/// whether to fall back to `xterm-256color`. Returns the original TERM to
/// preserve (for capability detection) when a fallback should happen, else
/// `None`.
///
/// - `TERM` set and no terminfo entry → `Some(orig)` (fall back, keep orig)
/// - `TERM` set and entry present → `None` (unchanged)
/// - `TERM` unset/empty → `None` (unchanged)
pub fn term_fallback(term: Option<&str>, has_terminfo: bool) -> Option<String> {
    match term {
        Some(t) if !t.is_empty() && !has_terminfo => Some(t.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn finds_first_char_layout() {
        let root = std::env::temp_dir().join(format!("tuiui-term-test-first-char-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("x")).unwrap();
        std::fs::write(root.join("x").join("xterm-kitty"), b"").unwrap();
        let env = env_of(&[("TERMINFO", root.to_str().unwrap())]);
        assert!(terminfo_exists("xterm-kitty", &env));
        // a different term absent from both $TERMINFO and the system defaults
        assert!(!terminfo_exists("tuiui-fake-term-xyz", &env));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finds_flat_layout_and_ignores_empty_home() {
        let root = std::env::temp_dir().join(format!("tuiui-term-test-flat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("tuiui-flat-term"), b"").unwrap();
        let env = env_of(&[("TERMINFO", root.to_str().unwrap()), ("HOME", "")]);
        assert!(terminfo_exists("tuiui-flat-term", &env));
        assert!(!terminfo_exists("tuiui-fake-term-xyz", &env));
        assert!(!terminfo_exists("../tuiui-flat-term", &env));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finds_hex_layout() {
        let root = std::env::temp_dir().join(format!("tuiui-term-test-hex-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // 'x' = 0x78
        std::fs::create_dir_all(root.join("78")).unwrap();
        std::fs::write(root.join("78").join("xterm-kitty"), b"").unwrap();
        let env = env_of(&[("TERMINFO", root.to_str().unwrap())]);
        assert!(terminfo_exists("xterm-kitty", &env));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finds_in_home_terminfo() {
        let root = std::env::temp_dir().join(format!("tuiui-term-test-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".terminfo").join("f")).unwrap();
        std::fs::write(root.join(".terminfo").join("f").join("foot"), b"").unwrap();
        let env = env_of(&[("HOME", root.to_str().unwrap())]);
        assert!(terminfo_exists("foot", &env));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn terminfo_dirs_empty_entry_means_system_defaults() {
        let root = std::env::temp_dir().join(format!("tuiui-term-test-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // empty entry -> system defaults; our fake term isn't installed system-wide
        let env = env_of(&[("TERMINFO_DIRS", ":")]);
        assert!(!terminfo_exists("tuiui-fake-term-xyz", &env));
        // a non-existent dir entry yields nothing
        let env = env_of(&[("TERMINFO_DIRS", "/nonexistent:")]);
        assert!(!terminfo_exists("tuiui-fake-term-xyz", &env));
    }

    #[test]
    fn missing_entry_returns_false() {
        let env = env_of(&[("TERMINFO", "/nonexistent")]);
        assert!(!terminfo_exists("tuiui-fake-term-xyz", &env));
    }

    #[test]
    fn term_fallback_missing_terminfo_preserves_orig() {
        assert_eq!(
            term_fallback(Some("xterm-kitty"), false),
            Some("xterm-kitty".to_string())
        );
        assert_eq!(term_fallback(Some("foot"), false), Some("foot".to_string()));
    }

    #[test]
    fn term_fallback_present_is_unchanged() {
        assert_eq!(term_fallback(Some("xterm-256color"), true), None);
    }

    #[test]
    fn term_fallback_unset_is_unchanged() {
        assert_eq!(term_fallback(None, false), None);
        assert_eq!(term_fallback(Some(""), false), None);
    }
}
