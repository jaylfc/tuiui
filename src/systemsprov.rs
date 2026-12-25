//! Systems named by other programs, from `/etc/tuiui/systems.d/*.toml`.
//!
//! Each file names a program. tuiui runs it and keeps the JSON list it prints.
//! The file, the directory and its parent must be owned by the configured user,
//! must not be writable by the group or by others, and must not be a link. The
//! check is on the opened file, not on the path. Nothing here is written to
//! `systems.toml`, and the Systems menu does not show these yet.

use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{Error, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One system that a provider names. Never an address, never a way in.
#[derive(Clone, Debug, PartialEq)]
pub struct ProvidedSystem {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub reachable: bool,
    pub this_one: bool,
}

/// The systems of one provider. `fresh` is false when the last good answer is older than 90 s.
#[derive(Clone, Debug, PartialEq)]
pub struct ProvidedList {
    pub provider: String,
    pub fresh: bool,
    pub systems: Vec<ProvidedSystem>,
}

const MAX_FILES: usize = 8;
const MAX_BYTES: u64 = 64 * 1024;
const MAX_SYSTEMS: usize = 200;
const NAME_MAX: usize = 40;
const KIND_MAX: usize = 12;
const ID_MAX: usize = 128;
const FRESH_FOR: Duration = Duration::from_secs(90);

const DIR_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
const FILE_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

/// What one provider file last produced, and the last reason we logged for it.
#[derive(Default)]
struct Seen {
    text: String,
    systems: Vec<ProvidedSystem>,
    at: Option<Instant>,
    reason: Option<String>,
}

struct Body {
    name: String,
    program: String,
    args: Vec<String>,
}

enum Fail {
    Quiet,
    Log(&'static str),
}

#[derive(Clone, Copy)]
enum Node {
    Parent,
    Dir,
    File,
}

impl Node {
    fn symlink(self) -> &'static str {
        match self {
            Node::Parent => "parent is a symbolic link",
            Node::Dir => "directory is a symbolic link",
            Node::File => "file is a symbolic link",
        }
    }

    fn not_kind(self) -> &'static str {
        match self {
            Node::Parent => "parent is not a directory",
            Node::Dir => "directory is not a directory",
            Node::File => "file is not a regular file",
        }
    }

    fn other_owner(self) -> &'static str {
        match self {
            Node::Parent => "parent has another owner",
            Node::Dir => "directory has another owner",
            Node::File => "file has another owner",
        }
    }

    fn writable(self) -> &'static str {
        match self {
            Node::Parent => "parent is writable by group or others",
            Node::Dir => "directory is writable by group or others",
            Node::File => "file is writable by group or others",
        }
    }

    fn unopened(self) -> &'static str {
        match self {
            Node::Parent => "parent could not be opened",
            Node::Dir => "directory could not be opened",
            Node::File => "file could not be opened",
        }
    }

    fn unchecked(self) -> &'static str {
        match self {
            Node::Parent => "parent could not be checked",
            Node::Dir => "directory could not be checked",
            Node::File => "file could not be checked",
        }
    }
}

pub struct Providers {
    dir: PathBuf,
    owner: u32,
    seen: HashMap<String, Seen>,
    dir_reason: Option<String>,
}

impl Providers {
    /// `dir` is the folder of `*.toml` files. `owner` is the uid that must own
    /// that folder, its parent and each file. Outside tests this is
    /// `/etc/tuiui/systems.d` and `0`.
    pub fn new(dir: PathBuf, owner: u32) -> Self {
        Self {
            dir,
            owner,
            seen: HashMap::new(),
            dir_reason: None,
        }
    }

