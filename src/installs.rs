//! The apps tuiui can install and recognise without a person watching
//! (`assets/installs.json`): coding agents, each with an id that never changes,
//! the vendor's install source, and how to tell the program from another one of
//! the same name. Kept apart from `catalog.json`, which a script regenerates.

use serde::Deserialize;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Where an app comes from. Data, never a shell line: nothing in here is
/// interpreted by a shell on its way to the vendor's program.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum Source {
    /// The vendor's install script, fetched over https and run with `args`.
    Script { script: String, args: Vec<String> },
    /// A package of the npm registry; `args` are flags for npm.
    Npm { npm: String, args: Vec<String> },
}

/// One entry of `assets/installs.json`.
#[derive(Clone, Debug, Deserialize)]
pub struct Install {
    /// Never changes, unlike name and program.
    pub id: String,
    /// The app's name in the catalog.
    pub name: String,
    /// Names its program goes by, the usual one first.
    pub programs: Vec<String>,
    /// Folders below the home folder where the installer puts it, searched in
    /// addition to [`search_dirs`].
    #[serde(default)]
    pub dirs: Vec<String>,
    /// Other names its installer takes in those folders and in `~/.local/bin`,
    /// whoever has them.
    #[serde(default)]
    pub replaces: Vec<String>,
    /// The program is the right one if its real path (links followed) contains
    /// one of these. It is never run to find out.
    pub proof: Vec<String>,
    /// For a program that is a script the installer wrote: it is also the right
    /// one if it is a script and has this text in it.
    #[serde(default)]
    pub starts: Option<String>,
    /// The vendor's installer ends with a sign-in, which nobody can do while it
    /// runs unattended: its failure says nothing if the program is there.
    #[serde(default)]
    pub signs_in: bool,
    pub source: Source,
    /// The lowest Node.js version (major, minor) the package names.
    #[serde(default)]
    pub node: Option<[u32; 2]>,
}

/// What a search for an [`Install`]'s program found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    No,
    /// A program of that name is there, but nothing shows that it is this app.
    Unproven(PathBuf),
    /// The program, at the place it was found (links not followed).
    Proven(PathBuf),
}

/// All entries, loaded once.
pub fn all() -> &'static [Install] {
    static ALL: OnceLock<Vec<Install>> = OnceLock::new();
    ALL.get_or_init(|| serde_json::from_str(include_str!("../assets/installs.json")).unwrap_or_default())
}

pub fn by_id(id: &str) -> Option<&'static Install> {
    all().iter().find(|i| i.id == id)
}

/// An executable file (links followed).
pub fn is_program(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The first program called `name` in `dirs`.
pub fn first_in(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(name)).find(|p| is_program(p))
}

/// The folders of [`crate::system::exec_search_dirs`] that do not depend on
/// where the caller stands: an empty or relative entry of `$PATH` would let the
/// current folder decide which program runs.
pub fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = crate::system::exec_search_dirs();
    dirs.retain(|d| d.is_absolute());
    dirs
}

/// The home folder, if it is set to a whole path.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute())
}

impl Install {
    /// Look for the program on this machine.
    pub fn find(&self) -> Found {
        self.find_in(&search_dirs(), home().as_deref())
    }

    /// Another program that the installer would replace: anything it writes over
    /// in its own folders or in `~/.local/bin`, also a file that cannot run or a
    /// link to nowhere, and that no app of the list owns.
    pub fn in_the_way(&self, home: &Path) -> Option<PathBuf> {
        let dirs = self.dirs.iter().map(String::as_str).chain([".local/bin"]);
        let names = || self.programs.iter().chain(&self.replaces);
        dirs.flat_map(|d| names().map(move |n| home.join(d).join(n)))
            .find(|p| std::fs::symlink_metadata(p).is_ok() && !all().iter().any(|a| a.proves(p)))
    }

