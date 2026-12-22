//! "Places": an optional hook for opening apps somewhere other than this
//! machine. tuiui does no discovery, transport or auth itself; two configured
//! commands do it (`places_command` lists places, `remote_launch` is the argv
//! template that runs a command in one). Both are off while unset.

use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct Place {
    pub id: String,
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub reachable: bool,
}

/// Parse the places list: a JSON array. Entries that do not parse are skipped;
/// anything that is not a JSON array at the top level is an error.
pub fn parse_places(json: &str) -> Result<Vec<Place>, String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("places output is not valid JSON: {e}"))?;
    let serde_json::Value::Array(items) = v else {
        return Err("places output must be a JSON array".into());
    };
    Ok(items
        .into_iter()
        .filter_map(|item| serde_json::from_value::<Place>(item).ok())
        .collect())
}

/// Run the configured list command (argv, no shell) and parse its output.
pub fn fetch_places(cmd: &[String]) -> Result<Vec<Place>, String> {
    let Some((program, rest)) = cmd.split_first() else {
        return Err("places_command is empty".into());
    };
    let args: Vec<&str> = rest.iter().map(String::as_str).collect();
    crate::dbg_log(&format!("places: running {program}, {} arguments", args.len()));
    let Some(out) = crate::system::run_capped(program, &args, 3) else {
        let msg = format!("`{program}` failed, timed out, or printed non-UTF-8 output");
        crate::dbg_log(&format!("places: {msg}"));
        return Err(msg);
    };
    match parse_places(&out) {
        Ok(p) => {
            crate::dbg_log(&format!("places: {} place(s)", p.len()));
            Ok(p)
        }
        Err(e) => {
            crate::dbg_log(&format!("places: {e}"));
            Err(e)
        }
    }
}

/// Build the argv that runs `cmd args...` in `place` from the `remote_launch`
/// template. `{place}` is replaced inside every template element; the command
/// and its args are appended unchanged. None for an empty template, a
/// template whose program contains `{place}`, or an unusable place id
/// (empty, control characters, `/` or `..`).
pub fn remote_argv(
    template: &[String],
    place: &str,
    cmd: &str,
    args: &[String],
) -> Option<(String, Vec<String>)> {
    if place.is_empty()
        || place.chars().any(|c| c.is_control())
        || place.contains('/')
        || place.contains("..")
    {
        return None;
    }
    let (first, rest) = template.split_first()?;
    // The place id fills arguments only, never the program that runs.
    if first.contains("{place}") {
        return None;
    }
    let sub = |t: &String| t.replace("{place}", place);
    let mut out: Vec<String> = rest.iter().map(sub).collect();
    out.push(cmd.to_string());
    out.extend(args.iter().cloned());
    Some((sub(first), out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_valid_array_with_all_fields() {
        let j = r#"[{"id":"group:dev-apps","name":"Dev apps","kind":"group","location":"node-a","reachable":true},
                    {"id":"host","name":"This machine","kind":"host","location":"local","reachable":false}]"#;
        let p = parse_places(j).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(
            p[0],
            Place {
                id: "group:dev-apps".into(),
                name: "Dev apps".into(),
                kind: "group".into(),
                location: "node-a".into(),
                reachable: true
            }
        );
        assert!(!p[1].reachable);
    }

    #[test]
    fn skips_malformed_entries_and_defaults_optional_fields() {
        let j = r#"[{"id":"a","name":"A","kind":"vm"}, {"nope":1}, 7, {"id":"b","name":"B","kind":"agent","reachable":true}]"#;
        let p = parse_places(j).unwrap();
        assert_eq!(p.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(p[0].location, "");
        assert!(!p[0].reachable);
    }

    #[test]
    fn top_level_garbage_is_err() {
        assert!(parse_places("not json").is_err());
        assert!(parse_places("{\"id\":\"x\"}").is_err());
        assert!(parse_places("").is_err());
    }

    #[test]
    fn remote_argv_substitutes_and_appends() {
        let t = s(&["taos", "term", "open", "--place", "{place}", "--"]);
        let (prog, args) = remote_argv(&t, "vm:web", "htop", &s(&["-d", "5"])).unwrap();
        assert_eq!(prog, "taos");
        assert_eq!(args, s(&["term", "open", "--place", "vm:web", "--", "htop", "-d", "5"]));
    }

    #[test]
    fn remote_argv_substitutes_inside_elements() {
        let t = s(&["run", "--place={place}"]);
        let (prog, args) = remote_argv(&t, "host", "ls", &[]).unwrap();
        assert_eq!(prog, "run");
        assert_eq!(args, s(&["--place=host", "ls"]));
    }

    #[test]
    fn remote_argv_refuses_place_in_the_program() {
        // A place id must never choose which binary runs.
        let t = s(&["run-{place}", "--"]);
        assert!(remote_argv(&t, "host", "ls", &[]).is_none());
    }

    #[test]
    fn remote_argv_empty_template_is_none() {
        assert!(remote_argv(&[], "host", "ls", &[]).is_none());
    }

    #[test]
    fn remote_argv_rejects_bad_place_ids() {
        let t = s(&["x", "{place}"]);
        assert!(remote_argv(&t, "", "ls", &[]).is_none());
        assert!(remote_argv(&t, "a\0b", "ls", &[]).is_none());
        assert!(remote_argv(&t, "a\nb", "ls", &[]).is_none());
        assert!(remote_argv(&t, "a\rb", "ls", &[]).is_none());
        assert!(remote_argv(&t, "a\x1bb", "ls", &[]).is_none());
        assert!(remote_argv(&t, "a\x7fb", "ls", &[]).is_none());
        assert!(remote_argv(&t, "../etc", "ls", &[]).is_none());
        assert!(remote_argv(&t, "a/b", "ls", &[]).is_none());
        // Ordinary ids from the places list stay valid.
        assert!(remote_argv(&t, "group:dev-apps", "ls", &[]).is_some());
        assert!(remote_argv(&t, "vm:build-01", "ls", &[]).is_some());
    }

    #[test]
    fn fetch_runs_a_real_script() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("tuiui-places-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("places.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho '[{\"id\":\"host\",\"name\":\"Host\",\"kind\":\"host\",\"location\":\"here\",\"reachable\":true}]'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let got = fetch_places(&[script.to_string_lossy().into_owned()]);
        std::fs::remove_file(&script).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        let p = got.unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].id, "host");
        assert!(p[0].reachable);
    }

    #[test]
    fn fetch_empty_cmd_and_missing_program_are_err() {
        assert!(fetch_places(&[]).is_err());
        assert!(fetch_places(&s(&["/nonexistent/tuiui-places-nope"])).is_err());
    }
}
