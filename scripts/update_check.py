"""Release check: a real update from a published release to a new build and
back, with running apps. `.github/workflows/update-check.yml` runs it.

usage: update_check.py OLD.tar.gz OLD_VERSION NEW.tar.gz NEW_VERSION

Only for a throwaway machine: it replaces ~/.local/bin/tuiui and ends the
default instance with all its apps. It needs the Python package `pyte`.
"""
import fcntl, json, os, pty, re, select, struct, subprocess, sys, termios, threading, time

if len(sys.argv) != 5:
    sys.exit(__doc__)
if not os.environ.get("CI"):
    sys.exit("update_check.py ends the desktop of this machine; it runs only where CI is set")
import pyte

OLD, OLD_V, NEW, NEW_V = os.path.abspath(sys.argv[1]), sys.argv[2], os.path.abspath(sys.argv[3]), sys.argv[4]
BIN = os.path.expanduser("~/.local/bin")
T = BIN + "/tuiui"
ENV = dict(os.environ, TERM="xterm-256color", PATH=BIN + ":" + os.environ["PATH"])
fails = []


def check(what, ok, detail=""):
    print(("ok    " if ok else "FAULT ") + what + (f"  [{detail}]" if detail != "" else ""), flush=True)
    if not ok:
        fails.append(what)


def excuse(what, detail):
    # Two faults of the published 0.3.0 are known. No other release gets one.
    print("note ", what, detail)
    check("only 0.3.0 is excused", OLD_V == "0.3.0", OLD_V)


def run(*a, timeout=60):
    p = subprocess.run([T, *a], env=ENV, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout)
    return p


def stop(*a):
    """A command that ends apps: confirmed with its code where it asks (from 0.4.1)."""
    p = run(*a)
    code = re.search(r"--confirm ([0-9a-f]{8})", p.stderr)
    return run(a[0], "--confirm", code[1], *a[1:]) if p.returncode == 6 and code else p


def install(tar):
    # The way install.sh does it.
    os.makedirs(BIN, exist_ok=True)
    subprocess.run(["tar", "-xzf", tar, "-C", BIN], check=True)
    os.chmod(T, 0o755)


def procs(flag):
    out = subprocess.run(["ps", "-axww", "-o", "pid=,args="], capture_output=True, text=True).stdout
    return [int(l.split()[0]) for l in out.splitlines() if "tuiui" in l.split()[1] and f" {flag}" in l]


def ps():
    p = run("ps", "--json")
    return json.loads(p.stdout) if p.returncode == 0 else {"proto": None, "apps": [], "err": p.stderr}


def pids():
    return {a["launch_name"]: a["pid"] for a in ps()["apps"] if a["alive"]}


def until(f, secs=15):
    end = time.time() + secs
    while True:
        v = f()
        if v or time.time() > end:
            return v
        time.sleep(0.2)


def shows(app, text, secs=10):
    return bool(until(lambda: text in run("capture", app).stdout, secs))


class Term:
    """A program in a real terminal of 160x45."""

    def __init__(self, *a):
        self.screen = pyte.Screen(160, 45)
        self.stream = pyte.ByteStream(self.screen)
        self.lock = threading.Lock()
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            time.sleep(0.3)
            os.execve(T, [T, *a], ENV)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 45, 160, 0, 0))
        self.code = None
        threading.Thread(target=self.pump, daemon=True).start()

    def pump(self):
        while True:
            try:
                d = os.read(self.fd, 65536)
            except OSError:
                return
            if not d:
                return
            with self.lock:
                try:
                    self.stream.feed(d)
                except Exception:
                    pass

    def text(self):
        with self.lock:
            return "\n".join(self.screen.display)

    def type(self, b):
        os.write(self.fd, b)

    def shows(self, rx, secs=15):
        return bool(until(lambda: re.search(rx, self.text()), secs))

    def redraws(self):
        # The busy app's window and the menu bar change all the time, so a live
        # client's screen does too. An old picture that only stays does not count.
        old = self.text()
        return self.alive() and bool(until(lambda: self.text() != old, 15))

    def alive(self):
        if self.code is None:
            pid, st = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.code = os.waitstatus_to_exitcode(st)
        return self.code is None

    def leave(self):
        self.type(b"\x00")
        time.sleep(0.4)
        self.type(b"q")
        return bool(until(lambda: not self.alive(), 10))


