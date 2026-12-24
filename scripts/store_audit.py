#!/usr/bin/env python3
"""Ask the package registries whether every app of the store can still be installed.

Usage: store_audit.py <report.md> [name ...]

Reads assets/catalog.json and assets/recipes.json, asks Homebrew, npm,
crates.io, PyPI, the Go module proxy and GitHub about each app, and writes what
a maintainer has to look at. It installs and runs nothing, and it changes no
file but the report. Needs the `gh` program, signed in, for GitHub.

It does not see a program that is gone from a Go module that still exists, nor
one that installs and does not start: scripts/recipe_check.py finds those.

Prints "<broken> <doubtful>". A question that got no answer is listed as such:
it says nothing about the app.
"""
import json
import os
import re
import shlex
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BROKEN, DOUBT, UNKNOWN = "broken", "doubtful", "no answer"
AGENT = {"User-Agent": "store-audit/1"}


class NoAnswer(Exception):
    pass


# How often in a row a host gave no answer. After a few times it is not asked
# any more, or a registry that is down would take the whole run.
SILENT, ENOUGH = {}, 4


def get(url, head=False):
    """The body, or None if there is no such thing (404, 410)."""
    host = urllib.parse.urlsplit(url).netloc
    if SILENT.get(host, 0) >= ENOUGH:
        raise NoAnswer(f"{url}: not asked, {host} did not answer {ENOUGH} times in a row")
    why = ""
    for wait in (0, 2, 8):
        time.sleep(wait)
        try:
            req = urllib.request.Request(url, headers=AGENT, method="HEAD" if head else "GET")
            with urllib.request.urlopen(req, timeout=30) as r:
                body = b"" if head else r.read()
                SILENT[host] = 0
                return body
        except urllib.error.HTTPError as e:
            if e.code in (404, 410):
                SILENT[host] = 0
                return None
            why = f"HTTP {e.code}"
        except OSError as e:
            why = str(e)[:80]
    SILENT[host] = SILENT.get(host, 0) + 1
    raise NoAnswer(f"{url}: {why}")


def get_json(url):
    body = get(url)
    return None if body is None else json.loads(body)


def words(command):
    """The commands of a recipe, each as a list of words."""
    parts, cur = [], []
    lex = shlex.shlex(command, posix=True, punctuation_chars=True)
    lex.whitespace_split = True
    for w in lex:
        if re.fullmatch(r"[&|;()<>]+", w):
            parts.append(cur)
            cur = []
        else:
            cur.append(w)
    for p in parts + [cur]:
        while p and p[0] in ("if", "then", "else", "elif", "do", "!", "{"):
            del p[0]
    return [p for p in [*parts, cur] if p]


def plain_args(args, takes_value=()):
    out, skip = [], False
    for a in args:
        if skip:
            skip = False
        elif a.startswith("-"):
            skip = a in takes_value
        else:
            out.append(a)
    return out


def needs_source(p):
    return p[0] in ("make", "cmake", "meson", "ninja") or p[0].startswith("./") or "." in p[1:] and p[0] != "go"


class Brew:
    def __init__(self):
        self.known, self.silent = {}, None
        for kind, key in (("formula", "name"), ("cask", "token")):
            try:
                index = get_json(f"https://formulae.brew.sh/api/{kind}.json") or []
            except (NoAnswer, ValueError) as e:
                self.silent, index = str(e)[:160], []
            for f in index:
                for n in [f[key], *(f.get("aliases") or []), *(f.get("old_tokens") or []), *(f.get("oldnames") or [])]:
                    self.known.setdefault(n, (f, kind))

    def ask(self, app, args, taps, said, needed):
        for name in plain_args(args):
            if name.count("/") == 2:
                # A tap may have been added with an address of its own.
                yield from self.tap(next((f"{t}/{name.split('/')[-1]}" for t in taps if "://" in t), name))
                continue
            if self.silent and name not in self.known:
                yield (UNKNOWN, f"Homebrew's list did not come: {self.silent}")
                continue
            if taps and name not in self.known:
                # Homebrew loads a formula of somebody's tap only by its whole name.
                yield (BROKEN, f"Homebrew refuses `{name}` by its short name: write `{'/'.join(taps[0].split('/')[-2:])}/{name}`")
                continue
            f, _ = self.known.get(name, (None, None))
            if f is None:
                yield (BROKEN, f"Homebrew has no `{name}`")
            elif f.get("disabled"):
                yield (BROKEN, f"Homebrew disabled `{name}`: {f.get('disable_reason')}")
            else:
                if f.get("deprecated"):
                    yield (DOUBT, f"Homebrew deprecated `{name}`: {f.get('deprecation_reason')}")
                if needed:
                    continue
                urls = [f.get("homepage"), f.get("url"), *((u or {}).get("url") for u in (f.get("urls") or {}).values())]
                yield from right_repo(app, urls, f"Homebrew's `{name}`", said)

    @staticmethod
    def tap(name):
        """`user/repo/formula`, or the address of a tap and `/formula`."""
        *at, formula = name.split("/")
        user, repo = at[-2:]
        if len(at) == 2:
            repo = "homebrew-" + repo.removeprefix("homebrew-")
        tree = gh("api", f"repos/{user}/{repo}/git/trees/HEAD?recursive=1")
        if tree is None:
            yield (BROKEN, f"the tap {user}/{repo} is gone")
        elif not any(re.search(rf"(^|/){re.escape(formula)}\.rb$", t["path"]) for t in tree["tree"]):
            yield (BROKEN, f"the tap {user}/{repo} has no `{formula}`")


