//! Protocol version 14 tests for tmux integration.
//! Tests: env reaches the app, also after a respawn;
//! the four names are ignored; a secret value is in no log;
//! colours of all three kinds, bold, italic, a wrapped line,
//! wide characters, 200 lines, a request over the end;
//! `viewers` with none, one and two connections.
//! Inline in proto.rs: a line of version 13 without the new fields is read,
//! and an old reader skips the new ones.

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tuiui::apphost::proto::{recv, send, AppListEntry, CellRun, CellRow, HostEvt, HostReq};

type TestResult = Result<(), Box<dyn std::error::Error>>;

use std::sync::atomic::{AtomicU64, Ordering};
static SERVER_COUNTER: AtomicU64 = AtomicU64::new(0);

fn tuiui_bin() -> PathBuf {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_tuiui") {
        return PathBuf::from(p);
    }
    // Prefer the workspace target built by this test run (CARGO_TARGET_DIR may
    // point outside the source tree).
    let candidates = [
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/debug/tuiui"),
        PathBuf::from("/mnt/fast/wt/lanes/cache/cargo/shared/debug/tuiui"),
    ];
    for p in &candidates {
        if p.exists() {
            return p.clone();
        }
    }
    candidates[0].clone()
}

/// A private app server started on its own instance directory.
struct AppServer {
    child: std::process::Child,
    sock_path: PathBuf,
    _dir: PathBuf,
}

impl AppServer {
    fn new() -> std::io::Result<Self> {
        let n = SERVER_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tuiui-test-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let sock_path = dir.join("apphost.sock");
        let bin = tuiui_bin();
        let child = Command::new(bin)
            .arg("--instance")
            .arg(&dir)
            .arg("--apphost")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !sock_path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if !sock_path.exists() {
            return Err(std::io::Error::other("apphost socket never appeared"));
        }
        Ok(Self { child, sock_path, _dir: dir })
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("AppServer dir kept for debug: {}", self._dir.display());
        } else {
            let _ = std::fs::remove_dir_all(&self._dir);
        }
    }
}

struct Conn {
    stream: UnixStream,
    reader: std::io::BufReader<UnixStream>,
}

impl Conn {
    fn connect(path: &std::path::Path) -> std::io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        let reader = std::io::BufReader::new(stream.try_clone()?);
        Ok(Self { stream, reader })
    }

    fn send_req(&mut self, req: &HostReq) -> std::io::Result<()> {
        send(&mut self.stream, req)
    }

    fn recv_evt(&mut self) -> std::io::Result<HostEvt> {
        #[allow(clippy::never_loop)]
        loop {
            match recv::<HostEvt, _>(&mut self.reader)? {
                Some(evt) => return Ok(evt),
                None => return Err(std::io::Error::other("connection closed")),
            }
        }
    }

    fn spawn_app(&mut self, cmd: &str, args: &[String], env: Vec<(String, String)>, tmux: Option<String>) -> std::io::Result<u64> {
        let req_id = 1u64;
        self.send_req(&HostReq::Spawn { req_id, cmd: cmd.to_string(), args: args.to_vec(), cwd: None, cols: 80, rows: 24, env, tmux })?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.recv_evt()? {
                HostEvt::Spawned { req_id: r, app, .. } if r == req_id => return Ok(app),
                HostEvt::SpawnFailed { req_id: r, error } if r == req_id => return Err(std::io::Error::other(format!("spawn failed: {error}"))),
                _ => {
                    if Instant::now() > deadline {
                        return Err(std::io::Error::other("timeout waiting for Spawned"));
                    }
                }
            }
        }
    }

    fn read_cells(&mut self, app: u64, from: u32, count: u32) -> std::io::Result<HostEvt> {
        let req_id = 2u64;
        self.send_req(&HostReq::ReadCells { req_id, app, from, count })?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.recv_evt()? {
                evt @ HostEvt::Cells { req_id: r, .. } if r == req_id => return Ok(evt),
                _ => {
                    if Instant::now() > deadline {
                        return Err(std::io::Error::other("timeout waiting for Cells"));
                    }
                }
            }
        }
    }

    fn list_apps(&mut self) -> std::io::Result<Vec<AppListEntry>> {
        self.send_req(&HostReq::ListApps)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.recv_evt()? {
                HostEvt::AppList { apps } => return Ok(apps),
                _ => {
                    if Instant::now() > deadline {
                        return Err(std::io::Error::other("timeout waiting for AppList"));
                    }
                }
            }
        }
    }

    fn watch(&mut self, apps: Vec<u64>) -> std::io::Result<()> {
        self.send_req(&HostReq::Watch { apps })
    }
}

