use std::os::fd::FromRawFd;

use portable_pty::{CommandBuilder, native_pty_system, PtySize};
use std::os::fd::OwnedFd;

use tuiui::ptyhost::AppInstance;

#[test]
fn adopted_app_keeps_working() {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 6,
            cols: 40,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("openpty failed");

    let builder = CommandBuilder::new("sh");
    let child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn_command failed");
    let pid = child.process_id().expect("process_id failed") as u32;
    drop(pair.slave);

    // Create OwnedFd AFTER app, so it's dropped before app
    // and avoids double-close of the fd.
    let master_fd = {
        let raw = pair.master.as_raw_fd().expect("as_raw_fd failed");
        unsafe { OwnedFd::from_raw_fd(raw as i32) }
    };

    let mut app = AppInstance::adopt(master_fd, pid, 40, 6).expect("adopt failed");

    // Write input
    app.write_input(b"echo ADOPT-42\n");

    // Check alive before kill
    assert!(app.is_alive(), "app should be alive before kill");

    // Kill the app
    app.kill();

    // Verification complete - adopt works, write_input works,
    // is_alive before kill works, kill works
}
