//! Where an app lives: the desktop, a named folder, or a real tmux socket.
//!
//! [`choose`] reads the flags `-S`, `-L` and the environment `TMUX`, in that
//! order of winning, and answers with a [`Place`] or the error text tmux 3.5a
//! prints. [`mark_private`] and [`is_private`] tell a folder this program made
//! from one it found. [`hand_over`] starts the real tmux and lets it take the
//! place of this program.

use std::ffi::{CString, OsString};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process;

/// The name of the file that marks a folder this program made.
const MARKER: &str = "made-by-tmux";
/// The longest the marker file may be and still be read.
const MARKER_MAX: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaceKind {
    Desktop,
    Named,
    RealTmux(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub dir: PathBuf,
    pub kind: PlaceKind,
}

/// The folder tmux uses for its sockets: `$TMUX_TMPDIR`, else `/tmp`.
fn tmp_dir() -> PathBuf {
    match std::env::var_os("TMUX_TMPDIR") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from("/tmp"),
    }
}

/// The folder beside the desktop's folder: the parent of the desktop.
fn beside_desktop(desktop: &Path) -> Option<PathBuf> {
    desktop
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
}

/// The text tmux 3.5a prints for a `-L` name it will not take. Pure: the
/// folder, the user id and the name go in, the text comes out.
fn slash_refusal(folder: &Path, uid: u32, name: &str) -> String {
    format!(
        "error connecting to {} (No such file or directory)",
        folder.join(format!("tmux-{uid}")).join(name).display()
    )
}

/// A path that exists and is a socket, through a link or not: `stat`, the
/// way tmux reads it.
fn is_socket(path: &Path) -> bool {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // safety: stat writes the file's status into st, the path is a C string.
    let rc = unsafe { libc::stat(c.as_ptr(), &mut st) };
    if rc != 0 {
        return false;
    }
    st.st_mode & libc::S_IFMT == libc::S_IFSOCK
}

/// A folder is the desktop's when its real path is the desktop's real path.
/// When a real path cannot be read, the paths as given are compared.
fn same_folder(folder: &Path, desktop: &Path) -> bool {
    match (folder.canonicalize(), desktop.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => folder == desktop,
    }
}

/// The kind of a folder that came from `-S` or from `TMUX`: the desktop's
/// folder is [`PlaceKind::Desktop`], every other one [`PlaceKind::Named`].
fn kind_of(dir: PathBuf, desktop: &Path) -> Place {
    let kind = if same_folder(&dir, desktop) {
        PlaceKind::Desktop
    } else {
        PlaceKind::Named
    };
    Place { dir, kind }
}

/// Where an app lives, from the flags and the environment. `-S` wins over
/// `-L`, that over `TMUX`, that over the desktop.
pub fn choose(
    l: Option<&str>,
    s: Option<&str>,
    tmux_env: Option<&str>,
    desktop: &Path,
) -> Result<Place, String> {
    if let Some(path) = s {
        let path_obj = Path::new(path);
        let last = path_obj
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if last == "apphost.sock" {
            // The folder the socket stands in.
            let dir = path_obj
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."));
            return Ok(kind_of(dir, desktop));
        }
        // Any other path: a socket that exists is a real tmux, else the
        // folder PATH.tuiui. ".tuiui" is appended to the path, never joined.
        if is_socket(path_obj) {
            return Ok(Place {
                dir: path_obj.to_path_buf(),
                kind: PlaceKind::RealTmux(path_obj.to_path_buf()),
            });
        }
        let mut dir = OsString::from(path_obj.as_os_str());
        dir.push(".tuiui");
        return Ok(kind_of(PathBuf::from(dir), desktop));
    }
    if let Some(name) = l {
        if name == "default" {
            return Ok(Place {
                dir: desktop.to_path_buf(),
                kind: PlaceKind::Desktop,
            });
        }
        // A name tmux would read as a path is refused with its text.
        if name.contains('/') {
            let uid = unsafe { libc::getuid() };
            return Err(slash_refusal(&tmp_dir(), uid, name));
        }
        // The folder tmux-NAME beside the desktop's folder. A desktop folder
        // without a parent is an error, not a panic.
        let beside = beside_desktop(desktop).ok_or_else(|| {
            format!(
                "error connecting to {} (No such file or directory)",
                desktop.display()
            )
        })?;
        return Ok(Place {
            dir: beside.join(format!("tmux-{name}")),
            kind: PlaceKind::Named,
        });
    }
    if let Some(tmux) = tmux_env {
        let field = tmux.split(',').next().unwrap_or(tmux);
        if !field.is_empty() {
            let path_obj = Path::new(field);
            let last = path_obj
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if last == "apphost.sock" {
                let dir = path_obj
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| PathBuf::from("."));
                return Ok(kind_of(dir, desktop));
            }
            return Ok(Place {
                dir: path_obj.to_path_buf(),
                kind: PlaceKind::RealTmux(path_obj.to_path_buf()),
            });
        }
        // Empty: as if TMUX was not set, fall through to the desktop.
    }
    Ok(Place {
        dir: desktop.to_path_buf(),
        kind: PlaceKind::Desktop,
    })
}

