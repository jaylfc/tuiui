#!/usr/bin/env python3
"""Do the ssh and mosh command lines planned for the machine switcher work?

Starts its own sshd on localhost (own keys, own config, no root), runs each
line against it, prints ok or FAIL, ends with 1 on any FAIL. Removes what it made.
"""
import fcntl, os, pty, select, shutil, signal, socket, struct, subprocess as sp, sys, tempfile, termios, time

fails = 0
def check(what, good, more=""):
    global fails
    fails += not good
    print(("ok    " if good else "FAIL  ") + what + (f"  [{more}]" if more != "" else ""), flush=True)

def in_pty(argv, env=None, limit=6, kill=True, until=None):
    """(exit code or None, seconds, output, pid)"""
    t = time.time(); pid, fd = pty.fork()
    if pid == 0:
        os.execvpe(argv[0], argv, {**os.environ, **(env or {})})
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    out, code = b"", None
    while time.time() - t < limit:
        if select.select([fd], [], [], .05)[0]:
            try: out += os.read(fd, 65536)
            except OSError: pass
        p, s = os.waitpid(pid, os.WNOHANG)
        if p: code = os.waitstatus_to_exitcode(s); break
        if until and until(): break
    took = time.time() - t
    if code is None and kill:
        os.killpg(pid, signal.SIGKILL); os.waitpid(pid, 0)
    return code, took, out, pid

def alive(pid):
    try: os.kill(pid, 0); return True
    except OSError: return False
def wait(cond, secs):
    end = time.time() + secs
    while time.time() < end:
        if cond(): return True
        time.sleep(.1)
    return cond()
def read(p):
    try: return open(p).read()
    except OSError: return ""

