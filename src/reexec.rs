//! Whether a client that outlived a `tuiui reload` should replace itself with
//! the file it was started from. Pure decisions only: `main` does the stat, the
//! byte comparison, the probe and the exec.

/// What tells one file at a path from another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
}

impl Identity {
    pub fn of(m: &std::fs::Metadata) -> Identity {
        use std::os::unix::fs::MetadataExt;
        Identity { dev: m.dev(), ino: m.ino(), size: m.size(), mtime: m.mtime(), mtime_nsec: m.mtime_nsec() }
    }
}

/// What is at the remembered path now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The program this process runs.
    Same,
    /// Another file.
    Other,
    /// Nothing that can be read.
    Missing,
}

/// `then` is the identity at start, `now` the one after the reload.
/// `same_bytes` says whether the file equals the running program; it is only
/// asked when the identity changed.
pub fn decide(then: Identity, now: Option<Identity>, same_bytes: impl FnOnce() -> bool) -> Decision {
    match now {
        None => Decision::Missing,
        Some(now) if now == then || same_bytes() => Decision::Same,
        Some(_) => Decision::Other,
    }
}

/// Arguments that ask another build for its version. `instance` is given only
/// when this command line named one, so that a build which does not know
/// `--instance` fails here and not after the exec.
pub fn probe_args(instance: Option<&str>) -> Vec<&str> {
    match instance {
        Some(dir) => vec!["--instance", dir, "version"],
        None => vec!["version"],
    }
}

/// Whether the probe's output (`None`: it failed or timed out) is a tuiui's.
pub fn probe_ok(output: Option<&str>) -> bool {
    output.is_some_and(|o| o.starts_with("tuiui "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: Identity = Identity { dev: 1, ino: 2, size: 3, mtime: 4, mtime_nsec: 5 };

    #[test]
    fn unchanged_identity_is_same_without_reading() {
        let d = decide(ID, Some(ID), || panic!("an unchanged file must not be read"));
        assert_eq!(d, Decision::Same);
    }

    #[test]
    fn each_changed_field_is_other() {
        for now in [
            Identity { dev: 9, ..ID },
            Identity { ino: 9, ..ID },
            Identity { size: 9, ..ID },
            Identity { mtime: 9, ..ID },
            Identity { mtime_nsec: 9, ..ID },
        ] {
            assert_eq!(decide(ID, Some(now), || false), Decision::Other, "{now:?}");
        }
    }

    #[test]
    fn a_new_file_with_the_running_bytes_is_same() {
        assert_eq!(decide(ID, Some(Identity { ino: 9, ..ID }), || true), Decision::Same);
    }

    #[test]
    fn no_file_is_missing() {
        assert_eq!(decide(ID, None, || false), Decision::Missing);
    }

    #[test]
    fn probe_names_the_instance_only_when_given() {
        assert_eq!(probe_args(None), ["version"]);
        assert_eq!(probe_args(Some("/d")), ["--instance", "/d", "version"]);
    }

    #[test]
    fn probe_accepts_only_a_tuiui_answer() {
        assert!(probe_ok(Some("tuiui 9.9.9\n")));
        assert!(!probe_ok(Some("something else")));
        assert!(!probe_ok(Some("")));
        assert!(!probe_ok(None));
    }
}