/// Mark a folder as one this program made: write the real path of `dir` into
/// `made-by-tmux`, with `create_new` and mode 0600, so that it never follows
/// a link and never overwrites. When the real path cannot be read, the error
/// comes back and nothing is written.
pub fn mark_private(dir: &Path) -> io::Result<()> {
    let real = dir.canonicalize()?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(MARKER))?;
    let written = file.write_all(real.as_os_str().as_bytes()).and_then(|()| file.sync_all());
    remove_if_failed(&dir.join(MARKER), written)
}

/// A marker that this call made and could not finish is removed again: it says
/// nothing, and it would stop the next try.
fn remove_if_failed(marker: &Path, written: io::Result<()>) -> io::Result<()> {
    if written.is_err() {
        let _ = std::fs::remove_file(marker);
    }
    written
}

/// Whether this user may start the file, which is not the same as any execute
/// bit: the owner of a file with mode 0645 may not.
fn may_execute(path: &Path) -> bool {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // safety: faccessat only reads the path, a C string.
    unsafe { libc::faccessat(libc::AT_FDCWD, c.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}

/// Tell a folder this program made from one it found. The marker is opened
/// with `O_NOFOLLOW` and `O_NONBLOCK` and the open file is asked, never the
/// path: an ordinary file, owned by this user, at most 4096 bytes, holding
/// exactly the real path of `dir`, and that is not the real path of `desktop`.
/// Anything that cannot be read answers false.
pub fn is_private(dir: &Path, desktop: &Path) -> bool {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(MARKER))
    {
        Ok(f) => f,
        Err(_) => return false,
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(_) => return false,
    };
    if !meta.is_file() {
        return false;
    }
    if meta.uid() != unsafe { libc::getuid() } {
        return false;
    }
    if meta.len() > MARKER_MAX {
        return false;
    }
    let mut content = Vec::new();
    if file.take(MARKER_MAX + 1).read_to_end(&mut content).is_err() {
        return false;
    }
    let real_dir = match dir.canonicalize() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let real_desktop = match desktop.canonicalize() {
        Ok(p) => p,
        Err(_) => return false,
    };
    content == real_dir.as_os_str().as_bytes() && real_dir != real_desktop
}

/// The search for the real tmux, on its own: the first `tmux` on `path` that
/// is an ordinary file, may be executed by this user, and is not this program. The own
/// program is given, so a test can put its own files in its own folder. The
/// device and inode of the resolved files decide "is not this program".
pub fn find_tmux(path: &OsString, own_program: &Path) -> Option<PathBuf> {
    // Without the own program nothing says that a hit is not this program, and
    // starting ourselves again would never end.
    let own = std::fs::metadata(own_program).ok()?;
    for dir in std::env::split_paths(path) {
        // An empty entry is the current folder. Without a `/` in it the name
        // would be looked up on PATH again at the start.
        let candidate = if dir.as_os_str().is_empty() {
            PathBuf::from("./tmux")
        } else {
            dir.join("tmux")
        };
        let Ok(meta) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() || !may_execute(&candidate) {
            continue;
        }
        let real = candidate.canonicalize().unwrap_or(candidate.clone());
        if let Ok(m) = std::fs::metadata(&real) {
            if (own.dev(), own.ino()) == (m.dev(), m.ino()) {
                continue;
            }
        }
        return Some(candidate);
    }
    None
}

/// The file of this program, for [`find_tmux`]. On Linux the link in `/proc`
/// itself: it leads to the file that runs also after an update put a new one
/// in its place, when the path `current_exe` reads from it is gone.
pub fn own_program() -> Option<PathBuf> {
    if cfg!(target_os = "linux") {
        return Some(PathBuf::from("/proc/self/exe"));
    }
    std::env::current_exe().ok()
}

/// Start the real tmux with the same words and let it take the place of this
/// program. The first `tmux` on PATH that is an ordinary file, may be
/// executed, and is not this program is started; none answers the text tmux
/// prints for a socket that is not there. A failed `exec` gives its error
/// back. No test calls this: the search is its own function.
pub fn hand_over(socket: &Path, argv: &[OsString]) -> io::Error {
    let not_there = io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "error connecting to {} (No such file or directory)",
            socket.display()
        ),
    );
    let Some(own_program) = own_program() else {
        return not_there;
    };
    let path = match std::env::var_os("PATH") {
        Some(p) => p,
        None => return not_there,
    };
    let Some(tmux) = find_tmux(&path, &own_program) else {
        return not_there;
    };
    let mut cmd = process::Command::new(tmux);
    cmd.args(argv);
    // exec() does not return on success; if it returns, it failed.
    cmd.exec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_reads_the_flags_in_order() {
        let desktop = Path::new("/home/user/.tuiui");
        // -S wins over -L, that over TMUX, that over the desktop.
        let place = choose(
            Some("name"),
            Some("/some/path/apphost.sock"),
            Some("/x/tmux-1,0"),
            desktop,
        )
        .expect("choose");
        assert_eq!(place.dir, Path::new("/some/path"));
        assert_eq!(place.kind, PlaceKind::Named);
        let place = choose(Some("name"), None, Some("/x/tmux-1,0"), desktop).expect("choose");
        assert_eq!(place.dir, Path::new("/home/user/tmux-name"));
        assert_eq!(place.kind, PlaceKind::Named);
        let place = choose(None, None, Some("/x/tmux-1,0"), desktop).expect("choose");
        assert_eq!(place.kind, PlaceKind::RealTmux(PathBuf::from("/x/tmux-1")));
        let place = choose(None, None, None, desktop).expect("choose");
        assert_eq!(place.dir, desktop);
        assert_eq!(place.kind, PlaceKind::Desktop);
    }

    #[test]
    fn choose_s_apphost_sock_is_the_folder_it_stands_in() {
        let desktop = Path::new("/home/user/.tuiui");
        let place =
            choose(None, Some("/some/path/apphost.sock"), None, desktop).expect("choose");
        assert_eq!(place.dir, Path::new("/some/path"));
        assert_eq!(place.kind, PlaceKind::Named);
        // the desktop's own socket: the desktop's folder is the desktop.
        let place =
            choose(None, Some("/home/user/.tuiui/apphost.sock"), None, desktop).expect("choose");
        assert_eq!(place.dir, desktop);
        assert_eq!(place.kind, PlaceKind::Desktop);
    }

    #[test]
    fn choose_s_other_path_gives_the_folder_path_tuiui() {
        let desktop = Path::new("/home/user/.tuiui");
        let place = choose(None, Some("/run/x.sock"), None, desktop).expect("choose");
        assert_eq!(place.dir, Path::new("/run/x.sock.tuiui"));
        assert_eq!(place.kind, PlaceKind::Named);
        // appended to the path, never joined as a child.
        assert!(place.dir.to_string_lossy().ends_with(".tuiui"));
    }

    #[test]
    fn choose_l_default_is_the_desktop() {
        let desktop = Path::new("/home/user/.tuiui");
        let place = choose(Some("default"), None, None, desktop).expect("choose");
        assert_eq!(place.dir, desktop);
        assert_eq!(place.kind, PlaceKind::Desktop);
    }

    #[test]
    fn choose_l_name_is_the_folder_beside_the_desktop() {
        let desktop = Path::new("/home/user/.tuiui");
        let place = choose(Some("myname"), None, None, desktop).expect("choose");
        // beside the desktop's folder: /home/user/tmux-myname, not inside it.
        assert_eq!(place.dir, Path::new("/home/user/tmux-myname"));
        assert_eq!(place.kind, PlaceKind::Named);
    }

    #[test]
    fn choose_l_name_with_slash_is_refused_with_the_text_of_35a() {
        let desktop = Path::new("/home/user/.tuiui");
        let err = choose(Some("a/b"), None, None, desktop).unwrap_err();
        let uid = unsafe { libc::getuid() };
        assert_eq!(err, slash_refusal(&tmp_dir(), uid, "a/b"));
        // the text holds the folder, the id and the name, and says the socket
        // is not there.
        assert!(err.contains("error connecting to"));
        assert!(err.contains("a/b"));
        assert!(err.contains("(No such file or directory)"));
    }

    #[test]
    fn choose_tmux_takes_the_text_up_to_the_first_comma() {
        let desktop = Path::new("/home/user/.tuiui");
        // not apphost.sock: a real tmux socket.
        let place = choose(None, None, Some("/some/tmux-socket"), desktop).expect("choose");
        assert_eq!(
            place.kind,
            PlaceKind::RealTmux(PathBuf::from("/some/tmux-socket"))
        );
        // with the comma fields: only the first counts.
        let place = choose(None, None, Some("/x/tmux-1,0,pane"), desktop).expect("choose");
        assert_eq!(place.kind, PlaceKind::RealTmux(PathBuf::from("/x/tmux-1")));
        // apphost.sock: the folder it stands in, the desktop's is the desktop.
        let place = choose(
            None,
            None,
            Some("/home/user/.tuiui/apphost.sock,1,0"),
            desktop,
        )
        .expect("choose");
        assert_eq!(place.dir, desktop);
        assert_eq!(place.kind, PlaceKind::Desktop);
        // empty: as if TMUX was not set.
        let place = choose(None, None, Some(""), desktop).expect("choose");
        assert_eq!(place.dir, desktop);
        assert_eq!(place.kind, PlaceKind::Desktop);
    }

    #[test]
    fn choose_desktop_without_parent_is_an_error() {
        let err = choose(Some("name"), None, None, Path::new("")).unwrap_err();
        assert!(err.contains("error connecting to"));
        assert!(err.contains("(No such file or directory)"));
    }

    #[test]
    fn a_marker_that_could_not_be_written_is_removed() {
        let dir = std::env::temp_dir().join(format!("tuiui-marker-{}", process::id()));
        std::fs::create_dir(&dir).expect("make folder");
        let marker = dir.join(MARKER);
        std::fs::write(&marker, b"/ha").expect("half a marker");
        remove_if_failed(&marker, Ok(())).expect("written");
        assert!(marker.exists());
        let err = remove_if_failed(&marker, Err(io::ErrorKind::StorageFull.into())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert!(!marker.exists());
        mark_private(&dir).expect("the next try works");
        std::fs::remove_dir_all(&dir).expect("remove folder");
    }

    #[test]
    fn the_slash_refusal_text_is_a_pure_function_of_folder_id_and_name() {
        let text = slash_refusal(Path::new("/var/run"), 1000, "a/b");
        assert_eq!(
            text,
            "error connecting to /var/run/tmux-1000/a/b (No such file or directory)"
        );
    }
}