def gh(*args):
    p = subprocess.run(["gh", *args], capture_output=True, text=True, timeout=60)
    if p.returncode == 0:
        return json.loads(p.stdout)
    if "HTTP 404" in p.stderr or "HTTP 409" in p.stderr:
        return None
    raise NoAnswer(f"gh {' '.join(args)[:80]}: {p.stderr.strip()[:80]}")


def npm(app, args, said):
    for spec in plain_args(args):
        if re.match(r"(github:|git\+|https?:)", spec):
            continue
        name = re.sub(r"(?<=.)@[^@/]*$", "", spec)
        if name == "bun" != app["bin"]:
            continue  # what the app runs on
        d = get_json("https://registry.npmjs.org/" + urllib.parse.quote(name, safe="@") + "/latest")
        if d is None:
            yield (BROKEN, f"npm has no `{name}`")
            continue
        if d.get("deprecated"):
            yield (DOUBT, f"npm deprecated `{name}`: {str(d['deprecated'])[:100]}")
        bins = d.get("bin") or {}
        bins = [name.split("/")[-1]] if isinstance(bins, str) else list(bins)
        yield from right_bin(app, bins, f"`{name}`")
        source = d.get("repository") or ""
        yield from right_repo(app, [d.get("homepage"), source if isinstance(source, str) else source.get("url")], f"`{name}` on npm", said)


def crate(app, args, said):
    if "--git" in args or "--path" in args:
        return
    for name in plain_args(args, ("--version", "--features", "-F", "--bin", "--vers")):
        name = name.split("@")[0]
        d = get_json(f"https://crates.io/api/v1/crates/{name}")
        time.sleep(1)  # crates.io allows one request a second
        if d is None or "crate" not in d:
            yield (BROKEN, f"crates.io has no `{name}`")
            continue
        yield from right_repo(app, [d["crate"].get("homepage"), d["crate"].get("repository")], f"the crate `{name}`", said)
        live = [v for v in d["versions"] if not v["yanked"]]
        if not live:
            yield (BROKEN, f"every version of the crate `{name}` was withdrawn")
            continue
        top = d["crate"].get("max_stable_version") or live[0]["num"]
        v = next((v for v in live if v["num"] == top), live[0])
        if v.get("bin_names") == []:
            yield (BROKEN, f"the crate `{name}` has no program in it")
        elif v.get("bin_names"):
            yield from right_bin(app, v["bin_names"], f"the crate `{name}`")


def pypi(app, args, said):
    for spec in plain_args(args, ("--python", "-r", "-e", "--index-url")):
        name = re.split(r"[\[=<>~!@]", spec)[0]
        if not name or "/" in spec or spec == ".":
            continue
        d = get_json(f"https://pypi.org/pypi/{name}/json")
        if d is None:
            yield (BROKEN, f"PyPI has no `{name}`")
        elif d["info"].get("yanked"):
            yield (BROKEN, f"the newest version of `{name}` on PyPI was withdrawn")
        else:
            urls = [d["info"].get("home_page"), *(d["info"].get("project_urls") or {}).values()]
            yield from right_repo(app, urls, f"`{name}` on PyPI", said)


def go(app, args, moved):
    for spec in plain_args(args, ("-ldflags", "-tags")):
        path = spec.split("@")[0]
        if path.startswith("."):
            continue
        module = path
        while module.count("/") >= 1:
            escaped = re.sub("[A-Z]", lambda m: "!" + m[0].lower(), module)
            found = get_json(f"https://proxy.golang.org/{escaped}/@latest")
            if found:
                break
            module = module.rsplit("/", 1)[0]
        else:
            yield (BROKEN, f"the Go module proxy does not know `{path}`")
            continue
        made = path.split("/")[-1]
        if re.fullmatch(r"v\d+", made):
            made = path.split("/")[-2]
        made = moved.get(made, made)
        yield from right_bin(app, [made], f"`{path}`")


