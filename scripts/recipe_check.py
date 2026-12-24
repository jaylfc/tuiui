#!/usr/bin/env python3
"""Install apps with their recipe from assets/recipes.json and look for the
program the store would start.

Usage: recipe_check.py <report.md> --since <git ref> | <app name> ...
       SHARD=0/4 checks every fourth of them, starting with the first

For a machine that is thrown away afterwards (see
.github/workflows/recipe-check.yml): it runs what the recipes say. With --since,
the apps whose recipe or program name differs from that commit. Exits 1 if one
could not be installed.
"""
import json
import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LIMIT = 20 * 60
OS = "macos" if platform.system() == "Darwin" else "linux"


def facts(recipes, catalog):
    """What the store does for each app: how it installs and what it starts."""
    recipes = json.loads(recipes)
    return {a["name"]: (recipes[a["name"]]["install"], a["bin"], recipes[a["name"]].get("os")) for a in json.loads(catalog) if a["name"] in recipes}


def at(ref, path):
    return subprocess.run(["git", "show", f"{ref}:{path}"], cwd=ROOT, check=True, capture_output=True, text=True).stdout


def programs(name):
    """Where a program of that name is. A login shell of the store sees the
    folders the package managers use, so they are searched here too."""
    home = Path.home()
    own = [home / p for p in (".local/bin", ".cargo/bin", "go/bin")]
    dirs = [*own, *(Path(d) for d in os.environ["PATH"].split(":"))]
    return {str(p): p.stat().st_mtime for p in (d / name for d in dirs) if p.is_file() and os.access(p, os.X_OK)}


def loads(path):
    """Whether the system can start it, all its libraries included. What the
    program itself answers does not matter: many know no --version."""
    with subprocess.Popen([path, "--version"], cwd=Path.home(), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True, errors="replace", start_new_session=True) as p:
        try:
            out, _ = p.communicate(timeout=10)
        except subprocess.TimeoutExpired:
            os.killpg(p.pid, signal.SIGKILL)
            out, _ = p.communicate()
    bad = re.search(r".*(error while loading shared libraries|Library not loaded|env: .*No such file|not installed|bad interpreter|version `GLIBC|symbol lookup error|Symbol not found|ModuleNotFoundError|ImportError|Cannot find (?:module|package)).*", out)
    if bad:
        return bad[0]
    # 126 and 127: the system or the start script found nothing to run.
    return f"code {p.returncode}: {out.strip()[-200:]}" if p.returncode in (126, 127) else None


def check(install, name):
    """Whether it is fine, what to say, and the end of the output."""
    before = programs(name)
    with subprocess.Popen(["bash", "-c", install], cwd=Path.home(), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True, errors="replace", start_new_session=True) as p:
        try:
            out, _ = p.communicate(timeout=LIMIT)
        except subprocess.TimeoutExpired:
            os.killpg(p.pid, signal.SIGKILL)
            out, _ = p.communicate()
            return False, f"not done after {LIMIT // 60} minutes", out
    if p.returncode != 0:
        return False, f"the recipe ended with code {p.returncode}", out
    after = programs(name)
    new = [path for path, when in after.items() if before.get(path) != when]
    if new:
        try:
            bad = loads(new[0])
        except OSError as e:
            bad = str(e)
        return not bad, f"`{new[0]}`" + (f" does not start: {bad}" if bad else ""), out
    return False, f"no new program `{name}`" + (f" (it was there before: {[*after][0]})" if after else ""), out


def main():
    report, *names = sys.argv[1:]
    recipes = (ROOT / "assets/recipes.json").read_text(encoding="utf-8")
    now = facts(recipes, (ROOT / "assets/catalog.json").read_text(encoding="utf-8"))
    if names[:1] == ["--since"]:
        old = facts(at(names[1], "assets/recipes.json"), at(names[1], "assets/catalog.json"))
        names = [n for n in now if now[n] != old.get(n)]
    systems = {n: r.get("os") for n, r in json.loads(recipes).items()}
    names = [n for n in names if OS in (systems[n] or [OS])]
    part, parts = map(int, os.environ.get("SHARD", "0/1").split("/"))
    rows, bad = [], 0
    for name in sorted(names)[part::parts]:
        install, program, _ = now[name]
        print(f"::group::{name}: {install}", flush=True)
        start = time.monotonic()
        fine, text, out = check(install, program)
        print("\n".join(out.splitlines()[-60:]))
        print("::endgroup::")
        bad += not fine
        rows.append(f"| {name} | {'ok' if fine else 'FAILED'} | {text} | {time.monotonic() - start:.0f} s |")
        print("  =>", rows[-1], f"({shutil.disk_usage(Path.home()).free >> 30} GB free)", flush=True)
    Path(report).write_text(f"**{OS} {platform.machine()}**\n\n| App | | | |\n|---|---|---|---|\n" + "\n".join(rows) + "\n", encoding="utf-8")
    return 1 if bad else 0


if __name__ == "__main__":
    raise SystemExit(main())