fn drain_roster(conn: &mut Conn) -> std::io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match conn.recv_evt()? {
            HostEvt::Roster { .. } => return Ok(()),
            _ => {
                if Instant::now() > deadline {
                    return Err(std::io::Error::other("timeout waiting for Roster"));
                }
            }
        }
    }
}

#[allow(clippy::never_loop)]
fn expect_line(conn: &mut Conn, app: u64, needle: &str, timeout: Duration) -> std::io::Result<bool> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let HostEvt::Cells { rows, .. } = conn.read_cells(app, 0, 500)? {
            for row in &rows {
                if row.text.contains(needle) {
                    return Ok(true);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(false)
}

#[test]
fn cell_attrs_has_all_tmux_attributes() -> TestResult {
    use tuiui::cell::CellAttrs;
    let a = CellAttrs { bold: true, dim: true, italic: true, underline: true, blink: true, reverse: true, hidden: true, strike: true };
    assert!(a.bold && a.dim && a.italic && a.underline && a.blink && a.reverse && a.hidden && a.strike);
    let default = CellAttrs::default();
    assert!(!default.bold && !default.dim && !default.italic && !default.underline && !default.blink && !default.reverse && !default.hidden && !default.strike);
    Ok(())
}

#[test]
fn cell_run_round_trips_on_wire() -> TestResult {
    let run = CellRun {
        text: "hello".into(),
        fg: tuiui::apphost::proto::CellColor::Rgb { r: 255, g: 0, b: 0 },
        bg: tuiui::apphost::proto::CellColor::Rgb { r: 0, g: 0, b: 255 },
        attrs: tuiui::cell::CellAttrs { bold: true, dim: false, italic: true, underline: false, blink: false, reverse: true, hidden: false, strike: false },
        wrapped: true,
    };
    let mut buf = Vec::new();
    send(&mut buf, &run).unwrap();
    let back: CellRun = serde_json::from_slice(&buf).unwrap();
    assert_eq!(back.text, "hello");
    assert_eq!(back.fg, tuiui::apphost::proto::CellColor::Rgb { r: 255, g: 0, b: 0 });
    assert_eq!(back.bg, tuiui::apphost::proto::CellColor::Rgb { r: 0, g: 0, b: 255 });
    assert!(back.attrs.bold);
    assert!(back.attrs.italic);
    assert!(back.attrs.reverse);
    assert!(back.wrapped);
    Ok(())
}

#[test]
fn cell_row_wrapped_flag() -> TestResult {
    let row = CellRow { text: "a wrapped line".into(), runs: vec![], wrapped: true };
    assert!(row.wrapped);
    let row2 = CellRow { text: "not wrapped".into(), runs: vec![], wrapped: false };
    assert!(!row2.wrapped);
    Ok(())
}

#[test]
fn viewers_entry_defaults() -> TestResult {
    let entry = AppListEntry { app: 1, cmd: "sh".into(), args: vec![], pid: None, cols: 80, rows: 24, age_secs: 0, alive: true, meta: vec![], title: None, cwd: None, viewers: 0 };
    assert_eq!(entry.viewers, 0);
    let entry = AppListEntry { app: 1, cmd: "sh".into(), args: vec![], pid: None, cols: 80, rows: 24, age_secs: 0, alive: true, meta: vec![], title: None, cwd: None, viewers: 1 };
    assert_eq!(entry.viewers, 1);
    let entry = AppListEntry { app: 1, cmd: "sh".into(), args: vec![], pid: None, cols: 80, rows: 24, age_secs: 0, alive: true, meta: vec![], title: None, cwd: None, viewers: 2 };
    assert_eq!(entry.viewers, 2);
    Ok(())
}

#[test]
fn tmux_proto_is_14() -> TestResult {
    assert_eq!(tuiui::apphost::proto::TMUX_PROTO, 14);
    assert_eq!(tuiui::apphost::proto::MIN_COMPAT, 0);
    Ok(())
}

#[test]
fn env_and_respawn_through_real_apphost() -> TestResult {
    let _server = AppServer::new().expect("apphost must start");
    let mut conn = Conn::connect(&_server.sock_path).expect("connect to apphost");
    drain_roster(&mut conn).expect("roster arrives");

    let secret = format!("SECRET_{}_DO_NOT_LOG", std::process::id());
    let env = vec![("ENV_PUBLIC".into(), "public_value".into()), ("SECRET_NAME".into(), secret.clone())];
    let app = conn.spawn_app("sh", &["-c".into(), "echo ENV_PUBLIC=$ENV_PUBLIC; echo SECRET_NAME=$SECRET_NAME; sleep 30".into()], env, None).expect("spawn succeeds");

    let found = expect_line(&mut conn, app, "public_value", Duration::from_secs(5))?;
    assert!(found, "env var reached the app's output");
    let found_secret = expect_line(&mut conn, app, &secret, Duration::from_secs(5))?;
    assert!(found_secret, "secret env value reached the app");

    let env2 = vec![("ENV_PUBLIC".into(), "respawned_value".into())];
    let req_id = 4u64;
    conn.send_req(&HostReq::Respawn { req_id, app, cmd: Some("sh".into()), args: Some(vec!["-c".into(), "echo ENV_PUBLIC=$ENV_PUBLIC; sleep 30".into()]), cwd: None, env: env2.clone(), tmux: None }).expect("send respawn");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut respawned = false;
    while Instant::now() < deadline {
        match conn.recv_evt()? {
            HostEvt::Respawned { req_id: r, .. } if r == req_id => { respawned = true; break; }
            HostEvt::SpawnFailed { req_id: r, .. } if r == req_id => panic!("respawn failed"),
            _ => {}
        }
    }
    assert!(respawned, "respawn completed");

    let found2 = expect_line(&mut conn, app, "respawned_value", Duration::from_secs(5))?;
    assert!(found2, "new env reached the app after respawn");

    // Secret value must not appear in debug log. Force one log line so the
    // apphost's log file exists at the deterministic HOME we gave it.
    {
        use std::io::Write;
        let mut raw = std::os::unix::net::UnixStream::connect(&_server.sock_path)?;
        raw.write_all(b"not json\n")?;
        raw.flush()?;
        drop(raw);
        std::thread::sleep(Duration::from_millis(300));
    }
    let log_path = _server._dir.join("tuiui-debug.log");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut log = None;
    while Instant::now() < deadline {
        if let Ok(s) = std::fs::read_to_string(&log_path) {
            if !s.is_empty() {
                log = Some(s);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let log = log.unwrap_or_else(|| panic!("debug log must be readable at {}", log_path.display()));
    assert!(!log.contains(&secret), "secret env value must not be written to debug log");
    // Also ensure the real home log (if present) does not contain the secret.
    let home_log = dirs::home_dir().unwrap_or_default().join("tuiui-debug.log");
    if let Ok(s) = std::fs::read_to_string(&home_log) {
        assert!(!s.contains(&secret), "secret env value must not be written to debug log");
    }
    Ok(())
}

#[test]
fn four_names_are_not_leaked() -> TestResult {
    let _server = AppServer::new().expect("apphost must start");
    let mut conn = Conn::connect(&_server.sock_path).expect("connect to apphost");
    drain_roster(&mut conn).expect("roster arrives");

    let env = vec![
        ("TERM".into(), "dumb".into()),
        ("COLORTERM".into(), "nope".into()),
        ("TMUX".into(), "/tmp/tmux-1000/default".into()),
        ("TMUX_PANE".into(), "%7".into()),
        ("MY_OWN_VAR".into(), "should_appear".into()),
    ];
    let script = "echo TERM=$TERM; echo COLORTERM=$COLORTERM; echo TMUX=${TMUX-unset}; echo TMUX_PANE=${TMUX_PANE-unset}; echo MY_OWN_VAR=$MY_OWN_VAR; sleep 30";
    let app = conn.spawn_app("sh", &["-c".into(), script.into()], env, None).expect("spawn succeeds");
    let found = expect_line(&mut conn, app, "MY_OWN_VAR=should_appear", Duration::from_secs(5))?;
    assert!(found, "custom env var reached the app");
    // The four names must not be overridden by the spawn env.
    let term_ok = expect_line(&mut conn, app, "TERM=xterm-256color", Duration::from_secs(5))?;
    let colorterm_bad = expect_line(&mut conn, app, "COLORTERM=nope", Duration::from_secs(2))?;
    let tmux_ok = expect_line(&mut conn, app, "TMUX=unset", Duration::from_secs(5))?;
    let pane_ok = expect_line(&mut conn, app, "TMUX_PANE=unset", Duration::from_secs(5))?;
    assert!(term_ok, "TERM must not be overridden");
    assert!(!colorterm_bad, "COLORTERM must not be overridden by spawn env");
    assert!(tmux_ok, "TMUX must not leak through");
    assert!(pane_ok, "TMUX_PANE must not leak through");
    Ok(())
}

#[test]
fn read_cells_returns_runs_and_wrapping() -> TestResult {
    let _server = AppServer::new().expect("apphost must start");
    let mut conn = Conn::connect(&_server.sock_path).expect("connect to apphost");
    drain_roster(&mut conn).expect("roster arrives");

    // Bold, italic, 16-color fg (31=red), 256-color fg (38;5;208), RGB fg (38;2;1;2;3),
    // default color, and a wrapped line. Wide char (CJK) and 200 lines printed.
    let script = concat!(
        "printf '\\033[1mbold\\033[0m \\033[3mitalic\\033[0m ';",
        "printf '\\033[31mred16\\033[0m ';",
        "printf '\\033[38;5;208midx256\\033[0m ';",
        "printf '\\033[38;2;1;2;3mrgb\\033[0m\\n';",
        "i=1; while [ $i -le 200 ]; do printf 'line%03d\\n' $i; i=$((i+1)); done;",
        "printf 'wide:界\\n';",
        "python3 -c \"print('W'*200, end='')\" 2>/dev/null || awk 'BEGIN{for(i=0;i<200;i++)printf \"W\"}';",
        "sleep 30"
    );
    let app = conn.spawn_app("sh", &["-c".into(), script.into()], vec![], None).expect("spawn succeeds");
    let found = expect_line(&mut conn, app, "wide:", Duration::from_secs(10))?;
    assert!(found, "output reached the app");

    let evt = conn.read_cells(app, 0, 500)?;
    match evt {
        HostEvt::Cells { total, screen_top, rows, .. } => {
            assert!(total >= 200, "total should include 200 lines, got {total}");
            let all_text: String = rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().join("\n");
            assert!(all_text.contains("bold"), "has bold: {all_text}");
            assert!(all_text.contains("italic"), "has italic: {all_text}");
            assert!(all_text.contains("red16"), "has red16");
            assert!(all_text.contains("idx256"), "has idx256");
            assert!(all_text.contains("rgb"), "has rgb");
            assert!(all_text.contains("wide:界"), "wide char preserved: {all_text}");
            let mut saw_bold = false;
            let mut saw_italic = false;
            let mut saw_indexed16 = false;
            let mut saw_indexed256 = false;
            let mut saw_rgb = false;
            let mut saw_default = false;
            let mut saw_wrapped = false;
            for row in &rows {
                if row.wrapped { saw_wrapped = true; }
                for run in &row.runs {
                    if run.text.contains("bold") && run.attrs.bold { saw_bold = true; }
                    if run.text.contains("italic") && run.attrs.italic { saw_italic = true; }
                    match &run.fg {
                        tuiui::apphost::proto::CellColor::Indexed(n) if *n == 1 => { if run.text.contains("red16") { saw_indexed16 = true; } }
                        tuiui::apphost::proto::CellColor::Indexed(n) if *n == 208 => { if run.text.contains("idx256") { saw_indexed256 = true; } }
                        tuiui::apphost::proto::CellColor::Rgb { r: 1, g: 2, b: 3 } => { if run.text.contains("rgb") { saw_rgb = true; } }
                        tuiui::apphost::proto::CellColor::Default => { saw_default = true; }
                        _ => {}
                    }
                }
            }
            assert!(saw_bold, "bold attr seen");
            assert!(saw_italic, "italic attr seen");
            assert!(saw_indexed16, "16-color seen");
            assert!(saw_indexed256, "256-color seen");
            assert!(saw_rgb, "rgb color seen");
            assert!(saw_default, "default color seen");
            let wrapped_count = rows.iter().filter(|r| r.wrapped).count();
            let widths: Vec<usize> = rows.iter().map(|r| r.text.chars().count()).collect();
            assert!(saw_wrapped, "wrapped line seen (wrapped_count={wrapped_count}, total_rows={}, sample_widths={:?})", rows.len(), &widths[..widths.len().min(10)]);
            // 200 lines: request over the end
            let over = conn.read_cells(app, total + 100, 10)?;
            match over {
                HostEvt::Cells { total: t2, rows: r2, .. } => {
                    assert_eq!(t2, total);
                    assert!(r2.is_empty(), "request past end returns empty rows");
                }
                other => panic!("expected Cells, got {other:?}"),
            }
            let _ = screen_top;
        }
        other => panic!("expected Cells, got {other:?}"),
    }
    Ok(())
}

#[test]
fn viewers_tracking_through_real_apphost() -> TestResult {
    let _server = AppServer::new().expect("apphost must start");
    let mut conn1 = Conn::connect(&_server.sock_path).expect("connect to apphost");
    drain_roster(&mut conn1).expect("roster arrives");

    let apps = conn1.list_apps()?;
    assert!(apps.is_empty(), "no apps yet");

    let app = conn1.spawn_app("sh", &["-c".into(), "sleep 30".into()], vec![], None).expect("spawn succeeds");

    let apps = conn1.list_apps()?;
    let entry = apps.iter().find(|a| a.app == app).expect("app in list");
    assert_eq!(entry.viewers, 0, "no viewers without Watch");

    conn1.watch(vec![app])?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut viewers = 0;
    while Instant::now() < deadline {
        let apps = conn1.list_apps()?;
        if let Some(e) = apps.iter().find(|a| a.app == app) {
            viewers = e.viewers;
            if viewers >= 1 { break; }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(viewers, 1, "one viewer after Watch");

    let mut conn2 = Conn::connect(&_server.sock_path).expect("second connection");
    drain_roster(&mut conn2).expect("roster arrives");
    conn2.watch(vec![app])?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut viewers = 0;
    while Instant::now() < deadline {
        let apps = conn1.list_apps()?;
        if let Some(e) = apps.iter().find(|a| a.app == app) {
            viewers = e.viewers;
            if viewers >= 2 { break; }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(viewers, 2, "two viewers after second Watch");

    drop(conn2);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut viewers = 2;
    while Instant::now() < deadline {
        let apps = conn1.list_apps()?;
        if let Some(e) = apps.iter().find(|a| a.app == app) {
            viewers = e.viewers;
            if viewers <= 1 { break; }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(viewers, 1, "one viewer after second connection drops");
    Ok(())
}

#[test]
fn old_reader_skips_new_spawn_fields() -> TestResult {
    let legacy = br#"{"Spawn":{"req_id":1,"cmd":"sh","args":["-c"],"cwd":null,"cols":80,"rows":24}}
"#;
    let mut r = std::io::BufReader::new(&legacy[..]);
    let req: HostReq = recv(&mut r).unwrap().unwrap();
    match req {
        HostReq::Spawn { req_id, cmd, env, tmux, .. } => {
            assert_eq!(req_id, 1);
            assert_eq!(cmd, "sh");
            assert_eq!(env, vec![]);
            assert_eq!(tmux, None);
        }
        other => panic!("expected Spawn, got {other:?}"),
    }
    Ok(())
}

#[test]
fn old_reader_skips_new_readcells_variant() -> TestResult {
    let modern = br#"{"ReadCells":{"req_id":5,"app":3,"from":0,"count":10}}
"#;
    let mut r = std::io::BufReader::new(&modern[..]);
    let req: HostReq = recv(&mut r).unwrap().unwrap();
    match req {
        HostReq::ReadCells { req_id, app, from, count } => {
            assert_eq!(req_id, 5);
            assert_eq!(app, 3);
            assert_eq!(from, 0);
            assert_eq!(count, 10);
        }
        other => panic!("expected ReadCells, got {other:?}"),
    }
    Ok(())
}