# A short folder: a socket path may have about 104 bytes, and TMPDIR on macOS is long.
d = tempfile.mkdtemp(prefix="tuiui-", dir="/tmp"); sshd = None
UTF = {"LANG": "en_US.UTF-8", "LC_ALL": "en_US.UTF-8"} if sys.platform == "darwin" else {"LANG": "C.UTF-8", "LC_ALL": "C.UTF-8"}
try:
    check("the folder is private", os.stat(d).st_mode & 0o777 == 0o700)
    for k in ("host", "me"): sp.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", f"{d}/{k}"], check=True)
    shutil.copy(f"{d}/me.pub", f"{d}/auth")
    s = socket.socket(); s.bind(("127.0.0.1", 0)); port = s.getsockname()[1]; s.close()
    open(f"{d}/sshd_config", "w").write(f"Port {port}\nListenAddress 127.0.0.1\nHostKey {d}/host\nAuthorizedKeysFile {d}/auth\n"
        f"PidFile {d}/sshd.pid\nStrictModes no\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n")
    open(f"{d}/config", "w").write(f"Host box\n HostName 127.0.0.1\n Port {port}\n IdentityFile {d}/me\n IdentitiesOnly yes\n IdentityAgent none\n"
        f" UserKnownHostsFile {d}/known\n StrictHostKeyChecking accept-new\n LogLevel ERROR\n")
    sshd = sp.Popen(["/usr/sbin/sshd", "-D", "-e", "-f", f"{d}/sshd_config"], stderr=open(f"{d}/sshd.log", "w"))
    def listening():
        c = socket.socket(); r = c.connect_ex(("127.0.0.1", port)); c.close(); return r == 0
    if not wait(listening, 10): print(read(f"{d}/sshd.log")); sys.exit("FAIL  sshd does not start")
    logins = lambda: read(f"{d}/sshd.log").count("Accepted publickey")

    # 1. one shared connection, which ends by itself when nobody uses it
    S = f"{d}/s"; F = ["-F", f"{d}/config"]
    MASTER = lambda idle: ["ssh", *F, "-S", S, "-o", "ControlMaster=yes", "-o", f"ControlPersist={idle}", "-o", "ServerAliveInterval=15", "box", "true"]
    OVER = [*F, "-S", S, "-o", "ControlMaster=no", "-o", "BatchMode=yes"]
    up = lambda: sp.run(["ssh", *OVER, "-O", "check", "box"], capture_output=True).returncode == 0
    code, took, out, _ = in_pty(MASTER(60)); check("shared connection opens and the line returns", code == 0 and up(), f"{took:.2f} s")
    check("its socket is private", os.stat(S).st_mode & 0o077 == 0, oct(os.stat(S).st_mode & 0o777))
    r = sp.run(["ssh", *OVER, "box", "echo hi"], capture_output=True, text=True, timeout=10); check("a command goes over it", r.stdout == "hi\n", r.stderr)
    check("only one login so far", logins() == 1, logins())

    # 2. the look at the other side
    look = ('echo "@@tuiui"; PATH="$PATH:/opt/homebrew/bin:/usr/local/bin:/home/linuxbrew/.linuxbrew/bin:$HOME/.local/bin"; '
            'm=$(command -v mosh-server) && echo "mosh=$m" && "$m" --version 2>&1 | head -n 1; uname -s; echo "@@end"')
    r = sp.run(["ssh", *OVER, "box", "sh -c '" + look.replace("'", "'\\''") + "'"], capture_output=True, text=True, timeout=10)
    lines = r.stdout.split("@@tuiui\n")[-1].split("@@end")[0].splitlines(); print("      ", lines)
    server = next((l[5:] for l in lines if l.startswith("mosh=")), ""); check("the look finds mosh-server", server.startswith("/"), server)

    def mosh(*cmd, srv=None, ssh=OVER, env=""):
        q = lambda a: "'" + a.replace("'", "'\\''") + "'"
        return ["mosh", "--ssh=" + " ".join(["ssh", *map(q, ssh)]), "--server=" + (srv or f"env {env} {server}"),
                "--experimental-remote-ip=remote", "--", "box", *cmd]
    servers = lambda: {int(p) for p in sp.run(["pgrep", "-x", "mosh-server"], capture_output=True, text=True).stdout.split()}
    before = servers()

    # 3. the probe
    if "blocked" in sys.argv:  # a firewall outside this script drops or refuses UDP 60000-61000
        code, took, out, _ = in_pty(mosh("true"), UTF, 4); check("probe, blocked UDP: no 0 within 4 s", code != 0, f"{code}, {took:.2f} s, {out[-160:]}")
        raise StopIteration
    for i in range(3):
        code, took, out, _ = in_pty(mosh("true"), UTF, 8); check("probe, open path: ends by itself with 0", code == 0, f"{code}, {took:.2f} s" + (f" {out[-300:]}" if code else ""))
    check("still only one login", logins() == 1, logins())
    # a server that names a port nobody listens on = packets that never arrive
    open(f"{d}/lost", "w").write(f"#!/bin/sh\n{server} \"$@\" | sed 's/^MOSH CONNECT [0-9]*/MOSH CONNECT 60999/'\n"); os.chmod(f"{d}/lost", 0o755)
    code, took, out, _ = in_pty(mosh("true", srv=f"{d}/lost"), UTF, 4); check("probe, lost packets: does not end within 4 s", code is None, f"{code} {out[-200:]}")
    code, took, out, _ = in_pty(mosh("true", srv="/nowhere/mosh-server"), UTF, 4); check("probe, no mosh-server: ends at once, not 0", code not in (0, None), f"{code}, {took:.2f} s")
    code, took, out, _ = in_pty(mosh("true"), {"LANG": "C", "LC_ALL": "C"}, 4); check("probe, no UTF-8 here: ends at once, not 0", code not in (0, None), f"{code}, {took:.2f} s")

    # 4. the real line: words arrive whole, the terminal is one, colours are named
    words = f"""printf '%s|' "it's" '$HOME `x`' "a  b" > {d}/words; tty > {d}/tty; echo "$TERM $COLORTERM [$TERM_PROGRAM] $SSH_CONNECTION" > {d}/env; exit 3"""
    code, took, out, _ = in_pty(mosh("sh", "-c", words, env="-u TERM_PROGRAM COLORTERM=truecolor"), {**UTF, "TERM": "xterm-kitty", "TERM_PROGRAM": "kitty"}, 8)
    check("words arrive whole", read(f"{d}/words") == "it's|$HOME `x`|a  b|", read(f"{d}/words")); check("there is a terminal", "/dev/" in read(f"{d}/tty"), read(f"{d}/tty").strip())
    check("TERM and COLORTERM there", read(f"{d}/env").startswith("xterm-256color truecolor []"), read(f"{d}/env").strip()); print("       exit code when the command there ended with 3:", code)

    # 5. a session does not need the shared connection
    _, _, _, pid = in_pty(mosh("sh", "-c", f"echo $$ > {d}/pid; while :; do date > {d}/tick; sleep .2; done", env="MOSH_SERVER_SIGNAL_TMOUT=5"), UTF, 8, kill=False, until=lambda: read(f"{d}/pid"))
    sess = int(read(f"{d}/pid") or 0); check("a session runs", sess and alive(sess))
    sp.run(["ssh", *OVER, "-O", "exit", "box"], capture_output=True); check("the shared connection closes", wait(lambda: not up(), 3)); time.sleep(1)
    check("the session lives on without it", alive(sess) and alive(pid))
    check("the socket is gone", not os.path.exists(S))

    # 6. a client that died: its server ends on SIGUSR1 once it was silent long enough
    srv = int(sp.run(["ps", "-o", "ppid=", "-p", str(sess)], capture_output=True, text=True).stdout or 0)
    name = sp.run(["ps", "-o", "comm=", "-p", str(srv)], capture_output=True, text=True).stdout.strip(); check("the parent there is mosh-server", "mosh-server" in name, name)
    os.kill(srv, signal.SIGUSR1); time.sleep(2); check("SIGUSR1 with a living client: stays", alive(srv) and alive(sess))
    os.killpg(pid, signal.SIGKILL); os.waitpid(pid, 0); time.sleep(1)
    os.kill(srv, signal.SIGUSR1); time.sleep(1); check("SIGUSR1 right after the client died: stays", alive(srv) and alive(sess))
    time.sleep(5); os.kill(srv, signal.SIGUSR1); check("SIGUSR1 after the limit: server and its command end", wait(lambda: not alive(srv) and not alive(sess), 5), f"{alive(srv)} {alive(sess)}")

    # 7. without the shared connection these lines must not ask for anything
    n = logins(); r = sp.run(["ssh", *OVER, "-o", "IdentityFile=none", "-o", f"IdentityFile={d}/no", "nobody@box", "true"], capture_output=True, text=True, timeout=10, stdin=sp.DEVNULL)
    check("no socket, no key: fails at once instead of asking", r.returncode == 255, r.stderr.strip()[-120:])
    in_pty(MASTER(3)); check("idle limit: open", up()); check("idle limit: ends by itself", wait(lambda: not os.path.exists(S), 8))
    r = sp.Popen(MASTER(4), stdout=sp.PIPE, stderr=sp.PIPE, stdin=sp.DEVNULL); t = time.time(); r.communicate(); print(f"       with pipes instead of a terminal the opening line holds them for {time.time()-t:.1f} s")
    # 8. what is left: probes nobody reached end by themselves after 60 s
    left = servers() - before; print("       mosh-server left now:", len(left)); t = time.time()
    check("none is left after a minute", wait(lambda: not (servers() - before), 75), f"{time.time()-t:.0f} s, {len(servers()-before)} left")
except StopIteration: pass
finally:
    if fails and sshd: print(read(f"{d}/sshd.log")[-1500:])
    if sshd: sshd.terminate(); sshd.wait()
    shutil.rmtree(d, ignore_errors=True)
print(f"{fails} FAIL"); sys.exit(1 if fails else 0)
