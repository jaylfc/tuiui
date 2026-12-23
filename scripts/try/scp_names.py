#!/usr/bin/env python3
"""Copies names with shell characters with this machine's scp, over its own sshd on localhost."""
import os, shutil, socket, subprocess as sp, sys, tempfile, time
fails = 0
def check(what, good, more=""):
    global fails; fails += not good; print(("ok    " if good else "FAIL  ") + what + (f"  [{more}]" if more else ""), flush=True)
d = tempfile.mkdtemp(dir="/tmp"); srv = None
ver = sp.run(["ssh", "-V"], capture_output=True, text=True).stderr.strip(); print(ver)
v = tuple(int(x) for x in ver.split("_")[1].split("p")[0].split(".")[:2])
try:
    for k in ("host", "me"): sp.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", f"{d}/{k}"], check=True)
    shutil.copy(f"{d}/me.pub", f"{d}/auth"); s = socket.socket(); s.bind(("127.0.0.1", 0)); port = s.getsockname()[1]; s.close()
    if os.getuid() == 0: os.makedirs("/run/sshd", exist_ok=True)
    open(f"{d}/cfg", "w").write(f"Port {port}\nListenAddress 127.0.0.1\nHostKey {d}/host\nAuthorizedKeysFile {d}/auth\nPidFile none\nStrictModes no\nPermitRootLogin yes\nSubsystem sftp internal-sftp\n")
    open(f"{d}/config", "w").write(f"Host box\n HostName 127.0.0.1\n Port {port}\n IdentityFile {d}/me\n IdentitiesOnly yes\n UserKnownHostsFile {d}/known\n StrictHostKeyChecking accept-new\n LogLevel ERROR\n")
    srv = sp.Popen(["/usr/sbin/sshd", "-D", "-e", "-f", f"{d}/cfg"], stderr=open(f"{d}/log", "w"))
    for _ in range(50):
        c = socket.socket(); r = c.connect_ex(("127.0.0.1", port)); c.close()
        if r == 0: break
        time.sleep(.1)
    n = 0
    def scp(*a):
        r = sp.run(["scp", "-F", f"{d}/config", *a], stdin=sp.DEVNULL, capture_output=True, text=True, timeout=20); return r.returncode, r.stderr.strip()[:160]
    # the command in the name makes this file, in the home folder, because a name cannot hold a slash
    mark = os.path.expanduser("~/scp-mark-%d" % os.getpid())
    def ran():
        r = os.path.exists(mark)
        if r: os.remove(mark)
        return r
    evil = f"f$(touch scp-mark-{os.getpid()})"
    old_client = v < (9, 0); has_s = v >= (8, 7)
    legacy = [] if old_client else ["-O"]
    def case(name, how, expect_run, expect_copy):
        global n
        for way in ("from there", "to there", "between two"):
            n += 1; w = f"{d}/w{n}"; os.makedirs(w + "/src"); os.makedirs(w + "/dst"); os.makedirs(f"{w}/{name}")
            open(f"{w}/src/{name}", "w").write("data")
            if way == "from there": rc, e = scp(*how, "-r", "--", f"box:{w}/src/{name}", f"{w}/dst/"); got = f"{w}/dst/{name}"
            elif way == "to there": open(f"{w}/src/p", "w").write("data"); rc, e = scp(*how, "-r", "--", f"{w}/src/p", f"box:{w}/{name}/"); got = f"{w}/{name}/p"
            else: rc, e = scp(*how, "-3", "-r", "--", f"box:{w}/src/{name}", f"box:{w}/{name}/"); got = f"{w}/{name}/{name}"
            copied = os.path.isfile(got) and open(got).read() == "data"; r = ran()
            good = r == expect_run and (expect_copy is None or copied == expect_copy) and (copied or rc != 0)
            check(f"{' '.join(how) or 'plain'} {way}: {name!r}: ran={r} copied={copied}", good, e)
    print("-- control: the shell there reads the name"); case(evil, legacy, True, None)
    print("-- with -s")
    for name in (evil, "a b", "it's; x", 'q"&|x', "f`id`"): case(name, ["-s"], False, has_s)
    print("-- plain names, as before"); case("plain-1.2_Übung", [], False, True); case("x[1].png", [], False, True)
    print("-- pattern characters with a backslash before them, next to files the bare pattern also matches")
    # name -> neighbours that a pattern would match too; "neighbour" must neither arrive nor be written
    near = {"a*": ["abc"], "q?": ["qx"], "x[1] y": ["x1 y"], "x[1].png": ["x1.png"], "a\\b": ["ab"], "a\\*c": ["a\\xc", "axc"], "[ab]": ["a", "b"], "z[!a]*": ["zbc"], "it's [1]*": ["it's 1x"], "{a,b}": ["a", "b"], "k[1]": ["k1"]}
    esc = lambda t: "".join("\\" + c if c in "*?[]\\" else c for c in t)
    plain = lambda t: all(c.isalnum() or c in "/._-+,@%=:~#[]" for c in t)
    if has_s:
        n += 1; w = f"{d}/w{n}"; os.makedirs(w + "/src"); os.makedirs(w + "/dst")
        for o in ("a*", "abc"): open(f"{w}/src/{o}", "w").write(o)
        rc, e = scp("-s", "-r", "--", f"box:{w}/src/a*", f"{w}/dst/")
        check(f"control: without the backslash the neighbour comes too: {sorted(os.listdir(w + '/dst'))} rc={rc}", "abc" in os.listdir(w + "/dst"), e)
    print("-- a name on this side, to a plain folder there: no backslash, no -s")
    for name, others in [*near.items(), (evil, []), ("a b;c", []), ("x#y", [])]:
        n += 1; w = f"{d}/w{n}"; os.makedirs(w + "/src"); os.makedirs(w + "/dst")
        for o in [name] + others: open(f"{w}/src/{o}", "w").write(o)
        rc, e = scp("-r", "--", f"{w}/src/{name}", f"box:{w}/dst/"); got = os.listdir(w + "/dst"); r = ran()
        check(f"local name {name!r}: arrived={got} ran={r} rc={rc}", got == [name] and open(f"{w}/dst/{name}").read() == name and not r, e)
    for name, others in near.items():
        for way in ("from there", "between two", "folder from there", "to there", "to there between two"):
            n += 1; w = f"{d}/w{n}"; os.makedirs(w + "/src"); os.makedirs(w + "/dst"); how = [] if plain(name) and not (way.startswith("to there") and "[" in name) else ["-s"]
            isdir = way == "folder from there"
            if way.startswith("to there"):
                open(f"{w}/src/p", "w").write("data")
                for o in [name] + others: os.makedirs(f"{w}/{o}")
                rc, e = scp(*how, *(["-3"] if "between" in way else []), "-r", "--", ("box:" if "between" in way else "") + f"{w}/src/p", f"box:{w}/{name}/")
                right = os.path.isfile(f"{w}/{name}/p"); wrong = [o for o in others if os.listdir(f"{w}/{o}")]
            else:
                for o in [name] + others:
                    if isdir: os.makedirs(f"{w}/src/{o}"); open(f"{w}/src/{o}/in", "w").write(o)
                    else: open(f"{w}/src/{o}", "w").write(o)
                rc, e = scp(*how, *(["-3"] if way == "between two" else []), "-r", "--", f"box:{w}/src/{esc(name)}", (f"box:{w}/dst/" if way == "between two" else f"{w}/dst/"))
                g = f"{w}/dst/{name}" + ("/in" if isdir else ""); right = os.path.isfile(g) and open(g).read() == name
                wrong = [o for o in os.listdir(w + "/dst") if o != name]
            must = has_s or not how
            good = not wrong and (right == must) and (right or rc != 0)
            check(f"{' '.join(how) or 'plain'} {way}: {name!r}: right={right} wrong={wrong} rc={rc}", good, e)
finally:
    if srv: srv.terminate(); srv.wait()
    shutil.rmtree(d, ignore_errors=True)
print(f"{fails} FAIL"); sys.exit(bool(fails))