def right_bin(app, made, what):
    want = app["bin"].split("/")[-1]
    if made and want not in made:
        yield (DOUBT, f"{what} installs {', '.join(f'`{b}`' for b in made[:5])}, the store starts `{want}`")


def repos_in(*texts):
    found = re.findall(r"(?:github|gitlab|codeberg)\.(?:com|org)[/:](?!features/)([\w.-]+/[\w.-]+)", " ".join(t for t in texts if t))
    return {f.lower().removesuffix(".git") for f in found}


def right_repo(app, urls, what, said):
    """Another program of the same name: the package comes from another repository."""
    ours, theirs = repos_in(app["homepage"]), repos_in(*urls)
    now = {(said.get(r) or {}).get("nameWithOwner", r).lower() for r in ours}  # a repository that moved
    if ours and theirs and not (ours | now) & theirs:
        # The package may still name the account the project has left.
        theirs |= {(gh("api", f"repos/{t}") or {}).get("full_name", t).lower() for t in repos_named(" ".join(u for u in urls if u))}
    if ours and theirs and not (ours | now) & theirs:
        yield (DOUBT, f"{what} comes from {', '.join(sorted(theirs)[:2])}, the store means {', '.join(sorted(ours))}")


def links(command):
    """Files a recipe fetches."""
    for url in re.findall(r"https?://[^\s\"'|;&)]*[^\s\"'|;&),.:]", command):
        if not re.search(r"\.git$", url) and not re.fullmatch(r"https://github\.com/[^/]+/[^/]+/?", url) and "$" not in url:
            if get(url, head=True) is None:
                yield (BROKEN, f"{url} is gone")


def clone(args):
    """A repository outside GitHub that a recipe clones; `ask_repos` has the others."""
    for url in args:
        if "://" not in url or "://github.com/" in url or "$" in url:
            continue
        env = {**os.environ, "GIT_TERMINAL_PROMPT": "0", "LC_ALL": "C"}
        try:
            p = subprocess.run(["git", "ls-remote", url, "HEAD"], capture_output=True, text=True, timeout=60, env=env)
        except subprocess.TimeoutExpired:
            raise NoAnswer(f"{url}: no answer in a minute") from None
        # A host that asks who is there says so for what does not exist too.
        if p.returncode and re.search("not found|could not read Username", p.stderr):
            yield (BROKEN, f"the repository {url} is gone")
        elif p.returncode:
            raise NoAnswer(f"{url}: {p.stderr.strip()[-80:]}")


def repos_named(text):
    """Every repository on GitHub that a text names, the taps of Homebrew too."""
    found = re.findall(r"(?:github\.com[/:]|\bgithub:|raw\.githubusercontent\.com/)(?!features/)([\w.-]+/[\w.-]+)", text)
    # A tap that was added with an address of its own is named by that.
    own = {(u, t) for u, t in re.findall(r"\bbrew tap ([\w-]+)/([\w-]+) +['\"]?https?:", text)}
    for args in re.findall(r"\bbrew (?:install|tap) ([^;&|]+)", text):
        for user, tap in re.findall(r"(?<!\S)([\w-]+)/([\w-]+)(?:/[\w@.+-]+)?(?!\S)", args):
            if (user, tap) not in own:
                found.append(f"{user}/homebrew-{tap.removeprefix('homebrew-')}")
    return [f.removesuffix(".git") for f in found]


def github_repos(texts):
    """What GitHub says about every repository named in `texts`."""
    names = sorted({m.lower() for t in texts for m in repos_named(t)})
    said = {}
    for i in range(0, len(names), 50):
        part = names[i : i + 50]
        q = "".join(
            f'r{k}: repository(owner: {json.dumps(n.split("/")[0])}, name: {json.dumps(n.split("/")[1])}) '
            "{ nameWithOwner isArchived pushedAt } "
            for k, n in enumerate(part)
        )
        try:
            p = subprocess.run(["gh", "api", "graphql", "-f", f"query={{ {q} }}"], capture_output=True, text=True, timeout=90)
            data = json.loads(p.stdout)
        except (ValueError, subprocess.TimeoutExpired):
            continue
        lost = {e["path"][0] for e in data.get("errors", []) if e.get("type") == "NOT_FOUND" and e.get("path")}
        for k, n in enumerate(part):
            r = (data.get("data") or {}).get(f"r{k}")
            if r or f"r{k}" in lost:
                said[n] = r
    return names, said


