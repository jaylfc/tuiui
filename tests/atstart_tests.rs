//! Who may say that the saved seats open after a start of the machine. The
//! answer is root's in real use; here it is this account's, in a folder of the
//! test. What `tuiui start` makes of it is in `systemd_tests.rs`.
#![cfg(target_os = "linux")]

use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tuiui::atstart::{ask, forget, keep, reason, this_start, Place};

const SHORT: Duration = Duration::from_millis(300);
const LONG: Duration = Duration::from_secs(30);

struct Taos {
    dir: PathBuf,
    place: Place,
}

fn mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

impl Taos {
    /// taOS is there and has not answered.
    fn new(tag: &str) -> Taos {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("atstart-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("run")).unwrap();
        mode(&dir.join("run"), 0o755);
        std::fs::write(dir.join("asks"), "").unwrap();
        let owner = std::fs::metadata(&dir).unwrap().uid();
        let place = Place { asks: dir.join("asks"), answer: dir.join("run/tuiui-seats"), owner };
        Taos { dir, place }
    }

    fn says(&self, start: &str, seats: &str) {
        std::fs::write(&self.place.answer, format!("boot={start}\nseats={seats}\n")).unwrap();
        mode(&self.place.answer, 0o644);
    }

    /// An `open` that must not count: closed, for want of an answer.
    fn ignored(&self, why: &str) {
        let began = Instant::now();
        let said = ask(&self.place, SHORT).unwrap_or_else(|| panic!("the seats were opened: {why}"));
        assert!(said.contains("no answer") && said.contains("`tuiui start`") && !said.contains('\n'), "{why}: {said}");
        assert!(began.elapsed() >= SHORT, "{why}: a right answer could still come");
    }
}

impl Drop for Taos {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The instance of this test program, with one saved seat, "s".
fn instance() -> &'static Path {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("atstart-instance");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tuiui")).unwrap();
        std::env::set_var("HOME", &dir);
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        tuiui::protocol::use_instance(dir.clone());
        let args = ["s", "--cwd", "/", "--", "sleep", "300"].map(String::from);
        let seat = tuiui::seats::parse_add(&args, Path::new("/"), &tuiui::seats::Scope::current()).unwrap();
        tuiui::seats::Store::open().unwrap().save(&tuiui::seats::Seats { seats: vec![seat] }).unwrap();
        dir
    })
}

fn s() -> Vec<String> {
    vec!["s".into()]
}

fn now() -> String {
    this_start().unwrap()
}

#[test]
fn without_taos_nobody_is_asked() {
    let t = Taos::new("none");
    std::fs::remove_file(&t.place.asks).unwrap();
    t.says(&now(), "wait");
    assert_eq!(ask(&t.place, LONG), None);
}

#[test]
fn taos_says_open_or_wait_and_is_obeyed_at_once() {
    let t = Taos::new("says");
    let began = Instant::now();
    t.says(&now(), "open");
    assert_eq!(ask(&t.place, LONG), None);
    t.says(&now(), "wait");
    let said = ask(&t.place, LONG).expect("taOS said wait");
    assert!(said.contains("`tuiui start`") && !said.contains("no answer") && !said.contains('\n'), "{said}");
    assert!(began.elapsed() < Duration::from_secs(10));
}

#[test]
fn no_answer_or_a_senseless_one_keeps_them_closed() {
    let t = Taos::new("silent");
    t.ignored("no file");
    for text in ["", "seats=open\n", &format!("boot={}\n", now()), &format!("boot={}\nseats=opened\n", now()), &format!("xboot={}\nseats=open\n", now())] {
        std::fs::write(&t.place.answer, text).unwrap();
        mode(&t.place.answer, 0o644);
        t.ignored(text);
    }
    std::fs::remove_file(&t.place.asks).unwrap();
    symlink("nowhere", &t.place.asks).unwrap();
    t.ignored("a broken link still asks");
}

/// A container may show the boot id of its host, so that one alone says nothing.
#[test]
fn an_answer_for_another_start_does_not_count() {
    let t = Taos::new("old");
    let start = now();
    let (boot, first) = start.split_once(':').unwrap();
    for old in [format!("00000000-0000-4000-8000-000000000000:{first}"), format!("{boot}:{}", first.parse::<u64>().unwrap() + 1), boot.to_string()] {
        t.says(&old, "open");
        t.ignored(&old);
    }
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(SHORT);
            t.says(&start, "open");
        });
        assert_eq!(ask(&t.place, LONG), None, "the right one came while it waited");
    });
}