READER = 'echo ready; while read l; do echo "len:${#l}"; echo "got:$l"; done'
BUSY = """
import sys, threading, time
threading.Thread(target=lambda: [print("got:" + l.strip(), flush=True) for l in sys.stdin], daemon=True).start()
i = 0
while True:
    i += 1
    print("tick", i, flush=True)
    sum(range(200000))
    time.sleep(0.05)
"""


def launch(name, *cmd):
    p = run("launch", "--json", "--name", name, *cmd)
    check(f"launch {name}", p.returncode == 0, (p.stdout + p.stderr).strip())


def send_reaches(app, word):
    p = run("send", app, "--enter", word)
    seen = until(lambda: f"got:{word}" in run("text", app, "--count", "5000").stdout, 10)
    check(f"send to {app} exits 0 and the app reads it", p.returncode == 0 and bool(seen), f"{p.returncode} {p.stderr.strip()}")


def view_works(app, word):
    v = Term("view", app)
    ok = v.shows(r"tick|ready|got:")
    check(f"view {app} shows the app", ok, "" if ok else v.text())
    v.type(word.encode() + b"\r")
    seen = until(lambda: f"got:{word}" in run("text", app, "--count", "5000").stdout, 10)
    check(f"typing in view {app} reaches the app", bool(seen))
    check(f"view {app} detaches", v.leave(), v.code)


def ticking():
    n = lambda: max([int(x) for x in re.findall(r"tick (\d+)", run("capture", "busy").stdout)] or [0])
    a = n()
    time.sleep(2)
    b = n()
    check("the busy app keeps running", b > a > 0, f"{a} -> {b}")


def version(tar_label, want):
    v = json.loads(run("version", "--json").stdout)
    check(f"{tar_label} binary in place", v["version"] == want, v)
    return v


def same(before, what):
    now = pids()
    check(f"{what}: same process ids", {k: now.get(k) for k in before} == before, f"{before} -> {now}")


print(f"== 1. published {OLD_V} with two apps and an attached desktop")
install(OLD)
version("old", OLD_V)
check("start", run("start").returncode == 0)
c = Term()
check("desktop shows", c.shows(r"\d\d:\d\d"))
launch("reader", "sh", "-c", READER)
launch("busy", sys.executable, "-u", "-c", BUSY)
check("reader is up", shows("reader", "ready"))
ticking()
send_reaches("reader", "old-old")
before, host0, daemon0 = pids(), procs("--apphost"), procs("--daemon")
proto_old = ps()["proto"]
check("one app server, one daemon", len(host0) == 1 and len(daemon0) == 1, f"{host0} {daemon0} proto {proto_old}")

print("== 2. new build in place, tuiui reload")
install(NEW)
version("new", NEW_V)
p = run("reload")
check("reload exits 0", p.returncode == 0, (p.stdout + p.stderr).strip())
d = until(lambda: [x for x in procs("--daemon") if x not in daemon0] if ps()["apps"] else None, 20)
check("a new daemon runs", bool(d), f"{daemon0} -> {d}")
time.sleep(3)
same(before, "after reload")
check("the old app server still runs", procs("--apphost") == host0 and ps()["proto"] == proto_old, f"{procs('--apphost')} proto {ps()['proto']}")
if OLD_V == "0.3.0" and sys.platform == "linux" and not c.alive():
    # Known in 0.3.0 and fixed in 0.3.1: `tuiui` attaches again.
    excuse("the attached 0.3.0 desktop closed, exit", c.code)
    c = Term()
    check("tuiui attaches again with the apps", c.shows("reader|busy"), "" if c.alive() else c.text())