def ask_repos(app, recipe, names, said):
    for where, text in (("homepage", app["homepage"]), ("recipe", recipe)):
        for m in repos_named(text):
            n = m.lower()
            if n not in said:
                yield (UNKNOWN, f"GitHub said nothing about {m}")
            elif said[n] is None:
                yield (BROKEN if where == "recipe" else DOUBT, f"the {where} names {m}, which is gone")
            else:
                now = said[n]["nameWithOwner"]
                if now.split("/")[0].lower() != n.split("/")[0]:
                    # GitHub leads on to the new account, so it still installs
                    # until somebody takes the old name.
                    yield (DOUBT, f"the {where} names {m}, which belongs to {now} now")
                if said[n]["isArchived"]:
                    yield (DOUBT, f"{m} is archived, last change {said[n]['pushedAt'][:10]}")


def ask(app, recipe, brew, names, said):
    found = []

    def take(answers):
        try:
            found.extend(answers)
        except (NoAnswer, KeyError, ValueError, TypeError, subprocess.TimeoutExpired) as e:
            found.append((UNKNOWN, f"{type(e).__name__}: {e}"[:160]))

    if not recipe:
        return [(BROKEN, "no recipe")]
    command = recipe["install"]
    try:
        parts = words(command)
    except ValueError as e:
        return [(BROKEN, f"the recipe is not a command: {e}")]
    taps = [t for p in parts if p[:2] == ["brew", "tap"] for t in plain_args(p[2:])[-1:]]
    # What the recipe gives another name afterwards.
    moved = {p[1].split("/")[-1]: p[2].split("/")[-1] for p in parts if p[0] == "mv" and len(p) == 3}
    for at, p in enumerate(parts):
        while p and p[0] in ("sudo", "env") or p and re.match(r"\w+=", p[0]):
            p = p[1:]
        if p[1:3] == ["-m", "pip"] and re.fullmatch(r"python3?", p[0]):
            p = p[2:]
        match p:
            case ["git", "clone", *args]:
                take(clone(args))
            case ["brew", "install", *args]:
                # With more to come it installs what the app needs, not the app.
                take(brew.ask(app, args, taps, said, at + 1 < len(parts)))
            case ["npm", "install" | "i", *args]:
                take(npm(app, args, said))
            case ["cargo", "install", *args]:
                take(crate(app, args, said))
            case ["pip" | "pip3" | "pipx", "install", *args] | ["uv", "tool", "install", *args]:
                take(pypi(app, args, said))
            case ["go", "install", *args]:
                take(go(app, args, moved))
    if not re.search(r"\b(clone|curl|wget)\b", command) and any(needs_source(p) for p in parts):
        found.append((BROKEN, "the recipe builds a source folder that it does not fetch"))
    take(links(command))
    take(ask_repos(app, command, names, said))
    return list(dict.fromkeys(found))


def main():
    if len(sys.argv) < 2 or sys.argv[1].startswith("-"):
        raise SystemExit(__doc__)
    out, only = Path(sys.argv[1]), set(sys.argv[2:])
    catalog = json.loads((ROOT / "assets/catalog.json").read_text(encoding="utf-8"))
    recipes = json.loads((ROOT / "assets/recipes.json").read_text(encoding="utf-8"))
    apps = [a for a in catalog if not only or a["name"] in only]
    brew = Brew()
    names, said = github_repos([a["homepage"] + " " + recipes.get(a["name"], {}).get("install", "") for a in apps])
    # crates.io wants one request at a time, the others do not mind.
    crates = [a for a in apps if "cargo install" in recipes.get(a["name"], {}).get("install", "")]
    rest = [a for a in apps if a not in crates]
    one = lambda a: (a["name"], ask(a, recipes.get(a["name"]), brew, names, said))
    with ThreadPoolExecutor(1) as slow, ThreadPoolExecutor(12) as fast:
        answers = dict([*slow.map(one, crates), *fast.map(one, rest)])
    lines, count = [f"{len(apps)} apps asked about, nothing was installed.\n"], {}
    for kind, title in ((BROKEN, "Cannot be installed as written"), (DOUBT, "To look at"), (UNKNOWN, "No answer")):
        rows = [f"- **{n}**: {' '.join(t.split())}" for n in sorted(answers, key=str.lower) for k, t in answers[n] if k == kind]
        count[kind] = sum(any(k == kind for k, _ in v) for v in answers.values())
        if rows:
            lines += [f"## {title} ({count[kind]})\n", *rows, ""]
    out.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(count[BROKEN], count[DOUBT])


if __name__ == "__main__":
    main()