    /// Read the folder once. `run` executes one provider program and returns
    /// its stdout, or `None` when that fails. `now` decides whether a kept
    /// answer is still fresh.
    pub fn round(
        &mut self,
        now: Instant,
        run: &dyn Fn(&str, &[&str]) -> Option<String>,
    ) -> Vec<ProvidedList> {
        let dir = match self.open_dir() {
            Ok(dir) => dir,
            Err(Fail::Quiet) => {
                self.seen.clear();
                self.dir_reason = None;
                return Vec::new();
            }
            Err(Fail::Log(reason)) => {
                self.log_dir(reason);
                self.seen.clear();
                return Vec::new();
            }
        };
        let names = match list_toml(&dir) {
            Ok(names) => names,
            Err(reason) => {
                self.log_dir(reason);
                self.seen.clear();
                return Vec::new();
            }
        };
        // The names are already copied. Drop the listing handle before a
        // provider program runs, so a slow program does not pin it.
        drop(dir);
        self.dir_reason = None;
        self.seen.retain(|name, _| names.iter().any(|n| n == name));
        let mut out = Vec::new();
        for name in &names {
            if let Some(list) = self.one(name, now, run) {
                out.push(list);
            }
        }
        out
    }

    fn one(
        &mut self,
        name: &str,
        now: Instant,
        run: &dyn Fn(&str, &[&str]) -> Option<String>,
    ) -> Option<ProvidedList> {
        let text = match self.read_checked(name) {
            Ok(text) => text,
            Err(Fail::Quiet) => {
                self.seen.remove(name);
                return None;
            }
            Err(Fail::Log(reason)) => {
                self.reject(name, reason);
                return None;
            }
        };
        let body = match parse_provider(&text) {
            Ok(body) => body,
            Err(reason) => {
                self.reject(name, reason);
                return None;
            }
        };
        // A new text drops the previous systems before the program runs, so a
        // failure cannot keep an answer that belonged to the old text.
        let new_text = self
            .seen
            .get(name)
            .map(|seen| seen.text != text)
            .unwrap_or(true);
        if new_text {
            let seen = self.seen.entry(name.to_string()).or_default();
            seen.text = text.clone();
            seen.systems.clear();
            seen.at = None;
        }
        let args: Vec<&str> = body.args.iter().map(String::as_str).collect();
        let answer = run(&body.program, &args);
        if !self.second_matches(name, &text) {
            return None;
        }
        if let Some(systems) = answer.as_deref().and_then(parse_systems) {
            let seen = self.seen.entry(name.to_string()).or_default();
            seen.text = text;
            seen.systems = systems;
            seen.at = Some(now);
            seen.reason = None;
        } else {
            self.note_failed(name);
        }
        self.publish(name, &body.name, now)
    }

    /// Open, check and read again. The program may have changed the file, or
    /// the file may have been replaced, and then its answer does not count.
    fn second_matches(&mut self, name: &str, text: &str) -> bool {
        match self.read_checked(name) {
            Ok(again) if again == text => true,
            Ok(again) => {
                let seen = self.seen.entry(name.to_string()).or_default();
                seen.text = again;
                seen.systems.clear();
                seen.at = None;
                false
            }
            Err(Fail::Quiet) => {
                self.seen.remove(name);
                false
            }
            Err(Fail::Log(reason)) => {
                self.reject(name, reason);
                false
            }
        }
    }

    fn publish(&self, name: &str, provider: &str, now: Instant) -> Option<ProvidedList> {
        let seen = self.seen.get(name)?;
        let at = seen.at?;
        Some(ProvidedList {
            provider: provider.to_string(),
            fresh: now.saturating_duration_since(at) <= FRESH_FOR,
            systems: seen.systems.clone(),
        })
    }

    fn reject(&mut self, name: &str, reason: &str) {
        let seen = self.seen.entry(name.to_string()).or_default();
        seen.text.clear();
        seen.systems.clear();
        seen.at = None;
        if seen.reason.as_deref() != Some(reason) {
            crate::dbg_log(&format!("systems provider: {reason}"));
            seen.reason = Some(reason.to_string());
        }
    }

