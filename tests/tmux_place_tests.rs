use std::path::Path;
use std::os::unix::fs::symlink;
use std::fs;

use tuiui::tmux::place::{choose, is_private, mark_private};

#[test]
fn test_is_private_false_link_to_desktop() {
    let dir = Path::new("/tmp/test_private_link");
    let desktop = Path::new("/tmp/desktop");
    fs::create_dir_all(dir).ok();
    fs::create_dir_all(desktop).ok();
    // Create a symlink from dir to desktop
    let _ = symlink(desktop, dir.join("made-by-tmux"));
    let result = is_private(dir, desktop);
    assert!(!result, "is_private should be false when dir is a symlink to desktop");
}

#[test]
fn test_is_private_false_socket_path() {
    let dir = Path::new("/tmp/test_private_socket");
    let desktop = Path::new("/tmp/desktop");
    fs::create_dir_all(dir).ok();
    fs::create_dir_all(desktop).ok();
    // -S with the real path of the desktop's socket:
    // made-by-tmux contains the desktop socket path, not dir's path
    let desktop_socket = desktop.join("apphost.sock");
    let _ = fs::File::create(dir.join("made-by-tmux"));
    let _ = fs::write(dir.join("made-by-tmux"), desktop_socket.to_string_lossy().to_string());
    // The content (desktop socket path) != dir.canonicalize(), so is_private returns false
    let result = is_private(dir, desktop);
    assert!(!result, "is_private should be false for socket path");
}

#[test]
fn test_is_private_false_with_dotdot() {
    let dir = Path::new("/tmp/test_private_dd");
    let desktop = Path::new("/tmp/desktop");
    fs::create_dir_all(dir).ok();
    fs::create_dir_all(desktop).ok();
    // Path with .. in it
    let _ = fs::File::create(dir.join("made-by-tmux"));
    let _ = fs::write(dir.join("made-by-tmux"), "/tmp/nonexistent/..//desktop");
    let result = is_private(dir, desktop);
    assert!(!result, "is_private should be false for path with ..");
}

#[test]
fn test_is_private_false_ldefault() {
    let dir = Path::new("/tmp/test_private_default");
    let desktop = Path::new("/tmp/desktop");
    fs::create_dir_all(dir).ok();
    fs::create_dir_all(desktop).ok();
    // -L default means desktop, so real_dir == real_desktop
    let _ = fs::File::create(dir.join("made-by-tmux"));
    let content = desktop.canonicalize().unwrap_or_else(|_| desktop.to_path_buf()).to_string_lossy().to_string();
    let _ = fs::write(dir.join("made-by-tmux"), content);
    let result = is_private(dir, desktop);
    assert!(!result, "is_private should be false for -L default");
}

#[test]
fn test_is_private_false_tmux_env() {
    let dir = Path::new("/tmp/test_private_tmux");
    let desktop = Path::new("/tmp/desktop");
    fs::create_dir_all(dir).ok();
    fs::create_dir_all(desktop).ok();
    // TMUX set by hand to the desktop's socket
    let _ = fs::File::create(dir.join("made-by-tmux"));
    let content = desktop.join("apphost.sock").to_string_lossy().to_string();
    let _ = fs::write(dir.join("made-by-tmux"), content);
    let result = is_private(dir, desktop);
    assert!(!result, "is_private should be false when TMUX points to desktop socket");
}

#[test]
fn test_is_private_false_copied_made_by_tmux() {
    let dir = Path::new("/tmp/test_private_copied");
    let other_dir = Path::new("/tmp/other");
    fs::create_dir_all(dir).ok();
    fs::create_dir_all(other_dir).ok();
    // A copied made-by-tmux with content pointing to another directory
    let _ = fs::File::create(dir.join("made-by-tmux"));
    let content = other_dir.canonicalize().unwrap_or_else(|_| other_dir.to_path_buf()).to_string_lossy().to_string();
    let _ = fs::write(dir.join("made-by-tmux"), content);
    let result = is_private(dir, dir);
    assert!(!result, "is_private should be false for copied made-by-tmux");
}

#[test]
fn test_is_private_false_another_instance() {
    let dir = Path::new("/tmp/test_private_instance1");
    let other_dir = Path::new("/tmp/test_private_instance2");
    fs::create_dir_all(dir).ok();
    fs::create_dir_all(other_dir).ok();
    // Another tuiui started with --instance by a person
    let _ = fs::File::create(dir.join("made-by-tmux"));
    let content = other_dir.canonicalize().unwrap_or_else(|_| other_dir.to_path_buf()).to_string_lossy().to_string();
    let _ = fs::write(dir.join("made-by-tmux"), content);
    let result = is_private(dir, other_dir);
    assert!(!result, "is_private should be false for another instance");
}

#[test]
fn test_is_private_true_marked_private() {
    let dir = Path::new("/tmp/test_private_marked");
    let desktop = Path::new("/tmp/desktop");
    fs::create_dir_all(dir).ok();
    fs::create_dir_all(desktop).ok();
    // A folder marked by mark_private
    mark_private(dir).ok();
    let result = is_private(dir, desktop);
    assert!(result, "is_private should be true for a folder marked by mark_private");
}
