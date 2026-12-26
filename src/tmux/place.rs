//! One app is session `$N`, window `@N` and pane `%N`.

use std::path::{Path, PathBuf};
use std::io;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use libc;

#[derive(Debug, Clone, PartialEq)]
pub enum PlaceKind {
    Desktop,
    Named(PathBuf),
    RealTmux(PathBuf),
}

#[derive(Debug, Clone)]
pub struct Place {
    pub dir: PathBuf,
    pub kind: PlaceKind,
}

pub fn choose(
    l: Option<&str>,
    s: Option<&str>,
    tmux_env: Option<&str>,
    desktop: &Path,
    base: &Path,
) -> Place {
    // Priority: -S PATH > -L NAME > TMUX > desktop

    if let Some(path) = s {
        // -S PATH wins over everything
        let path_obj = Path::new(path);
        let file_name = path_obj
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if file_name == "apphost.sock" {
            // A PATH whose last part is apphost.sock means the folder it stands in
            let dir = path_obj.parent().unwrap_or(Path::new("")).to_path_buf();
            return Place {
                dir: dir.clone(),
                kind: PlaceKind::Named(dir),
            };
        }
        // Any other PATH means the instance folder PATH.tuiui (/run/x.sock.tuiui)
        // Append ".tuiui" to the path string, not join as a child
        let dir_str = format!("{}.tuiui", path_obj.display());
        let dir = Path::new(&dir_str);
        return Place {
            dir: dir.to_path_buf(),
            kind: PlaceKind::Named(dir.to_path_buf()),
        };
    }

    if let Some(name) = l {
        // -L NAME wins over TMUX and desktop

        if name == "default" {
            // -L default is the desktop
            return Place {
                dir: desktop.to_path_buf(),
                kind: PlaceKind::Desktop,
            };
        }

        if name.contains('/') {
            // A NAME with / is refused with the text of 3.5a
            // Return RealTmux with a path indicating refusal
            let refusal_path = Path::new("refused");
            return Place {
                dir: refusal_path.to_path_buf(),
                kind: PlaceKind::RealTmux(refusal_path.to_path_buf()),
            };
        }

        // -L NAME is the folder tmux-NAME beside the desktop's folder
        // "beside" means sibling, not inside desktop folder
        let named_dir = desktop.parent().expect("desktop has parent").join(format!("tmux-{name}"));
        return Place {
            dir: named_dir.clone(),
            kind: PlaceKind::Named(named_dir),
        };
    }

    if let Some(tmux) = tmux_env {
        // TMUX (its first field, up to the first comma)
        let tmux_field = tmux.split(',').next().unwrap_or(tmux);
        let last_part = tmux_field
            .split('/')
            .next_back()
            .unwrap_or(tmux_field);

        if last_part != "apphost.sock" {
            // TMUX with a path that does not end in apphost.sock: RealTmux
            return Place {
                dir: Path::new(tmux_field).to_path_buf(),
                kind: PlaceKind::RealTmux(Path::new(tmux_field).to_path_buf()),
            };
        }

        // TMUX path ends in apphost.sock - check if it's ours
        let tmux_dir = Path::new(tmux_field).parent().unwrap_or(Path::new(""));
        if tmux_dir != base {
            // A -S path that exists as a socket and is not ours: RealTmux too
            return Place {
                dir: Path::new(tmux_field).to_path_buf(),
                kind: PlaceKind::RealTmux(Path::new(tmux_field).to_path_buf()),
            };
        }

        // It's our socket - return as Named (our instance)
        return Place {
            dir: tmux_dir.to_path_buf(),
            kind: PlaceKind::Named(tmux_dir.to_path_buf()),
        };
    }

    // Default: desktop
    Place {
        dir: desktop.to_path_buf(),
        kind: PlaceKind::Desktop,
    }
}