    fn note_failed(&mut self, name: &str) {
        const REASON: &str = "list failed";
        let seen = self.seen.entry(name.to_string()).or_default();
        if seen.reason.as_deref() != Some(REASON) {
            crate::dbg_log("systems provider: list failed");
            seen.reason = Some(REASON.to_string());
        }
    }

    fn log_dir(&mut self, reason: &str) {
        if self.dir_reason.as_deref() != Some(reason) {
            crate::dbg_log(&format!("systems provider: {reason}"));
            self.dir_reason = Some(reason.to_string());
        }
    }

    fn open_dir(&self) -> Result<OwnedFd, Fail> {
        let (parent_path, leaf) = split_dir(&self.dir)?;
        let parent = open_path(parent_path, Node::Parent)?;
        check_node(&fstat(&parent, Node::Parent)?, self.owner, Node::Parent)?;
        let dir = open_at(&parent, leaf, Node::Dir, true)?;
        check_node(&fstat(&dir, Node::Dir)?, self.owner, Node::Dir)?;
        Ok(dir)
    }

    fn read_checked(&self, file: &str) -> Result<String, Fail> {
        let dir = self.open_dir()?;
        let fd = open_at(&dir, OsStr::new(file), Node::File, false)?;
        let st = fstat(&fd, Node::File)?;
        check_node(&st, self.owner, Node::File)?;
        if st.st_size < 0 {
            return Err(Fail::Log("file could not be read"));
        }
        if st.st_size > MAX_BYTES as libc::off_t {
            return Err(Fail::Log("file is larger than 64 KiB"));
        }
        read_all(fd)
    }
}

fn split_dir(dir: &Path) -> Result<(&Path, &OsStr), Fail> {
    let Some(leaf) = dir.file_name() else {
        return Err(Fail::Log("directory could not be opened"));
    };
    let parent = match dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    Ok((parent, leaf))
}

fn c_os(text: &OsStr) -> Option<CString> {
    CString::new(text.as_bytes()).ok()
}

fn open_path(path: &Path, node: Node) -> Result<OwnedFd, Fail> {
    let Some(path) = c_os(path.as_os_str()) else {
        return Err(Fail::Log(node.unopened()));
    };
    // SAFETY: `path` is nul-terminated. O_NOFOLLOW refuses a symlink at the
    // last component. The descriptor is checked with fstat before it is used.
    let fd = unsafe { libc::open(path.as_ptr(), DIR_FLAGS) };
    take_fd(fd, node)
}

fn open_at(dir: &OwnedFd, name: &OsStr, node: Node, directory: bool) -> Result<OwnedFd, Fail> {
    let Some(name) = c_os(name) else {
        return Err(Fail::Log(node.unopened()));
    };
    let flags = if directory { DIR_FLAGS } else { FILE_FLAGS };
    // SAFETY: `dir` is an open directory. O_NOFOLLOW applies to `name`, so a
    // symlink is not followed. O_NONBLOCK keeps a pipe from blocking the open.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    take_fd(fd, node)
}

fn take_fd(fd: libc::c_int, node: Node) -> Result<OwnedFd, Fail> {
    if fd < 0 {
        return Err(from_open(Error::last_os_error(), node));
    }
    // SAFETY: `fd` is a new descriptor and nothing else owns it. OwnedFd closes it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn from_open(err: Error, node: Node) -> Fail {
    match err.raw_os_error() {
        Some(n) if n == libc::ENOENT => Fail::Quiet,
        Some(n) if n == libc::ELOOP => Fail::Log(node.symlink()),
        Some(n) if n == libc::ENOTDIR => Fail::Log(node.not_kind()),
        _ => Fail::Log(node.unopened()),
    }
}

fn fstat(fd: &OwnedFd, node: Node) -> Result<libc::stat, Fail> {
    // SAFETY: the stat is written by fstat before any field is read. On
    // failure the value is discarded.
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) };
    if rc != 0 {
        return Err(Fail::Log(node.unchecked()));
    }
    Ok(unsafe { st.assume_init() })
}

