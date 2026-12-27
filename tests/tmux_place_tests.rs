//! The place tests of the card: `choose` over real files, `mark_private` and
//! `is_private`, and the search for the real tmux. Every folder is a new one
//! under `CARGO_TARGET_TMPDIR`; nothing is fixed in `/tmp`, and no step of the
//! preparation may be `.ok()`ed, so a setup that fails is a failure, not a
//! silent pass.

use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

use tuiui::tmux::place::{choose, find_tmux, is_private, mark_private, own_program};

/// A new folder of its own, empty, for one test.
fn fresh(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(&base).expect("target tmpdir");
    let dir = base.join(format!("cucjoy-place-{tag}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("make folder");
    dir
}

fn desktop_of(root: &Path) -> PathBuf {
    let desktop = root.join("desk");
    fs::create_dir_all(&desktop).expect("make desktop");
    desktop
}

// ---------------------------------------------------------------- choose (C)

#[test]
fn choose_s_existing_socket_is_a_real_tmux() {
    let root = fresh("s-socket");
    let desktop = desktop_of(&root);
    let sock = root.join("real.sock");
    // A real socket, made with UnixListener in the test's own folder.
    let listener = UnixListener::bind(&sock).expect("bind socket");
    let place = choose(None, Some(sock.to_str().expect("utf8")), None, &desktop).expect("choose");
    assert_eq!(place.kind, tuiui::tmux::place::PlaceKind::RealTmux(sock.clone()));
    assert_eq!(place.dir, sock);
    drop(listener);
}

#[test]
fn choose_s_missing_path_is_the_folder_path_tuiui() {
    let root = fresh("s-missing");
    let desktop = desktop_of(&root);
    let sock = root.join("gone.sock");
    // not there: the folder PATH.tuiui, appended to the path.
    let place = choose(None, Some(sock.to_str().expect("utf8")), None, &desktop).expect("choose");
    assert_eq!(place.dir, PathBuf::from(format!("{}.tuiui", sock.display())));
    assert_eq!(place.kind, tuiui::tmux::place::PlaceKind::Named);
}

#[test]
fn choose_s_plain_file_is_the_folder_path_tuiui() {
    let root = fresh("s-file");
    let desktop = desktop_of(&root);
    let file = root.join("plain");
    fs::write(&file, b"x").expect("write file");
    let place = choose(None, Some(file.to_str().expect("utf8")), None, &desktop).expect("choose");
    assert_eq!(place.dir, PathBuf::from(format!("{}.tuiui", file.display())));
    assert_eq!(place.kind, tuiui::tmux::place::PlaceKind::Named);
}

#[test]
fn choose_s_apphost_sock_of_the_desktop_is_desktop() {
    let root = fresh("s-apphost");
    let desktop = desktop_of(&root);
    let sock = desktop.join("apphost.sock");
    let place = choose(None, Some(sock.to_str().expect("utf8")), None, &desktop).expect("choose");
    assert_eq!(place.dir, desktop);
    assert_eq!(place.kind, tuiui::tmux::place::PlaceKind::Desktop);
}

#[test]
fn choose_s_apphost_sock_elsewhere_is_named() {
    let root = fresh("s-apphost-other");
    let desktop = desktop_of(&root);
    let other = root.join("other");
    fs::create_dir_all(&other).expect("make other");
    let sock = other.join("apphost.sock");
    let place = choose(None, Some(sock.to_str().expect("utf8")), None, &desktop).expect("choose");
    assert_eq!(place.dir, other);
    assert_eq!(place.kind, tuiui::tmux::place::PlaceKind::Named);
}

#[test]
fn choose_l_default_is_desktop() {
    let root = fresh("l-default");
    let desktop = desktop_of(&root);
    let place = choose(Some("default"), None, None, &desktop).expect("choose");
    assert_eq!(place.dir, desktop);
    assert_eq!(place.kind, tuiui::tmux::place::PlaceKind::Desktop);
}

#[test]
fn choose_l_name_is_beside_the_desktop() {
    let root = fresh("l-name");
    let desktop = desktop_of(&root);
    let place = choose(Some("work"), None, None, &desktop).expect("choose");
    // beside the desktop's folder: root/tmux-work, not inside root/desk.
    assert_eq!(place.dir, root.join("tmux-work"));
    assert_eq!(place.kind, tuiui::tmux::place::PlaceKind::Named);
}

#[test]
fn choose_tmux_apphost_sock_is_the_folder_it_stands_in() {
    let root = fresh("tmux-apphost");
    let desktop = desktop_of(&root);
    let sock = desktop.join("apphost.sock");
    let place =
        choose(None, None, Some(&format!("{},1,0", sock.display())), &desktop).expect("choose");
    assert_eq!(place.dir, desktop);
    assert_eq!(place.kind, tuiui::tmux::place::PlaceKind::Desktop);
}

#[test]
fn choose_tmux_other_is_real_tmux() {
    let root = fresh("tmux-other");
    let desktop = desktop_of(&root);
    let place = choose(None, None, Some("/x/tmux-1,0"), &desktop).expect("choose");
    assert_eq!(
        place.kind,
        tuiui::tmux::place::PlaceKind::RealTmux(PathBuf::from("/x/tmux-1"))
    );
}

#[test]
fn choose_tmux_empty_is_as_if_not_set() {
    let root = fresh("tmux-empty");
    let desktop = desktop_of(&root);
    let place = choose(None, None, Some(""), &desktop).expect("choose");
    assert_eq!(place.dir, desktop);
    assert_eq!(place.kind, tuiui::tmux::place::PlaceKind::Desktop);
}

#[test]
fn choose_s_wins_over_l_wins_over_tmux() {
    let root = fresh("order");
    let desktop = desktop_of(&root);
    let s_sock = desktop.join("apphost.sock");
    // -S beats -L and TMUX.
    let place = choose(
        Some("work"),
        Some(s_sock.to_str().expect("utf8")),
        Some("/x/tmux-1,0"),
        &desktop,
    )
    .expect("choose");
    assert_eq!(place.dir, desktop);
    assert_eq!(place.kind, tuiui::tmux::place::PlaceKind::Desktop);
    // -L beats TMUX.
    let place = choose(Some("work"), None, Some("/x/tmux-1,0"), &desktop).expect("choose");
    assert_eq!(place.dir, root.join("tmux-work"));
}

// ------------------------------------------------- mark_private / is_private

#[test]
fn is_private_true_for_a_new_folder_after_mark_private() {
    let root = fresh("private-true");
    let desktop = desktop_of(&root);
    let dir = root.join("app");
    fs::create_dir_all(&dir).expect("make app");
    mark_private(&dir).expect("mark");
    assert!(is_private(&dir, &desktop), "a marked folder is private");
}

#[test]
fn mark_private_twice_is_an_error_and_the_file_is_unchanged() {
    let root = fresh("private-twice");
    let desktop = desktop_of(&root);
    let _ = desktop;
    let dir = root.join("app");
    fs::create_dir_all(&dir).expect("make app");
    mark_private(&dir).expect("first mark");
    let marker = dir.join("made-by-tmux");
    let before = fs::read_to_string(&marker).expect("read marker");
    let meta_before = fs::metadata(&marker).expect("meta before");
    // the second mark is an error.
    assert!(mark_private(&dir).is_err(), "second mark is an error");
    // the file is unchanged.
    let after = fs::read_to_string(&marker).expect("read marker after");
    let meta_after = fs::metadata(&marker).expect("meta after");
    assert_eq!(before, after);
    assert_eq!(meta_before.len(), meta_after.len());
}

#[test]
fn is_private_false_when_dir_is_a_link_to_the_desktop() {
    let root = fresh("private-link");
    let desktop = desktop_of(&root);
    let link = root.join("link");
    symlink(&desktop, &link).expect("make link");
    // marking through the link writes the desktop's real path.
    mark_private(&link).expect("mark through link");
    assert!(!is_private(&link, &desktop), "a link to the desktop is not private");
}

#[test]
fn is_private_false_for_the_folder_choose_gives_for_s_apphost_sock() {
    let root = fresh("private-s-apphost");
    let desktop = desktop_of(&root);
    let sock = desktop.join("apphost.sock");
    let place = choose(None, Some(sock.to_str().expect("utf8")), None, &desktop).expect("choose");
    // marked, so that only the check for the desktop can say no.
    mark_private(&desktop).expect("mark desktop");
    assert!(!is_private(&place.dir, &desktop));
}

#[test]
fn is_private_false_for_a_folder_reached_with_dotdot() {
    let root = fresh("private-dotdot");
    let desktop = desktop_of(&root);
    // the desktop's own folder, reached with `..`, marked: still the desktop.
    let via = desktop.join("..").join(desktop.file_name().expect("name"));
    mark_private(&desktop).expect("mark desktop");
    let place = choose(None, Some(via.join("apphost.sock").to_str().expect("utf8")), None, &desktop)
        .expect("choose");
    assert_eq!(place.kind, tuiui::tmux::place::PlaceKind::Desktop);
    assert!(!is_private(&place.dir, &desktop));
}

#[test]
fn is_private_false_for_l_default() {
    let root = fresh("private-l-default");
    let desktop = desktop_of(&root);
    let place = choose(Some("default"), None, None, &desktop).expect("choose");
    // -L default is the desktop: not private, also when marked.
    mark_private(&desktop).expect("mark desktop");
    assert!(!is_private(&place.dir, &desktop));
}

#[test]
fn is_private_false_for_tmux_apphost_sock() {
    let root = fresh("private-tmux");
    let desktop = desktop_of(&root);
    let sock = desktop.join("apphost.sock");
    let place =
        choose(None, None, Some(&format!("{},1,0", sock.display())), &desktop).expect("choose");
    // TMUX pointing at the desktop's socket: not private, also when marked.
    mark_private(&desktop).expect("mark desktop");
    assert!(!is_private(&place.dir, &desktop));
}

#[test]
fn is_private_false_for_a_copied_marker() {
    let root = fresh("private-copied");
    let desktop = desktop_of(&root);
    let a = root.join("a");
    let b = root.join("b");
    fs::create_dir_all(&a).expect("make a");
    fs::create_dir_all(&b).expect("make b");
    mark_private(&a).expect("mark a");
    // the marker of a copied to b: it holds a's path, not b's.
    fs::copy(a.join("made-by-tmux"), b.join("made-by-tmux")).expect("copy marker");
    assert!(!is_private(&b, &desktop), "a copied marker is not private");
}

#[test]
fn is_private_false_for_a_folder_without_a_marker() {
    let root = fresh("private-none");
    let desktop = desktop_of(&root);
    let dir = root.join("app");
    fs::create_dir_all(&dir).expect("make app");
    assert!(!is_private(&dir, &desktop), "no marker is not private");
}

#[test]
fn is_private_false_when_the_marker_is_a_link() {
    let root = fresh("private-marker-link");
    let desktop = desktop_of(&root);
    let dir = root.join("app");
    let real_marker = root.join("real-marker");
    fs::create_dir_all(&dir).expect("make app");
    fs::create_dir_all(&desktop).expect("make desktop");
    // a correct marker, then the folder's marker is a link to it.
    fs::write(&real_marker, dir.canonicalize().expect("real dir").to_string_lossy().as_bytes())
        .expect("write real marker");
    symlink(&real_marker, dir.join("made-by-tmux")).expect("link marker");
    // O_NOFOLLOW refuses the link: not private.
    assert!(!is_private(&dir, &desktop), "a marker that is a link is not private");
}

#[test]
fn is_private_false_for_the_desktop_marked_private() {
    let root = fresh("private-desktop");
    let desktop = desktop_of(&root);
    mark_private(&desktop).expect("mark desktop");
    // the desktop's own folder, even marked, is not private: it is the desktop.
    assert!(!is_private(&desktop, &desktop));
}

// ------------------------------------------------------------- find_tmux (E)

#[test]
fn find_tmux_skips_a_file_that_may_not_be_executed() {
    let root = fresh("tmux-noexec");
    let dir = root.join("bin");
    fs::create_dir_all(&dir).expect("make bin");
    let tmux = dir.join("tmux");
    fs::write(&tmux, b"#!/bin/sh\n").expect("write tmux");
    fs::set_permissions(&tmux, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    let own = root.join("own");
    fs::write(&own, b"x").expect("write own");
    fs::set_permissions(&own, fs::Permissions::from_mode(0o755)).expect("chmod own");
    let path = std::ffi::OsString::from(dir.to_string_lossy().to_string());
    assert!(find_tmux(&path, &own).is_none(), "a file with no exec bit is skipped");
}

#[test]
fn find_tmux_skips_a_link_to_the_own_program() {
    let root = fresh("tmux-selflink");
    let dir = root.join("bin");
    fs::create_dir_all(&dir).expect("make bin");
    // the own program is this test binary; a link to it is not a real tmux.
    let own = std::env::current_exe().expect("current exe");
    symlink(&own, dir.join("tmux")).expect("link to own");
    let path = std::ffi::OsString::from(dir.to_string_lossy().to_string());
    assert!(
        find_tmux(&path, &own).is_none(),
        "a link to the own program is skipped"
    );
}

#[test]
fn find_tmux_finds_a_real_executable() {
    let root = fresh("tmux-real");
    let dir = root.join("bin");
    fs::create_dir_all(&dir).expect("make bin");
    let tmux = dir.join("tmux");
    fs::write(&tmux, b"#!/bin/sh\nexit 0\n").expect("write tmux");
    fs::set_permissions(&tmux, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    let own = root.join("own");
    fs::write(&own, b"x").expect("write own");
    fs::set_permissions(&own, fs::Permissions::from_mode(0o755)).expect("chmod own");
    let path = std::ffi::OsString::from(dir.to_string_lossy().to_string());
    let found = find_tmux(&path, &own).expect("find tmux");
    assert_eq!(found, tmux);
}

#[test]
fn find_tmux_takes_the_first_match_on_the_path() {
    let root = fresh("tmux-order");
    let first = root.join("first");
    let second = root.join("second");
    fs::create_dir_all(&first).expect("make first");
    fs::create_dir_all(&second).expect("make second");
    let tmux2 = second.join("tmux");
    fs::write(&tmux2, b"#!/bin/sh\n").expect("write tmux2");
    fs::set_permissions(&tmux2, fs::Permissions::from_mode(0o755)).expect("chmod");
    // the first folder has a tmux that may not be executed, the second one can.
    let tmux1 = first.join("tmux");
    fs::write(&tmux1, b"#!/bin/sh\n").expect("write tmux1");
    fs::set_permissions(&tmux1, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    let own = root.join("own");
    fs::write(&own, b"x").expect("write own");
    fs::set_permissions(&own, fs::Permissions::from_mode(0o755)).expect("chmod own");
    let path = std::ffi::OsString::from(format!("{}:{}", first.display(), second.display()));
    let found = find_tmux(&path, &own).expect("find tmux");
    assert_eq!(found, tmux2, "the first folder is skipped, the second answers");
}

#[test]
fn find_tmux_finds_nothing_when_the_own_program_cannot_be_read() {
    let root = fresh("tmux-no-own");
    let tmux = root.join("tmux");
    fs::write(&tmux, b"#!/bin/sh\n").expect("write tmux");
    fs::set_permissions(&tmux, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    let path = root.clone().into_os_string();
    assert!(find_tmux(&path, &root.join("gone")).is_none());
}

#[test]
fn own_program_is_the_file_that_runs() {
    let own = fs::metadata(own_program().expect("own program")).expect("stat own program");
    let exe = fs::metadata(std::env::current_exe().expect("current exe")).expect("stat exe");
    assert_eq!((own.dev(), own.ino()), (exe.dev(), exe.ino()));
}

/// An update puts a new file in the place of a program that still runs. Its
/// path is then gone, `/proc/<pid>/exe` still leads to the file itself: the
/// search goes on, and still knows the old file.
#[cfg(target_os = "linux")]
#[test]
fn find_tmux_works_after_the_own_program_was_replaced() {
    let root = fresh("tmux-replaced");
    let (first, second) = (root.join("first"), root.join("second"));
    fs::create_dir_all(&first).expect("make first");
    fs::create_dir_all(&second).expect("make second");
    let own = root.join("own");
    fs::copy("/bin/sleep", &own).expect("copy sleep");
    // the old file under the name tmux, and a real one after it.
    fs::hard_link(&own, first.join("tmux")).expect("link old file");
    let real = second.join("tmux");
    fs::write(&real, b"#!/bin/sh\n").expect("write tmux");
    fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    let mut child = std::process::Command::new(&own).arg("60").spawn().expect("start own");
    let new = root.join("new");
    fs::write(&new, b"new").expect("write new");
    fs::rename(&new, &own).expect("replace own");
    let exe = PathBuf::from(format!("/proc/{}/exe", child.id()));
    let shown = fs::read_link(&exe).expect("read exe link");
    let path = std::env::join_paths([&first, &second]).expect("join path");
    let found = find_tmux(&path, &exe);
    child.kill().expect("stop own");
    child.wait().expect("wait for own");
    assert!(shown.to_string_lossy().ends_with(" (deleted)"), "the path is gone: {shown:?}");
    assert_eq!(found, Some(real));
    assert_eq!(own_program(), Some(PathBuf::from("/proc/self/exe")));
}

/// An empty entry on PATH is the current folder. The answer must hold a `/`:
/// a bare `tmux` would be looked up on PATH again when it is started, and
/// could then be this program.
#[test]
fn find_tmux_in_the_current_folder_is_not_a_bare_name() {
    let root = fresh("tmux-empty-entry");
    let tmux = root.join("tmux");
    fs::write(&tmux, b"#!/bin/sh\n").expect("write tmux");
    fs::set_permissions(&tmux, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    let own = root.join("own");
    fs::write(&own, b"x").expect("write own");
    // Every other test here uses whole paths, so this disturbs none of them.
    std::env::set_current_dir(&root).expect("enter folder");
    let found = find_tmux(&std::ffi::OsString::from(":/nowhere"), &own).expect("find tmux");
    assert_eq!(found, Path::new("./tmux"));
    assert!(found.as_os_str().to_string_lossy().contains('/'));
}

/// Mode 0645: others may start it, its owner may not. The later one is taken.
#[test]
fn find_tmux_skips_a_file_only_others_may_execute() {
    if unsafe { libc::geteuid() } == 0 {
        return; // root may start a file with any execute bit
    }
    let root = fresh("tmux-others-only");
    let mut dirs = Vec::new();
    for (name, mode) in [("first", 0o645), ("second", 0o755)] {
        let dir = root.join(name);
        fs::create_dir_all(&dir).expect("make folder");
        fs::write(dir.join("tmux"), b"#!/bin/sh\n").expect("write tmux");
        fs::set_permissions(dir.join("tmux"), fs::Permissions::from_mode(mode)).expect("chmod");
        dirs.push(dir);
    }
    let own = root.join("own");
    fs::write(&own, b"x").expect("write own");
    let path = std::env::join_paths(&dirs).expect("path");
    assert_eq!(find_tmux(&path, &own), Some(dirs[1].join("tmux")));
}