#[test]
fn an_answer_that_a_session_could_have_written_does_not_count() {
    let mut t = Taos::new("forged");
    let run = t.dir.join("run");
    t.says(&now(), "open");
    for bits in [0o664, 0o646] {
        mode(&t.place.answer, bits);
        t.ignored("others may write the file");
    }
    mode(&t.place.answer, 0o644);
    for bits in [0o775, 0o757] {
        mode(&run, bits);
        t.ignored("others may write the folder");
    }
    mode(&run, 0o755);
    assert_eq!(ask(&t.place, LONG), None, "the same file is fine otherwise");

    t.place.owner += 1;
    t.ignored("of somebody else");
    t.place.owner -= 1;

    std::fs::rename(&t.place.answer, run.join("real")).unwrap();
    symlink("real", &t.place.answer).unwrap();
    t.ignored("a link");
    std::fs::remove_file(&t.place.answer).unwrap();
    std::fs::rename(run.join("real"), &t.place.answer).unwrap();
    std::fs::rename(&run, t.dir.join("elsewhere")).unwrap();
    symlink("elsewhere", &run).unwrap();
    t.ignored("a linked folder");
    std::fs::remove_file(&run).unwrap();
    std::fs::rename(t.dir.join("elsewhere"), &run).unwrap();

    std::fs::remove_file(&t.place.answer).unwrap();
    let name = std::ffi::CString::new(t.place.answer.to_str().unwrap()).unwrap();
    // SAFETY: a path that ends in 0.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
    t.ignored("a pipe that nobody writes to");
}

#[test]
fn the_reason_is_there_until_a_start_and_only_after_this_one() {
    let t = Taos::new("reason");
    instance();
    assert_eq!(reason(&t.dir), None);
    keep(&t.dir, "closed for a test", s()).unwrap();
    assert_eq!(reason(&t.dir).as_deref(), Some("closed for a test"));
    let file = t.dir.join("seats-closed");
    assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.replace(&now(), "another:1")).unwrap();
    assert_eq!(reason(&t.dir), None, "of the start before");
    keep(&t.dir, "again", s()).unwrap();
    forget(&t.dir);
    assert_eq!(reason(&t.dir), None);
    keep(&t.dir, "again", vec!["removed since".into()]).unwrap();
    assert_eq!(reason(&t.dir), None, "none of them is a saved seat any more");
}

/// The desktop reads the reason itself: the message carries none, so that no
/// program can put words of its own there.
#[test]
fn the_desktop_shows_the_reason_as_a_notice() {
    use tuiui::session::{ClientMsg, SessionCore};
    let dir = instance();
    let (w, h) = (120, 40);
    let mut core = SessionCore::new(w, h, tuiui::config::Config::default());
    let screen = |core: &mut SessionCore| -> Vec<String> {
        let frame = core.build_frame();
        let mut comp = tuiui::compositor::Compositor::new(w, h);
        let buf = comp.composite(&frame.layers, None);
        (0..h).map(|y| (0..w).map(|x| buf.get(x, y).map_or(' ', |c| c.ch)).collect()).collect()
    };
    let bell = |line: &str| line.chars().position(|c| c == '🔔');
    core.apply(ClientMsg::SeatsClosed);
    assert_eq!(bell(&screen(&mut core)[0]), None, "no reason, no notice");
    keep(dir, "closed for a test", s()).unwrap();
    core.apply(ClientMsg::SeatsClosed);
    let x = bell(&screen(&mut core)[0]).expect("no notice");
    core.apply(ClientMsg::MouseDown(tuiui::geometry::Point::new(x as i32, 0)));
    let seen = screen(&mut core);
    assert!(seen.iter().any(|l| l.contains("closed for a test")), "{}", seen.join("\n"));

    // The next desktop, as after `tuiui reload`: nobody sends the message again.
    let mut core = SessionCore::new(w, h, tuiui::config::Config::default());
    core.load_seat_watch(dir);
    assert!(bell(&screen(&mut core)[0]).is_some(), "the notice is lost with the desktop");
    core.shutdown();
    forget(dir);
    let mut core = SessionCore::new(w, h, tuiui::config::Config::default());
    core.load_seat_watch(dir);
    assert_eq!(bell(&screen(&mut core)[0]), None, "the seats are open");
    core.shutdown();
}