fn check_node(st: &libc::stat, owner: u32, node: Node) -> Result<(), Fail> {
    let kind = match node {
        Node::File => libc::S_IFREG,
        Node::Parent | Node::Dir => libc::S_IFDIR,
    };
    if (st.st_mode & libc::S_IFMT) != kind {
        return Err(Fail::Log(node.not_kind()));
    }
    if st.st_uid != owner {
        return Err(Fail::Log(node.other_owner()));
    }
    // Group-write is 0o020 and other-write is 0o002. The file type bits sit
    // above these, so the mask does not confuse a directory with a loose file.
    if (st.st_mode & 0o022 as libc::mode_t) != 0 {
        return Err(Fail::Log(node.writable()));
    }
    Ok(())
}

fn read_all(fd: OwnedFd) -> Result<String, Fail> {
    let mut file = File::from(fd);
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8 * 1024];
    loop {
        let n = match file.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(Fail::Log("file could not be read")),
        };
        if buf.len() + n > MAX_BYTES as usize {
            return Err(Fail::Log("file is larger than 64 KiB"));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    String::from_utf8(buf).map_err(|_| Fail::Log("file is not valid toml"))
}

struct DirGuard(*mut libc::DIR);

impl Drop for DirGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from fdopendir and has not been closed.
            unsafe { libc::closedir(self.0) };
            self.0 = std::ptr::null_mut();
        }
    }
}

fn list_toml(dir: &OwnedFd) -> Result<Vec<String>, &'static str> {
    // SAFETY: dup makes a descriptor fdopendir can take. On failure we close
    // that copy ourselves; on success closedir closes it.
    let dupfd = unsafe { libc::dup(dir.as_raw_fd()) };
    if dupfd < 0 {
        return Err("could not read the directory");
    }
    let dirp = unsafe { libc::fdopendir(dupfd) };
    if dirp.is_null() {
        unsafe { libc::close(dupfd) };
        return Err("could not read the directory");
    }
    let guard = DirGuard(dirp);
    let mut names = Vec::new();
    let ok = loop {
        clear_errno();
        // SAFETY: `guard.0` is a live DIR. The name is copied before the next
        // readdir, which is what invalidates it.
        let ent = unsafe { libc::readdir(guard.0) };
        if ent.is_null() {
            break read_errno() == 0;
        }
        // Copy the name out before the next readdir reuses the dirent.
        let owned = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes().to_vec() };
        if owned.starts_with(b".") || !owned.ends_with(b".toml") {
            continue;
        }
        if let Ok(name) = std::str::from_utf8(&owned) {
            names.push(name.to_string());
        }
    };
    if !ok {
        return Err("could not read the directory");
    }
    names.sort();
    names.truncate(MAX_FILES);
    Ok(names)
}

#[cfg(target_os = "linux")]
fn clear_errno() {
    // SAFETY: this is the calling thread's errno cell.
    unsafe { *libc::__errno_location() = 0 }
}

#[cfg(target_os = "linux")]
fn read_errno() -> i32 {
    unsafe { *libc::__errno_location() }
}

#[cfg(target_os = "macos")]
fn clear_errno() {
    // SAFETY: this is the calling thread's errno cell.
    unsafe { *libc::__error() = 0 }
}

#[cfg(target_os = "macos")]
fn read_errno() -> i32 {
    unsafe { *libc::__error() }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn clear_errno() {}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_errno() -> i32 {
    0
}

#[derive(Deserialize)]
struct ProviderFile {
    name: Option<String>,
    list: Option<Vec<String>>,
}

fn parse_provider(text: &str) -> Result<Body, &'static str> {
    let file: ProviderFile = toml::from_str(text).map_err(|_| "file is not valid toml")?;
    let name = clean(file.name.as_deref().unwrap_or(""), NAME_MAX);
    if name.is_empty() {
        return Err("name is empty");
    }
    let list = file.list.unwrap_or_default();
    let Some((program, args)) = list.split_first() else {
        return Err("list is empty");
    };
    if !program.starts_with('/') {
        return Err("program is not an absolute path");
    }
    Ok(Body {
        name,
        program: program.clone(),
        args: args.to_vec(),
    })
}

