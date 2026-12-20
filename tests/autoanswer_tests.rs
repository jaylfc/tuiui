//! `tuiui launch --answer` (tsk-x47vbs): the daemon answers a confirmation
//! prompt with no client attached, and an attached client's frame loop answers
//! it too. Every CLI command names its own instance directory; nothing here
//! looks in a shared directory for a host.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// One private root holding HOME, TMPDIR and the instance directory, so no
/// command here can look anywhere shared.
struct Root {
    dir: PathBuf,
    user: String,
}

impl Root {
    fn new(tag: &str) -> Root {
        use std::os::unix::fs::PermissionsExt;
        let user = format!("an{}{}", std::process::id(), tag);
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("answ-{user}"));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["home", "tmp", "inst"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            std::fs::set_permissions(dir.join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Root { dir, user }
    }

    fn inst(&self) -> PathBuf {
        self.dir.join("inst")
    }

    /// Run `tuiui --instance <root>/inst <args>` with HOME and TMPDIR inside
    /// the root.
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tuiui"))
            .arg("--instance")
            .arg(self.inst())
            .args(args)
            .env("HOME", self.dir.join("home"))
            .env("TMPDIR", self.dir.join("tmp"))
            .env("USER", &self.user)
            .env_remove("XDG_RUNTIME_DIR")
            .output()
            .expect("run tuiui")
    }

    fn answer_file(&self) -> PathBuf {
        self.dir.join("answer.hex")
    }

    /// Wait for the fixture's answer file; returns its contents or "".
    fn wait_answer(&self, secs: u64) -> String {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if let Ok(s) = std::fs::read_to_string(self.answer_file()) {
                return s;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        String::new()
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = self.run(&["kill"]);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A prompt that starts on "No" and prints, as hex, the bytes it reads:
/// `Down Enter` must arrive as `1b420d`.
fn write_fixture(root: &Root) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = root.dir.join("prompt.sh");
    std::fs::write(
        &path,
        "#!/bin/sh\n\
         printf 'Proceed with the delete?\\n'\n\
         printf '  \\342\\235\\256 No\\n'\n\
         printf '    Yes\\n'\n\
         dd bs=1 count=3 2>/dev/null | od -An -tx1 | tr -d ' \\n' > answer.hex\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The daemon must answer an unattended launch: no client ever attaches, the
/// idle loop steps the rules.
#[test]
fn an_unattended_launch_answers_the_prompt() {
    let root = Root::new("a1");
    let fixture = write_fixture(&root);
    let start = root.run(&["start"]);
    assert!(start.status.success(), "start failed: {}", String::from_utf8_lossy(&start.stderr));
    let launch = root.run(&[
        "launch",
        "--name",
        "probe",
        "--cwd",
        root.dir.to_str().unwrap(),
        "--answer",
        "Yes=Down Enter",
        fixture.to_str().unwrap(),
    ]);
    assert!(
        launch.status.success(),
        "launch failed ({}): {}",
        launch.status,
        String::from_utf8_lossy(&launch.stderr)
    );
    // Down (\x1b[B) then Enter (\r), answered with no client attached.
    assert_eq!(root.wait_answer(20), "1b420d", "the prompt was not answered");
}