#!/usr/bin/env python3
"""Install every app of `tuiui store list` on this machine and say what happened.

Usage: store_check.py <tuiui binary> <report.md>

For a machine that is thrown away afterwards (see
.github/workflows/store-check.yml): it runs the vendors' installers. Each app
gets a home folder of its own. Exits 1 if one could not be installed.
"""
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path


def calls(tuiui, env, *args):
    p = subprocess.run([tuiui, "store", *args, "--json"], env=env, capture_output=True, text=True, timeout=1000)
    return [json.loads(line) for line in p.stdout.splitlines()], p.returncode


def check(tuiui, app, home):
    """The row of one app: whether it is fine, and what to say."""
    env = {**os.environ, "HOME": home}
    for name in ("GITHUB_TOKEN", "GH_TOKEN", "NPM_CONFIG_PREFIX", "XDG_CONFIG_HOME", "XDG_DATA_HOME"):
        env.pop(name, None)
    events, code = calls(tuiui, env, "install", app["id"])
    for e in events:
        print("  ", json.dumps(e)[:400], flush=True)
    end = events[-1]
    if code != 0 or end["result"] != "installed":
        return False, f"{end['result']}: {json.dumps(end['error'])}"
    (listed,), _ = calls(tuiui, env, "list")
    now = next(a for a in listed["apps"] if a["id"] == app["id"])
    if now["installed"] is not True:
        return False, f"installed, but the list says {now['installed']}"
    again, _ = calls(tuiui, env, "install", app["id"])
    if [e["result"] for e in again] != ["already"]:
        return False, "installing it again was not `already`"
    real = os.path.realpath(now["path"]).replace(home, "~")
    return True, f"{now['version'] or 'no version'} at `{now['path'].replace(home, '~')}` ({real})"


def main():
    tuiui, report = os.path.abspath(sys.argv[1]), Path(sys.argv[2])
    (listed,), _ = calls(tuiui, os.environ, "list")
    rows, bad = [], 0
    for app in listed["apps"]:
        print(app["id"], flush=True)
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as home:
            try:
                fine, text = check(tuiui, app, os.path.realpath(home))
            except Exception as e:  # one broken app must not hide the others
                fine, text = False, repr(e)[:300]
        bad += not fine
        rows.append(f"| {app['id']} | {'ok' if fine else 'FAILED'} | {text.replace('|', '/')} |")
        print("  =>", rows[-1], flush=True)
    report.write_text(f"**{listed['os']}**\n\n| App | | |\n|---|---|---|\n" + "\n".join(rows) + "\n", encoding="utf-8")
    return 1 if bad else 0


if __name__ == "__main__":
    raise SystemExit(main())