#[derive(Deserialize)]
struct RawSystem {
    id: String,
    name: String,
    kind: String,
    #[serde(default)]
    reachable: bool,
    #[serde(default, rename = "self")]
    this_one: bool,
}

fn parse_systems(text: &str) -> Option<Vec<ProvidedSystem>> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let serde_json::Value::Array(items) = value else {
        return None;
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        if out.len() >= MAX_SYSTEMS {
            break;
        }
        let Ok(raw) = serde_json::from_value::<RawSystem>(item) else {
            continue;
        };
        if raw.id.is_empty() || raw.id.len() > ID_MAX || raw.id.chars().any(char::is_control) {
            continue;
        }
        let name = clean(&raw.name, NAME_MAX);
        if name.is_empty() {
            continue;
        }
        if !seen.insert(raw.id.clone()) {
            continue;
        }
        out.push(ProvidedSystem {
            id: raw.id,
            name,
            kind: clean(&raw.kind, KIND_MAX),
            reachable: raw.reachable,
            this_one: raw.this_one,
        });
    }
    Some(out)
}

fn stripped(c: char) -> bool {
    c.is_control()
        || ('\u{200B}'..='\u{200F}').contains(&c)
        || ('\u{202A}'..='\u{202E}').contains(&c)
        || ('\u{2060}'..='\u{2069}').contains(&c)
        || c == '\u{FEFF}'
}