pub fn is_private(dir: &Path, desktop: &Path) -> bool {
    let made_by_file = dir.join("made-by-tmux");
    if !made_by_file.exists() {
        return false;
    }
    // Check it is owned by this user
    let metadata = match made_by_file.metadata() {
        Ok(m) => m,
        Err(_) => return false,
    };
    let owner_uid = metadata.uid();
    let my_uid = unsafe { libc::getuid() };
    if owner_uid != my_uid {
        return false;
    }
    // Check it is no link
    let symlink_meta = made_by_file.symlink_metadata();
    if symlink_meta.map(|m| m.file_type().is_symlink()).unwrap_or(true) {
        return false;
    }
    // Check it holds the real path of dir by reading file contents
    let content = match fs::read_to_string(&made_by_file) {
        Ok(c) => c,
        Err(_) => return false,
    };
    let expected = dir.canonicalize().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
    if content.trim() != expected {
        return false;
    }
    // Check the real path of dir is not the real path of desktop
    let real_desktop = match desktop.canonicalize() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let real_dir = match dir.canonicalize() {
        Ok(p) => p,
        Err(_) => return false,
    };
    real_dir != real_desktop
}

pub fn mark_private(dir: &Path) -> io::Result<()> {
    let made_by_file = dir.join("made-by-tmux");
    // Write the real path of dir into the file
    let content = match dir.canonicalize() {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(_) => dir.to_path_buf().to_string_lossy().to_string(),
    };
    fs::write(&made_by_file, &content)?;
    // Set permissions so only the owner can read/write
    let _ = fs::set_permissions(made_by_file, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn test_choose_sp_wins() {
        let desktop = Path::new("/home/user");
        let base = Path::new("/home/user/.tuiui");
        let place = choose(None, Some("/some/path/apphost.sock"), None, desktop, base);
        assert_eq!(place.kind, PlaceKind::Named("/some/path".into()));
        assert!(place.dir.ends_with(".tuiui") || place.dir == Path::new("/some/path"));
    }

    #[test]
    fn test_choose_other_path() {
        let desktop = Path::new("/home/user");
        let base = Path::new("/home/user/.tuiui");
        let place = choose(None, Some("/some/other/path"), None, desktop, base);
        // PATH.tuiui - check via to_string since ends_with checks components
        assert!(place.dir.to_string_lossy().ends_with(".tuiui"));
    }

    #[test]
    fn test_choose_ldefault() {
        let desktop = Path::new("/home/user/.tuiui");
        let base = Path::new("/home/user/.tuiui");
        let place = choose(Some("default"), None, None, desktop, base);
        assert_eq!(place.kind, PlaceKind::Desktop);
        assert_eq!(place.dir, desktop);
    }

    #[test]
    fn test_choose_lnamed() {
        let desktop = Path::new("/home/user");
        let base = Path::new("/home/user/.tuiui");
        let place = choose(Some("myname"), None, None, desktop, base);
        // -L NAME is the folder tmux-NAME beside the desktop's folder
        let expected = desktop.parent().expect("desktop has parent").join("tmux-myname");
        assert_eq!(place.kind, PlaceKind::Named(expected));
    }

    #[test]
    fn test_choose_lnamed_with_slash() {
        let desktop = Path::new("/home/user");
        let base = Path::new("/home/user/.tuiui");
        let place = choose(Some("name/with/slash"), None, None, desktop, base);
        // Should return RealTmux indicating refusal
        assert!(matches!(place.kind, PlaceKind::RealTmux(_)));
    }

    #[test]
    fn test_choose_tmux_no_apphost_sock() {
        let desktop = Path::new("/home/user");
        let base = Path::new("/home/user/.tuiui");
        let place = choose(None, None, Some("/some/tmux-socket"), desktop, base);
        assert!(matches!(place.kind, PlaceKind::RealTmux(_)));
    }

    #[test]
    fn test_choose_tmux_ours() {
        let desktop = Path::new("/home/user");
        let base = Path::new("/home/user/.tuiui");
        let place = choose(None, None, Some("/home/user/.tuiui/apphost.sock"), desktop, base);
        assert_eq!(place.kind, PlaceKind::Named(base.to_path_buf()));
    }

    #[test]
    fn test_choose_tmux_not_ours() {
        let desktop = Path::new("/home/user");
        let base = Path::new("/home/user/.tuiui");
        let place = choose(None, None, Some("/other/user/.tuiui/apphost.sock"), desktop, base);
        assert!(matches!(place.kind, PlaceKind::RealTmux(_)));
    }

    #[test]
    fn test_choose_no_flags_desktop() {
        let desktop = Path::new("/home/user");
        let base = Path::new("/home/user/.tuiui");
        let place = choose(None, None, None, desktop, base);
        assert_eq!(place.kind, PlaceKind::Desktop);
        assert_eq!(place.dir, desktop);
    }
}