use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::sync::atomic::{AtomicU64, Ordering};
use tuiui::apphost::proto::{recv, send, AppListEntry, HostEvt, HostReq};

static SERVER_COUNTER: AtomicU64 = AtomicU64::new(100);

fn tuiui_bin() -> PathBuf {
    std::env::var("CARGO_BIN_EXE_tuiui")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/debug/tuiui"))
}

struct AppServer { child: std::process::Child, sock_path: PathBuf, _dir: PathBuf }
impl AppServer {
    fn new() -> std::io::Result<Self> {
        let n = SERVER_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tuiui-test-v-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let sock_path = dir.join("apphost.sock");
        let bin = tuiui_bin();
        let child = Command::new(bin).arg("--instance").arg(&dir).arg("--apphost").stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !sock_path.exists() && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(50)); }
        Ok(Self { child, sock_path, _dir: dir })
    }
}
impl Drop for AppServer { fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); let _ = std::fs::remove_dir_all(&self._dir); } }

struct Conn { stream: UnixStream, reader: std::io::BufReader<UnixStream> }
impl Conn {
    fn connect(path: &std::path::Path) -> std::io::Result<Self> { let stream = UnixStream::connect(path)?; let reader = std::io::BufReader::new(stream.try_clone()?); Ok(Self { stream, reader }) }
    fn send_req(&mut self, req: &HostReq) -> std::io::Result<()> { send(&mut self.stream, req) }
    fn recv_evt(&mut self) -> std::io::Result<HostEvt> { loop { match recv::<HostEvt, _>(&mut self.reader)? { Some(evt) => return Ok(evt), None => return Err(std::io::Error::other("closed")) } } }
    fn spawn_app(&mut self, cmd: &str, args: &[String]) -> std::io::Result<u64> {
        let req_id = 1u64;
        self.send_req(&HostReq::Spawn { req_id, cmd: cmd.to_string(), args: args.to_vec(), cwd: None, cols: 80, rows: 24, env: vec![], tmux: None })?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop { match self.recv_evt()? { HostEvt::Spawned { req_id: r, app, .. } if r == req_id => return Ok(app), HostEvt::SpawnFailed { req_id: r, error } if r == req_id => return Err(std::io::Error::other(error)), _ => { if Instant::now() > deadline { panic!("timeout"); } } } }
    }
    fn list_apps(&mut self) -> std::io::Result<Vec<AppListEntry>> {
        self.send_req(&HostReq::ListApps)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop { match self.recv_evt()? { HostEvt::AppList { apps } => return Ok(apps), _ => { if Instant::now() > deadline { panic!("timeout"); } } } }
    }
    fn watch(&mut self, apps: Vec<u64>) -> std::io::Result<()> { self.send_req(&HostReq::Watch { apps }) }
}
fn drain_roster(conn: &mut Conn) { let deadline = Instant::now() + Duration::from_secs(5); loop { match conn.recv_evt().unwrap() { HostEvt::Roster { .. } => return, _ => { if Instant::now() > deadline { panic!("timeout"); } } } } }

#[test]
fn debug_viewers() {
    let _server = AppServer::new().expect("apphost must start");
    let mut conn1 = Conn::connect(&_server.sock_path).expect("connect");
    drain_roster(&mut conn1);
    let app = conn1.spawn_app("sh", &["-c".into(), "sleep 30".into()]).unwrap();
    conn1.watch(vec![app]).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let apps = conn1.list_apps().unwrap();
    eprintln!("after conn1 watch: {:?}", apps.iter().map(|a|(a.app,a.viewers)).collect::<Vec<_>>());

    let mut conn2 = Conn::connect(&_server.sock_path).expect("second");
    drain_roster(&mut conn2);
    conn2.watch(vec![app]).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let apps = conn1.list_apps().unwrap();
    eprintln!("after conn2 watch: {:?}", apps.iter().map(|a|(a.app,a.viewers)).collect::<Vec<_>>());

    drop(conn2);
    std::thread::sleep(Duration::from_millis(500));
    let apps = conn1.list_apps().unwrap();
    eprintln!("after drop conn2: {:?}", apps.iter().map(|a|(a.app,a.viewers)).collect::<Vec<_>>());
    panic!("debug");
}
