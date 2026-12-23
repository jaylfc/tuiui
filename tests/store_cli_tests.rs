//! `tuiui store list|install` as another program calls it, and the launcher of
//! a machine where an installer used a folder of its own.
//!
//! No installer is run here: that is `.github/workflows/store-check.yml`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A home folder of its own, removed again.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Home {
        let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        Home(d)
    }

    fn program(&self, path: &str, script: &str) -> PathBuf {
        let p = self.0.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// `tuiui <args>` with nothing but this home's `bin` on `$PATH`.
    fn tuiui(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tuiui"))
            .arg("--instance")
            .arg(self.0.join("inst"))
            .args(args)
            .env("HOME", &self.0)
            .env("PATH", self.0.join("bin"))
            .env_remove("XDG_DATA_HOME")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// The same as root, or `None` where this test cannot become it: a user
    /// namespace, so nothing outside this home is at stake. The real root of
    /// Linux and macOS is tried in store-check.yml.
    fn as_root(&self, args: &[&str]) -> Option<Output> {
        let root = |c: &str| Command::new("unshare").args(["-r", c]).stdin(Stdio::null()).output();
        root("true").ok().filter(|o| o.status.success())?;
        let o = Command::new("unshare")
            .args(["-r", env!("CARGO_BIN_EXE_tuiui"), "--instance"])
            .arg(self.0.join("inst"))
            .args(args)
            .env("HOME", &self.0)
            .env("PATH", format!("{}:/usr/bin:/bin", self.0.join("bin").display()))
            .env_remove("XDG_DATA_HOME")
            .stdin(Stdio::null())
            .output();
        Some(o.unwrap())
    }

    fn list(&self, args: &[&str]) -> serde_json::Value {
        let o = self.tuiui(&[&["store", "list", "--json"], args].concat());
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout).unwrap()
    }

    /// The last event of an install, and the exit code.
    fn install(&self, id: &str) -> (serde_json::Value, i32) {
        let o = self.tuiui(&["store", "install", id, "--json"]);
        let out = String::from_utf8(o.stdout).unwrap();
        (serde_json::from_str(out.lines().last().unwrap()).unwrap(), o.status.code().unwrap())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn app<'a>(list: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    list["apps"].as_array().unwrap().iter().find(|a| a["id"] == id).unwrap()
}

#[test]
fn the_list_says_what_is_there_and_what_can_be_installed() {
    let h = Home::new("list");
    h.program(".opencode/bin/opencode", "echo 'opencode v1.2.3'");
    // Another program of the same name: named, never run.
    h.program("bin/kilo", "touch \"$HOME/was-run\"; echo 9.9.9");
    let l = h.list(&[]);
    assert_eq!(l["schema"], 1);
    assert_eq!(l["apps"].as_array().unwrap().len(), 14);
    let o = app(&l, "opencode");
    assert_eq!(o["installed"], true);
    assert_eq!(o["version"], "1.2.3");
    assert_eq!(o["path"], h.0.join(".opencode/bin/opencode").to_str().unwrap());
    let k = app(&l, "kilo-code");
    assert!(k["installed"].is_null());
    assert!(k["version"].is_null());
    assert!(!h.0.join("was-run").exists());
    assert_eq!(app(&l, "codex")["installed"], false);
    assert_eq!(app(&l, "codex")["installable"], false);
    assert_eq!(app(&l, "codex")["why_not"], "needs Node.js with npm");
    assert_eq!(app(&l, "devin")["why_not"], "needs curl");
    assert_eq!(h.list(&["--category", "ai"])["apps"].as_array().unwrap().len(), 14);
    assert_eq!(h.list(&["--category", "Games"])["apps"].as_array().unwrap().len(), 0);
}

#[test]
fn an_old_node_is_named_before_the_install() {
    let h = Home::new("node");
    h.program("bin/npm", "echo should not run >&2; exit 1");
    h.program("bin/node", "echo v20.1.0");
    let l = h.list(&[]);
    assert_eq!(app(&l, "pi")["why_not"], "needs Node.js 22.19 or newer, this is 20.1");
    assert_eq!(app(&l, "codex")["installable"], true);
}

#[test]
fn an_install_that_cannot_start_says_why() {
    let h = Home::new("refused");
    let (e, code) = h.install("nope; touch x");
    assert_eq!((e["result"].as_str(), e["error"]["code"].as_str(), code), (Some("failed"), Some("unknown_id"), 1));
    let (e, code) = h.install("devin");
    assert_eq!((e["error"]["code"].as_str(), e["error"]["text"].as_str(), code), (Some("not_installable"), Some("needs curl"), 1));
    h.program(".opencode/bin/opencode", "echo 1.2.3");
    let (e, code) = h.install("opencode");
    assert_eq!((e["result"].as_str(), e["version"].as_str(), code), (Some("already"), Some("1.2.3"), 0));
    assert!(e["error"].is_null());
    assert_eq!(h.tuiui(&["store", "install"]).status.code(), Some(2));
    assert_eq!(h.tuiui(&["store", "install", "a", "b"]).status.code(), Some(2));
    assert_eq!(h.tuiui(&["store"]).status.code(), Some(2));
}

/// The whole way with a stand-in for npm: an npm folder we may not use, so the
/// home folder; `start`, the output, `end`; a second one at the same time is
/// refused.
#[test]
fn npm_installs_into_the_home_folder_and_one_at_a_time() {
    let h = Home::new("npm");
    for tool in ["mkdir", "ln", "chmod", "sleep", "touch"] {
        let real = ["/bin", "/usr/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| p.exists()).unwrap();
        std::os::unix::fs::symlink(real, h.0.join("bin").join(tool)).unwrap();
    }
    h.program("bin/node", "echo v22.19.0");
    h.program(
        "bin/npm",
        r#"[ "$1" = prefix ] && { echo /nonexistent; exit; }
echo "npm $*"
touch "$HOME/started"
sleep 1
d="$HOME/.local/lib/node_modules/@openai/codex/bin"
mkdir -p "$d" "$HOME/.local/bin"
echo '#!/bin/sh
echo codex-cli 0.1.2' > "$d/codex.js"
chmod +x "$d/codex.js"
ln -s "$d/codex.js" "$HOME/.local/bin/codex""#,
    );
    let first = std::thread::scope(|s| {
        let first = s.spawn(|| h.tuiui(&["store", "install", "codex", "--json"]));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !h.0.join("started").exists() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let (e, code) = h.install("pi");
        assert_eq!((e["error"]["code"].as_str(), code), (Some("busy"), 1));
        first.join().unwrap()
    });
    let out = String::from_utf8(first.stdout).unwrap();
    let events: Vec<serde_json::Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let prefix = format!("npm install -g --no-fund --no-audit --prefix {}/.local -- @openai/codex", h.0.display());
    assert_eq!(events[0]["event"], "start");
    assert_eq!(events[0]["command"], prefix.as_str());
    assert_eq!(events[1], serde_json::json!({"event": "output", "text": prefix}));
    let end = events.last().unwrap();
    assert_eq!((end["event"].as_str(), end["result"].as_str(), end["version"].as_str()), (Some("end"), Some("installed"), Some("0.1.2")));
    assert_eq!(end["path"], h.0.join(".local/bin/codex").to_str().unwrap());
    assert!(first.status.success());
}

/// Hermes' command is a small script of its own at a place that proves
/// nothing; it names the program it starts.
#[test]
fn a_command_that_is_a_script_is_known_by_what_it_starts() {
    let h = Home::new("script");
    h.program(".local/bin/hermes", "touch \"$HOME/was-run\"; echo 9.9.9");
    assert!(app(&h.list(&[]), "hermes")["installed"].is_null());
    assert!(!h.0.join("was-run").exists());
    let real = h.program(".hermes/hermes-agent/.hermes/bin/hermes", "printf 'Hermes 1.0.8.\\nRun it\\n'");
    h.program(".local/bin/hermes", &format!("exec {} \"$@\"", real.display()));
    let l = h.list(&[]);
    assert_eq!(app(&l, "hermes")["installed"], true);
    assert_eq!(app(&l, "hermes")["version"], "1.0.8");
}

/// Devin's installer ends with a sign-in, which nobody can do here: installed
/// all the same. Any other installer that fails has failed.
#[test]
fn a_sign_in_at_the_end_of_an_installer_is_not_a_failure() {
    let h = Home::new("sign-in");
    for tool in ["mkdir", "ln", "chmod", "bash", "cat"] {
        let real = ["/bin", "/usr/bin"].iter().map(|d| Path::new(d).join(tool)).find(|p| p.exists()).unwrap();
        std::os::unix::fs::symlink(real, h.0.join("bin").join(tool)).unwrap();
    }
    // A stand-in for curl: the "installer" is the file `vendor`.
    h.program("bin/curl", "while [ \"$1\" != -o ]; do shift; done; cat \"$HOME/vendor\" > \"$2\"");
    std::fs::write(h.0.join("vendor"), "echo Error: no network; exit 1\n").unwrap();
    let (e, code) = h.install("devin");
    assert_eq!((e["error"]["code"].as_str(), code), (Some("command_failed"), 1), "{e}");

    let puts = |at: &str| {
        format!(
            "d=\"$HOME/{at}\"; mkdir -p \"$d\"; printf '#!/bin/sh\\necho 1.2.3\\n' > \"$d/prog\"; chmod +x \"$d/prog\"; mkdir -p \"$HOME/.local/bin\"\n"
        )
    };
    let devin = puts(".local/share/devin/cli/_versions/1") + "ln -s \"$d/prog\" \"$HOME/.local/bin/devin\"; echo Error: Login canceled; exit 1\n";
    std::fs::write(h.0.join("vendor"), devin).unwrap();
    let (e, code) = h.install("devin");
    assert_eq!((e["result"].as_str(), e["version"].as_str(), code), (Some("installed"), Some("1.2.3"), 0), "{e}");

    let amp = puts(".amp/bin") + "ln -s \"$d/prog\" \"$HOME/.local/bin/amp\"; exit 1\n";
    std::fs::write(h.0.join("vendor"), amp).unwrap();
    let (e, code) = h.install("amp-code");
    assert_eq!((e["error"]["code"].as_str(), code), (Some("command_failed"), 1), "{e}");
}

fn last(o: &Output) -> serde_json::Value {
    serde_json::from_str(String::from_utf8_lossy(&o.stdout).lines().last().unwrap()).unwrap()
}

/// Root is refused before anything is downloaded, unless the caller insists.
#[test]
fn root_is_refused_unless_allowed() {
    let h = Home::new("root");
    h.program("bin/curl", "echo x > \"$HOME/asked\"; exit 7");
    let Some(o) = h.as_root(&["store", "install", "devin", "--json"]) else {
        return eprintln!("skipped: no user namespaces here");
    };
    assert_eq!((last(&o)["error"]["code"].as_str(), o.status.code()), (Some("root"), Some(1)));
    let left: Vec<_> = std::fs::read_dir(&h.0).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["bin"], "nothing of root's stays in the home folder");

    let devin = |args: &[&str]| {
        let l = last(&h.as_root(&[&["store", "list", "--json"], args].concat()).unwrap());
        let a = app(&l, "devin");
        (a["installable"].as_bool().unwrap(), a["why_not"].as_str().unwrap_or("").to_string())
    };
    let (can, why) = devin(&[]);
    assert!(!can && why.contains("--allow-root"), "{why}");
    assert_eq!(devin(&["--allow-root"]), (true, String::new()));

    // Nor is a program from the home folder started to ask for its version.
    h.program(".opencode/bin/opencode", "echo x > \"$HOME/was-run\"; echo 1.2.3");
    let l = last(&h.as_root(&["store", "list", "--json"]).unwrap());
    assert_eq!((&app(&l, "opencode")["installed"], &app(&l, "opencode")["version"]), (&true.into(), &serde_json::Value::Null));
    let o = last(&h.as_root(&["store", "install", "opencode", "--json"]).unwrap());
    assert_eq!((o["result"].as_str(), o["version"].is_null()), (Some("already"), true));
    assert!(!h.0.join("was-run").exists());
    let l = last(&h.as_root(&["store", "list", "--json", "--allow-root"]).unwrap());
    assert_eq!(app(&l, "opencode")["version"], "1.2.3");

    let o = h.as_root(&["store", "install", "devin", "--json", "--allow-root"]).unwrap();
    assert_eq!(last(&o)["error"]["code"], "command_failed");
    assert!(h.0.join("asked").exists());
}

/// A program the installer would write over is left alone; one of the same name
/// elsewhere does not matter.
#[test]
fn another_program_is_not_replaced() {
    let h = Home::new("other");
    std::os::unix::fs::symlink("/bin/bash", h.0.join("bin/bash")).unwrap();
    h.program("bin/curl", "echo x > \"$HOME/asked\"; exit 7");
    h.program("bin/grok", "echo elsewhere");
    let (e, _) = h.install("grok-build");
    assert_eq!(e["error"]["code"], "command_failed", "{e}");
    assert!(h.0.join("asked").exists());
    std::fs::remove_file(h.0.join("asked")).unwrap();

    for at in [".grok/bin/grok", ".local/bin/grok"] {
        let other = h.program(at, "echo mine");
        let (e, code) = h.install("grok-build");
        assert_eq!((e["error"]["code"].as_str(), code), (Some("other_program"), 1), "{e}");
        assert!(e["error"]["text"].as_str().unwrap().contains(other.to_str().unwrap()), "{e}");
        assert_eq!(app(&h.list(&[]), "grok-build")["installable"], false);
        assert!(!h.0.join("asked").exists());
        std::fs::remove_file(other).unwrap();
    }
}

/// Empty and relative entries of `$PATH` name the caller's current folder. No
/// program from there is found or run, also not by what the installer starts.
#[test]
fn the_current_folder_decides_nothing() {
    let h = Home::new("relative");
    for p in ["curl", "bash", "npm", "node", "codex"] {
        h.program(&format!("here/{p}"), "echo x > \"$HOME/was-run\"");
        h.program(&format!("here/sub/{p}"), "echo x > \"$HOME/was-run\"");
    }
    let run = |path: String, args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_tuiui"))
            .arg("--instance")
            .arg(h.0.join("inst"))
            .args(args)
            .current_dir(h.0.join("here"))
            .env("HOME", &h.0)
            .env("PATH", path)
            .env("TMPDIR", ".")
            .env_remove("XDG_DATA_HOME")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        last(&o)
    };
    let l = run("::.:sub".into(), &["store", "list", "--json"]);
    assert_eq!(app(&l, "codex")["installed"], false);
    assert_eq!(app(&l, "codex")["why_not"], "needs Node.js with npm");
    assert_eq!(app(&l, "devin")["why_not"], "needs curl");

    // The installer's own search path.
    std::os::unix::fs::symlink("/bin/bash", h.0.join("bin/bash")).unwrap();
    std::os::unix::fs::symlink("/bin/cat", h.0.join("bin/cat")).unwrap();
    h.program("bin/curl", "while [ \"$1\" != -o ]; do shift; done; printf 'echo \"$PATH\" > \"$HOME/path\"' > \"$2\"");
    let e = run(format!(":.:sub:{}", h.0.join("bin").display()), &["store", "install", "devin", "--json"]);
    assert_eq!(e["error"]["code"], "not_found_after", "{e}");
    let path = std::fs::read_to_string(h.0.join("path")).unwrap();
    assert!(path.trim().split(':').all(|d| d.starts_with('/')), "{path}");

    // npm is a script that looks for `node` itself, before the installer runs.
    h.program("bin/node", "echo v22.19.0");
    std::fs::write(h.0.join("bin/npm"), "#!/usr/bin/env node\n").unwrap();
    std::fs::set_permissions(h.0.join("bin/npm"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = run(format!(":.:sub:{}", h.0.join("bin").display()), &["store", "install", "codex", "--json"]);
    assert_eq!(e["error"]["code"], "not_found_after", "{e}");
    assert!(!h.0.join("was-run").exists());
}