fn clean(text: &str, max_chars: usize) -> String {
    let kept: String = text.chars().filter(|c| !stripped(*c)).collect();
    kept.trim().chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    const GOOD: &str = "name = \"Box\"\nopen = \"later\"\nlist = [\"/bin/true\"]\n";

    fn uniq() -> u64 {
        static N: AtomicU64 = AtomicU64::new(0);
        N.fetch_add(1, Ordering::Relaxed)
    }

    fn uid() -> u32 {
        // SAFETY: getuid has no preconditions and cannot fail. Files created
        // here are owned by that same uid in a normal test run.
        unsafe { libc::getuid() }
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    struct Tree {
        root: PathBuf,
        dir: PathBuf,
    }

    impl Tree {
        fn bare() -> Self {
            let root = std::env::temp_dir().join(format!(
                "tuiui-systemsprov-{}-{}",
                std::process::id(),
                uniq()
            ));
            std::fs::create_dir_all(&root).unwrap();
            chmod(&root, 0o755);
            Self {
                root,
                dir: PathBuf::new(),
            }
        }

        fn fresh() -> Self {
            let mut tree = Self::bare();
            let parent = tree.root.join("parent");
            tree.dir = parent.join("d");
            std::fs::create_dir_all(&tree.dir).unwrap();
            chmod(&parent, 0o755);
            chmod(&tree.dir, 0o755);
            tree
        }

        fn write(&self, name: &str, text: &str) {
            let path = self.dir.join(name);
            std::fs::write(&path, text).unwrap();
            chmod(&path, 0o644);
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn silent(label: &str, dir: &Path, owner: u32, calls: &Cell<i32>) {
        let mut providers = Providers::new(dir.to_path_buf(), owner);
        let before = calls.get();
        let run = |_: &str, _: &[&str]| {
            calls.set(calls.get() + 1);
            None
        };
        assert!(providers.round(Instant::now(), &run).is_empty(), "{label}");
        assert_eq!(calls.get(), before, "{label}");
    }

    #[test]
    fn missing_or_empty_directory_runs_nothing() {
        let tree = Tree::fresh();
        let calls = Cell::new(0);
        let run = |_: &str, _: &[&str]| {
            calls.set(calls.get() + 1);
            None
        };
        let mut missing = Providers::new(tree.dir.join("nope"), uid());
        assert!(missing.round(Instant::now(), &run).is_empty());
        let mut empty = Providers::new(tree.dir.clone(), uid());
        assert!(empty.round(Instant::now(), &run).is_empty());
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn links_and_group_writable_and_other_owner_are_refused() {
        let calls = Cell::new(0);

        let file_link = Tree::fresh();
        file_link.write("body", GOOD);
        std::os::unix::fs::symlink(file_link.dir.join("body"), file_link.dir.join("a.toml"))
            .unwrap();
        silent("file link", &file_link.dir, uid(), &calls);

        let dir_link = Tree::fresh();
        let real = dir_link.dir.parent().unwrap().join("real");
        std::fs::create_dir(&real).unwrap();
        chmod(&real, 0o755);
        let real_file = real.join("a.toml");
        std::fs::write(&real_file, GOOD).unwrap();
        chmod(&real_file, 0o644);
        std::fs::remove_dir(&dir_link.dir).unwrap();
        std::os::unix::fs::symlink(&real, &dir_link.dir).unwrap();
        silent("directory link", &dir_link.dir, uid(), &calls);

        let parent_link = Tree::bare();
        let real_parent = parent_link.root.join("realparent");
        let real_dir = real_parent.join("d");
        std::fs::create_dir_all(&real_dir).unwrap();
        chmod(&real_parent, 0o755);
        chmod(&real_dir, 0o755);
        let real_file = real_dir.join("a.toml");
        std::fs::write(&real_file, GOOD).unwrap();
        chmod(&real_file, 0o644);
        std::os::unix::fs::symlink(&real_parent, parent_link.root.join("parent")).unwrap();
        let through = parent_link.root.join("parent").join("d");
        silent("parent link", &through, uid(), &calls);

        let file_loose = Tree::fresh();
        file_loose.write("a.toml", GOOD);
        chmod(&file_loose.dir.join("a.toml"), 0o664);
        silent("file group writable", &file_loose.dir, uid(), &calls);

        let dir_loose = Tree::fresh();
        dir_loose.write("a.toml", GOOD);
        chmod(&dir_loose.dir, 0o775);
        silent("directory group writable", &dir_loose.dir, uid(), &calls);

        let parent_loose = Tree::fresh();
        parent_loose.write("a.toml", GOOD);
        chmod(parent_loose.dir.parent().unwrap(), 0o775);
        silent("parent group writable", &parent_loose.dir, uid(), &calls);

        let other = Tree::fresh();
        other.write("a.toml", GOOD);
        silent("other owner", &other.dir, uid() + 1, &calls);
    }

    #[test]
    fn a_pipe_is_refused_without_blocking() {
        let tree = Tree::fresh();
        let path = tree.dir.join("a.toml");
        let c = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a file we are about to create under our temp directory.
        assert_eq!(
            unsafe { libc::mkfifo(c.as_ptr(), 0o644 as libc::mode_t) },
            0
        );
        chmod(&path, 0o644);
        let dir = tree.dir.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut providers = Providers::new(dir, uid());
            let calls = Cell::new(0);
            let run = |_: &str, _: &[&str]| {
                calls.set(calls.get() + 1);
                None
            };
            let got = providers.round(Instant::now(), &run);
            let _ = tx.send((got, calls.get()));
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok((got, calls)) => {
                assert!(got.is_empty());
                assert_eq!(calls, 0);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("opening a pipe must not block"),
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("pipe check stopped"),
        }
    }

    #[test]
    fn bad_list_or_name_is_refused() {
        let calls = Cell::new(0);
        let cases = [
            (
                "relative program",
                "name = \"Example\"\nlist = [\"example-systems\", \"list\"]\n",
            ),
            ("empty list", "name = \"Example\"\nlist = []\n"),
            ("without name", "list = [\"/bin/true\"]\n"),
            (
                "name cleans to empty",
                "name = \"\\u0007\"\nlist = [\"/bin/true\"]\n",
            ),
        ];
        for (label, text) in cases {
            let tree = Tree::fresh();
            tree.write("a.toml", text);
            silent(label, &tree.dir, uid(), &calls);
        }
    }

    #[test]
    fn a_file_changed_while_running_is_thrown_away() {
        let tree = Tree::fresh();
        let path = tree.dir.join("a.toml");
        tree.write("a.toml", GOOD);
        let mut providers = Providers::new(tree.dir.clone(), uid());
        let run = |_: &str, _: &[&str]| {
            std::fs::write(&path, "name = \"Other\"\nlist = [\"/bin/true\", \"no\"]\n").unwrap();
            chmod(&path, 0o644);
            Some(r#"[{"id":"a","name":"A","kind":"vm"}]"#.to_string())
        };
        assert!(providers.round(Instant::now(), &run).is_empty());
    }

    #[test]
    fn a_refused_replacement_drops_the_systems() {
        let tree = Tree::fresh();
        let path = tree.dir.join("a.toml");
        tree.write("a.toml", GOOD);
        let mut providers = Providers::new(tree.dir.clone(), uid());
        let calls = Cell::new(0);
        let run = |_: &str, _: &[&str]| {
            calls.set(calls.get() + 1);
            Some(r#"[{"id":"a","name":"A","kind":"vm"}]"#.to_string())
        };
        let now = Instant::now();
        let got = providers.round(now, &run);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].systems.len(), 1);
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("missing", &path).unwrap();
        assert!(providers.round(now, &run).is_empty());
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn a_failed_list_stays_fresh_for_90_seconds() {
        let tree = Tree::fresh();
        tree.write(
            "a.toml",
            "name = \"  Box  \"\nopen = \"later\"\nlist = [\"/bin/true\", \"list\"]\n",
        );
        let mut providers = Providers::new(tree.dir.clone(), uid());
        let phase = Cell::new(0);
        let answer = r#"[{"id":"a","name":"Alpha","kind":"vm","reachable":true}]"#;
        let run = |program: &str, args: &[&str]| {
            assert_eq!(program, "/bin/true");
            assert_eq!(args, ["list"]);
            let n = phase.get();
            phase.set(n + 1);
            match n {
                0 => None,
                1 => Some(answer.to_string()),
                2 => Some("nope".to_string()),
                _ => None,
            }
        };
        let start = Instant::now();
        assert!(
            providers.round(start, &run).is_empty(),
            "no good answer yet"
        );
        let first = providers.round(start, &run);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].provider, "Box");
        assert!(first[0].fresh);
        assert_eq!(first[0].systems.len(), 1);
        assert_eq!(first[0].systems[0].name, "Alpha");
        assert!(first[0].systems[0].reachable);
        assert!(!first[0].systems[0].this_one);
        let kept = providers.round(start, &run);
        assert_eq!(kept, first, "a non-array keeps the last good answer");
        let at_90 = providers.round(start + Duration::from_secs(90), &run);
        assert!(at_90[0].fresh);
        assert_eq!(at_90[0].systems, first[0].systems);
        let at_91 = providers.round(start + Duration::from_secs(91), &run);
        assert!(!at_91[0].fresh);
        assert_eq!(at_91[0].systems, first[0].systems);
    }

    #[test]
    fn answers_are_cleaned_and_capped() {
        let tree = Tree::fresh();
        let text = "name = \"  ab\u{202E}cd  \"\nlist = [\"/bin/true\"]\n";
        tree.write("a.toml", text);
        let cleaned = serde_json::Value::Array(vec![
            serde_json::json!({"id": "esc", "name": "a\u{1b}[2Jb\nc", "kind": "v\nm"}),
            serde_json::json!({"id": "bidi", "name": "ab\u{202E}cd", "kind": "k\u{202E}x"}),
            serde_json::json!({"id": "hide", "name": "a\u{200B}\u{200F}\u{202A}\u{2060}\u{2069}\u{FEFF}b", "kind": "z"}),
            serde_json::json!({"id": "long", "name": "n".repeat(60), "kind": "k".repeat(20)}),
            serde_json::json!({"id": "pad", "name": "  padded  ", "kind": "  host  "}),
            serde_json::json!({"id": "hair", "name": "a\u{200A}b", "kind": "k"}),
            serde_json::json!({"id": "dup", "name": "First", "kind": "a"}),
            serde_json::json!({"id": "dup", "name": "Second", "kind": "b"}),
            serde_json::json!({"id": "gone", "kind": "vm"}),
            serde_json::json!({"id": "blank", "name": "\n\u{202E}  ", "kind": "vm"}),
            serde_json::json!({"id": "", "name": "No", "kind": "vm"}),
            serde_json::json!({"id": "i".repeat(129), "name": "Too", "kind": "vm"}),
            serde_json::json!({"id": "bad\nid", "name": "X", "kind": "vm"}),
            serde_json::json!(1),
            serde_json::json!({"id": "def", "name": "Def", "kind": "vm"}),
            serde_json::json!({"id": "me", "name": "Me", "kind": "host", "reachable": true, "self": true}),
        ])
        .to_string();
        let many = serde_json::Value::Array(
            (0..300)
                .map(|i| serde_json::json!({"id": i.to_string(), "name": format!("n{i}"), "kind": "vm"}))
                .collect(),
        )
        .to_string();
        let calls = Cell::new(0);
        let run = |_: &str, _: &[&str]| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                Some(cleaned.clone())
            } else {
                Some(many.clone())
            }
        };
        let mut providers = Providers::new(tree.dir.clone(), uid());
        let now = Instant::now();
        let got = providers.round(now, &run);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].provider, "abcd");
        assert_eq!(
            got[0].systems,
            vec![
                sys("esc", "a[2Jbc", "vm", false, false),
                sys("bidi", "abcd", "kx", false, false),
                sys("hide", "ab", "z", false, false),
                sys("long", &"n".repeat(40), &"k".repeat(12), false, false),
                sys("pad", "padded", "host", false, false),
                sys("hair", "a\u{200A}b", "k", false, false),
                sys("dup", "First", "a", false, false),
                sys("def", "Def", "vm", false, false),
                sys("me", "Me", "host", true, true),
            ]
        );
        let capped = providers.round(now, &run);
        assert_eq!(capped[0].systems.len(), 200);
        assert_eq!(capped[0].systems[0].id, "0");
        assert_eq!(capped[0].systems[199].id, "199");
        assert!(capped[0].systems.iter().all(|s| s.id != "200"));
    }

    fn sys(id: &str, name: &str, kind: &str, reachable: bool, this_one: bool) -> ProvidedSystem {
        ProvidedSystem {
            id: id.to_string(),
            name: name.to_string(),
            kind: kind.to_string(),
            reachable,
            this_one,
        }
    }

    #[test]
    fn a_real_program_is_run_capped() {
        let tree = Tree::fresh();
        let script = tree.root.join("list.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n[ \"$1\" = list ] || exit 1\nprintf '%s\\n' '[{\"id\":\"h\",\"name\":\"Host\",\"kind\":\"host\",\"reachable\":true,\"self\":true}]'\n",
        )
        .unwrap();
        chmod(&script, 0o755);
        let program = script.to_str().unwrap();
        let mut quoted = String::from("\"");
        for c in program.chars() {
            if c == '\\' || c == '"' {
                quoted.push('\\');
            }
            quoted.push(c);
        }
        quoted.push('"');
        tree.write(
            "a.toml",
            &format!("name = \"Local\"\nlist = [{quoted}, \"list\"]\n"),
        );
        let mut providers = Providers::new(tree.dir.clone(), uid());
        let got = providers.round(Instant::now(), &|program, args| {
            crate::system::run_capped(program, args, 3)
        });
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].provider, "Local");
        assert!(got[0].fresh);
        assert_eq!(got[0].systems, vec![sys("h", "Host", "host", true, true)]);
    }
}
