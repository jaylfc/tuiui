#!/usr/bin/env python3
"""Generate assets/catalog.json from the awesome-tuis README.

Usage:
    curl -fsSL https://raw.githubusercontent.com/rothgar/awesome-tuis/master/README.md -o /tmp/awesome-tuis.md
    python3 scripts/gen_catalog.py /tmp/awesome-tuis.md

The catalog is the seed of the Tuiui store: every app's name, category,
description and homepage, plus a best-effort binary-name guess used to detect
already-installed apps on $PATH.
"""
import json
import re
import sys
from pathlib import Path

# "Libraries" are TUI frameworks, not runnable apps — excluded from the store.
EXCLUDE = {"Libraries"}

# Individual entries excluded from the store (lowercased names): either not
# installable apps, or already curated in the catalog under another name.
EXCLUDE_APPS = {
    "termui",         # Go widget library, not a runnable app
    "iconicfonts",    # patched-font collection, not a runnable app
    "learnbyexample", # collection of separate tutorial apps, no single binary
    "codex",          # already curated as "Codex" (AI category)
    "crush",          # already curated as "Crush" (AI category)
    "cointop",           # archived, no longer in Homebrew
    "grv",               # last change 2019, no longer in Homebrew
    "id-spoofer",        # asks for root to change the network identity, no stable download
    "wireguard monitor", # its repository is gone
    "plandex",           # its cloud and install address are gone
    "dua-cli",           # already listed as "dua"
    "catenavetus",       # has no command to start
    "csol",              # finds its games only in a system folder, which needs root
    "productivity-timer", # does not build with the current Node.js
    "endcord",        # listed under its new name, "donacord"
    "tizonia-openmax-il", # its installer checks no certificate and needs a server that is gone
}

# The list names a fork, the store installs the original.
HOMEPAGES = {
    "ekphos": "https://github.com/nostacks/ekphos",
    # The old repository is archived and names this one.
    "vv": "https://github.com/wolfpld/moderncore",
    # The project moved to another account, the list still names the old one.
    "arttime": "https://github.com/poetaman/arttime",
    "bmon": "https://github.com/Jafaral/bmon",
    "claude code bridge": "https://github.com/SeemSeam/claude_codex_bridge",
    "discordo": "https://github.com/ayn2op/discordo",
    "durdraw": "https://github.com/durdraw/durdraw",
    "gitui": "https://github.com/gitui-org/gitui",
    "gomuks": "https://github.com/gomuks/gomuks",
    "hledger-ui": "https://github.com/hledgerorg/hledger",
    "hygg": "https://github.com/kruseio/hygg",
    "kanban": "https://github.com/kanban-rs/kanban",
    "micro": "https://github.com/micro-editor/micro",
    "models": "https://github.com/reyamira/models",
    "onx": "https://github.com/jerkyworks/onx",
    "openhands": "https://github.com/OpenHands/OpenHands",
    "psmux": "https://github.com/psmux/psmux",
    "psnet": "https://github.com/psmux/psnet",
    "pstop": "https://github.com/psmux/pstop",
    "runme": "https://github.com/runmedev/runme",
    "sls-dev-tools": "https://github.com/aleios-cloud/sls-dev-tools",
    "superfile": "https://github.com/yorukot/superfile",
    "surge": "https://github.com/SurgeDM/Surge",
    "tab-pal": "https://github.com/ben-nour/tab-pal",
    "thokr": "https://github.com/jrnxf/thokr",
    "wtf": "https://github.com/wtfutil/wtf",
}

# Binary names that differ from the project name (improves detection).
BIN_OVERRIDES = {
    "bottom": "btm",
    "btop++": "btop",
    "neovim": "nvim",
    "helix": "hx",
    "spotify-player": "spotify_player",
    "trippy": "trip",
    "superfile": "spf",
    "tig": "tig",
    "flow-control": "flow",
    "ytreenova": "ytnova",
    "AdGuardian-Term": "adguardian",
    "hackernews-TUI": "hackernews_tui",
    "MAL-Cli": "mal",
    "minesweep-rs": "minesweep",
    "minesweeper_4d_rs": "minesweeper_4d",
    "Raijin": "Raijin",
    "Rebels in the sky": "rebels",
    "sockttop": "socktop",
    "TUI_ProjectManager": "project_manager",
    "twitch-tui": "twt",
    "surge": "Surge",
    "DOOM-ASCII": "doom-ascii",
    "terminalperiodictable": "tptable",
    "Mole": "mo",
    "budget-tracker-tui": "budget-tracker",
    "Keen Code": "keen",
    "AgenC Core": "agenc",
    "dexchat": "dex",
    "therapist": "thr",
    "FileView": "fv",
    "oeis-tui": "oeis",
    "NoctaVox": "vox",
    "Suvadu": "suv",
    "SynapsCLI": "synaps",
    "marchat": "marchat-client",
}


def guess_bin(name: str) -> str:
    if name in BIN_OVERRIDES:
        return BIN_OVERRIDES[name]
    b = name.lower().replace("++", "").strip()
    return re.sub(r"[^a-z0-9._+-]", "", b)


def main() -> int:
    src = Path(sys.argv[1] if len(sys.argv) > 1 else "/tmp/awesome-tuis.md")
    out = Path(__file__).resolve().parent.parent / "assets" / "catalog.json"

    category = None
    seen = set()
    apps = []
    for line in src.read_text(encoding="utf-8").splitlines():
        h = re.search(r"<summary><h2>(.*?)</h2>", line)
        if h:
            category = re.sub("<[^>]*>", "", h.group(1)).strip()
            continue
        m = re.match(r"^- \[([^\]]+)\]\(([^)]+)\)\s*(.*)$", line)
        if not m or not category or category in EXCLUDE:
            continue
        name = m.group(1).strip()
        if name.lower() in EXCLUDE_APPS:
            continue
        if name.lower() in seen:
            continue
        seen.add(name.lower())
        apps.append({
            "name": name,
            "bin": guess_bin(name),
            "category": {"AI Agents": "AI"}.get(category, category),
            # Some lines have a second dash or an emoji code in front.
            "description": re.sub(r"^(?:[-:]\s+|:\w+:\s*)+", "", m.group(3).strip()),
            "homepage": HOMEPAGES.get(name.lower(), m.group(2).strip()),
        })

    apps.sort(key=lambda a: (a["category"].lower(), a["name"].lower()))
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(apps, ensure_ascii=False, indent=1), encoding="utf-8")
    print(f"wrote {len(apps)} apps across {len({a['category'] for a in apps})} categories -> {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