    /// Look for it in `dirs`, then in its own folders below `home`. The first
    /// proven one wins, also behind another program of the same name.
    pub fn find_in(&self, dirs: &[PathBuf], home: Option<&Path>) -> Found {
        let own = self.dirs.iter().filter_map(|d| home.map(|h| h.join(d)));
        let mut unproven = None;
        for dir in dirs.iter().cloned().chain(own) {
            for path in self.programs.iter().map(|p| dir.join(p)).filter(|p| is_program(p)) {
                if self.proves(&path) {
                    return Found::Proven(path);
                }
                unproven.get_or_insert(path);
            }
        }
        unproven.map_or(Found::No, Found::Unproven)
    }

    fn proves(&self, path: &Path) -> bool {
        let Some(real) = std::fs::canonicalize(path).ok().or_else(|| dead_end(path)) else { return false };
        let name = real.to_string_lossy();
        self.proof.iter().any(|p| name.contains(p.as_str())) || self.starts.as_ref().is_some_and(|s| script_has(&real, s))
    }
}

/// The place that a link to nowhere names in the end, over other links too: what
/// is left of an app that was removed. `None` for links that go in a circle.
fn dead_end(link: &Path) -> Option<PathBuf> {
    let mut at = link.to_path_buf();
    // As many links as Linux follows.
    for _ in 0..40 {
        match std::fs::read_link(&at) {
            Ok(to) => at = at.parent()?.join(to),
            Err(_) => return Some(at),
        }
    }
    None
}