else:
    check("the attached client stays and redraws", c.redraws() and c.shows(r"\d\d:\d\d"), c.code)
ticking()
send_reaches("reader", "new-old-1")
send_reaches("busy", "new-old-2")
p = run("send", "reader", "--enter", "x" * 600)
# The app counts what it read: the terminal's echo alone proves nothing.
check("a long send arrives whole", p.returncode == 0 and bool(until(lambda: "len:600" in run("text", "reader", "--count", "5000").stdout)), p.stderr.strip())
view_works("reader", "view-new-old-1")
view_works("busy", "view-new-old-2")
launch("third", "sh", "-c", READER)
send_reaches("third", "third-word")
same(before, "after send, view and launch")
check("the attached client detaches", c.leave(), c.code)
c = Term()
check("the new client attaches with the apps", c.shows("reader|busy"), "" if c.alive() else c.text())
same(before, "after the new client attached")
check("that client detaches", c.leave(), c.code)

print("== 3. the documented step: tuiui kill, then tuiui")
p = stop("kill")
check("kill exits 0", p.returncode == 0, (p.stdout + p.stderr).strip())
check("daemon and app server are gone", bool(until(lambda: not procs("--apphost") and not procs("--daemon"), 15)), f"{procs('--apphost')} {procs('--daemon')}")
c = Term()
check("desktop shows", c.shows(r"\d\d:\d\d"))
proto_new = ps()["proto"]
check("the new app server runs", proto_new is not None and proto_new >= proto_old, proto_new)
launch("reader", "sh", "-c", READER)
launch("busy", sys.executable, "-u", "-c", BUSY)
check("reader is up", shows("reader", "ready"))
send_reaches("reader", "new-new")
view_works("busy", "view-new-new")
launch("stuck", "sh", "-c", "stty raw -echo; echo ready; sleep 600")
check("stuck is up", shows("stuck", "ready"))
codes = [run("send", "stuck", "y" * 100000).returncode for _ in range(16)]
check("send says when an app does not read", codes[0] == 0 and codes[-1] == 1, codes)
send_reaches("reader", "not-frozen")
ticking()
check("kill-app ends the stuck app", stop("kill-app", "stuck").returncode == 0 and bool(until(lambda: "stuck" not in pids(), 10)))

print(f"== 4. the way back: {OLD_V} in place, reload, then kill and start")
before, host1, daemon1 = pids(), procs("--apphost"), procs("--daemon")
install(OLD)
version("old", OLD_V)
p = run("reload")
# The published 0.3.0 command can miss that the reload worked (fixed in 0.3.1).
missed = OLD_V == "0.3.0" and p.returncode == 1 and "the daemon did not exit for the reload within 5s" in p.stderr
if missed:
    excuse("the 0.3.0 reload command reported a failure:", p.stderr.strip())
check("the old reload command works", p.returncode == 0 or missed, (p.stdout + p.stderr).strip())
check("a new daemon runs", bool(until(lambda: [x for x in procs("--daemon") if x not in daemon1] if ps()["apps"] else None, 20)))
time.sleep(3)
same(before, "after going back")
check("the new app server still runs", procs("--apphost") == host1 and ps()["proto"] == proto_new, f"{procs('--apphost')} proto {ps()['proto']}")
send_reaches("reader", "old-new")
view_works("busy", "view-old-new")
ticking()
check("the attached client stays and redraws after going back", c.redraws(), c.code)
check("that client detaches", c.alive() and c.leave(), c.code)
check("kill exits 0", stop("kill").returncode == 0)
check("daemon and app server are gone", bool(until(lambda: not procs("--apphost") and not procs("--daemon"), 15)))
c = Term()
check("desktop shows", c.shows(r"\d\d:\d\d"))
check("the old app server runs again", ps()["proto"] == proto_old, ps()["proto"])
launch("reader", "sh", "-c", READER)
send_reaches("reader", "back-again")
c.leave()
stop("kill")

print("\nFAULTS:", len(fails), *fails, sep="\n  ")
sys.exit(bool(fails))