/// Whether the file is a script with `text` in its first 64 KiB.
fn script_has(path: &Path, text: &str) -> bool {
    use std::io::Read;
    // Opening a pipe would wait for a writer.
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let mut start = Vec::new();
    let read = std::fs::File::open(path).and_then(|f| f.take(64 * 1024).read_to_end(&mut start));
    read.is_ok() && start.starts_with(b"#!") && start.windows(text.len()).any(|w| w == text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder that is removed again.
    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("tuiui-installs-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
        fn program(&self, path: &str) -> PathBuf {
            let p = self.0.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
        fn link(&self, to: &Path, path: &str) -> PathBuf {
            let p = self.0.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(to, &p).unwrap();
            p
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn every_entry_is_complete_and_known_to_the_catalog() {
        assert_eq!(all().len(), 14);
        for i in all() {
            assert_eq!(all().iter().filter(|o| o.id == i.id).count(), 1, "{} twice", i.id);
            assert!(!i.proof.is_empty(), "{}: a name alone proves nothing", i.id);
            let app = crate::catalog::catalog().iter().find(|c| c.name == i.name);
            assert_eq!(app.map(|a| a.bin.as_str()), Some(i.programs[0].as_str()), "{}", i.id);
            let recipe = crate::catalog::recipe(&i.name).unwrap_or_else(|| panic!("{}: no recipe", i.id));
            assert!(recipe.requires_cwd || i.id == "hermes", "{}: a coding agent asks for a folder", i.id);
            let from = match &i.source {
                Source::Script { script, .. } => {
                    assert!(script.starts_with("https://"), "{}: {script}", i.id);
                    script
                }
                Source::Npm { npm, .. } => npm,
            };
            assert!(recipe.install.contains(from.as_str()), "{}: the store window installs something else", i.id);
        }
    }

    /// Both programs called `kilo` on one machine, the editor first on `$PATH`.
    #[test]
    fn the_other_kilo_is_told_apart() {
        let d = Dir::new("kilo");
        d.program("a/kilo");
        let kilo = by_id("kilo-code").unwrap();
        let dirs = [d.0.join("a"), d.0.join("b")];
        assert_eq!(kilo.find_in(&dirs, None), Found::Unproven(d.0.join("a/kilo")));
        let real = d.program("lib/node_modules/@kilocode/cli/bin/kilo");
        let right = d.link(&real, "b/kilo");
        assert_eq!(kilo.find_in(&dirs, None), Found::Proven(right));
    }

    /// Both `grok` installers write `~/.grok/bin/grok`: xAI's is a link into
    /// `downloads`, the other one a plain file.
    #[test]
    fn the_other_grok_is_told_apart() {
        let d = Dir::new("grok");
        let grok = by_id("grok-build").unwrap();
        let at = d.program(".grok/bin/grok");
        assert_eq!(grok.find_in(&[], Some(&d.0)), Found::Unproven(at.clone()));
        std::fs::remove_file(&at).unwrap();
        let real = d.program(".grok/downloads/grok-1.0.0");
        d.link(&real, ".grok/bin/grok");
        assert_eq!(grok.find_in(&[], Some(&d.0)), Found::Proven(at));
    }

    /// Only what the installer would write over is in the way.
    #[test]
    fn a_program_the_installer_would_replace_is_in_the_way() {
        let d = Dir::new("way");
        let (grok, cursor, kilo) = (by_id("grok-build").unwrap(), by_id("cursor-cli").unwrap(), by_id("kilo-code").unwrap());
        d.program("usr/bin/kilo");
        assert_eq!(kilo.in_the_way(&d.0), None);
        let other = d.program(".local/bin/kilo");
        assert_eq!(kilo.in_the_way(&d.0), Some(other));
        assert_eq!(grok.in_the_way(&d.0), None);
        let other = d.program(".grok/bin/grok");
        assert_eq!(grok.in_the_way(&d.0), Some(other.clone()));
        std::fs::remove_file(&other).unwrap();
        // Both link a second name, `agent`. Each other's may go, a third one not.
        let agent = d.program(".local/bin/agent");
        assert_eq!(cursor.in_the_way(&d.0), Some(agent.clone()));
        assert_eq!(grok.in_the_way(&d.0), Some(agent.clone()));
        std::fs::remove_file(&agent).unwrap();
        let real = d.program(".local/share/cursor-agent/versions/1/cursor-agent");
        d.link(&real, ".local/bin/agent");
        assert_eq!(grok.in_the_way(&d.0), None);
        // A link to nowhere: left by one of the two it may go, else not.
        std::fs::remove_file(&real).unwrap();
        assert_eq!(grok.in_the_way(&d.0), None);
        std::fs::remove_file(&agent).unwrap();
        d.link(Path::new("../elsewhere/agent"), ".local/bin/agent");
        assert_eq!(grok.in_the_way(&d.0), Some(agent.clone()));
        std::fs::remove_file(&agent).unwrap();
        std::fs::write(&agent, "notes").unwrap();
        assert_eq!(grok.in_the_way(&d.0), Some(agent.clone()), "a file that cannot run");
        // To nowhere over a second link, and in a circle.
        std::fs::remove_file(&agent).unwrap();
        let current = d.link(&real, "current-agent");
        d.link(&current, ".local/bin/agent");
        assert_eq!(grok.in_the_way(&d.0), None);
        std::fs::remove_file(&current).unwrap();
        d.link(&agent, "current-agent");
        assert_eq!(grok.in_the_way(&d.0), Some(agent), "a circle");
    }

    /// Hermes is known by the text of its script, so the file is opened. A pipe
    /// that nobody writes to would hold `tuiui store list` for good.
    #[test]
    fn a_pipe_in_the_way_is_not_opened() {
        let d = Dir::new("pipe");
        std::fs::create_dir_all(d.0.join(".local/bin")).unwrap();
        let pipe = d.0.join(".local/bin/kilo");
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        let (tx, rx) = std::sync::mpsc::channel();
        let home = d.0.clone();
        std::thread::spawn(move || tx.send(by_id("kilo-code").unwrap().in_the_way(&home)));
        let found = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("it waits for a writer");
        assert_eq!(found, Some(pipe));
    }

    #[test]
    fn nothing_there_and_no_right_to_run_are_both_no() {
        let d = Dir::new("none");
        let amp = by_id("amp-code").unwrap();
        assert_eq!(amp.find_in(&[d.0.join("a")], Some(&d.0)), Found::No);
        let p = d.program(".amp/bin/amp");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(amp.find_in(&[], Some(&d.0)), Found::No);
    }
}
