# tuiui as the default agent terminal: closing the gaps (design, 2026-12-16)

Owner ruling (Jay, 2026-12-16, via the lead): tuiui is taOS's default
terminal session environment for CLI agents (Claude Code, Codex, opencode,
Hermes), and tmux is the alternative. The research note
(`~/.taos-team/design/research-tui-session-envs-20261216.md`) found four gaps
against tmux, herdr and zellij. This spec closes them. It builds on
`2026-12-06-tuiui-session-layer.md`, whose `tuiui bridge` (section 3) was
designed but not built.

Rules that apply throughout:
- tuiui opens no network listener and defines no auth or crypto. A carrier
  that authenticates (the taOS gateway, Pocket Commander's paired session,
  ssh) runs a tuiui process inside the place and pipes bytes.
- No change may force a running apphost to restart, because agent seats run
  in it. New behaviour lives in the CLI, or degrades cleanly on an older
  apphost.

## 1. Agent state, and a wait verb

Source of truth: Claude Code writes `~/.claude/sessions/<pid>.json` with
`status` (`busy`, `idle`, `waiting`; `waiting` comes with a `waitingFor`
text such as "input needed") and `statusUpdatedAt` (ms). tuiui already maps
an app to its Claude session (`claude::SessionRef`, the `claude` field of
`ps --json`).

- `ps --json` rows gain `state` and `state_since`:
  - `working` for Claude `busy`;
  - `idle` for `idle`;
  - `blocked` for `waiting` (plus `waiting_for`);
  - `exited` when the app is not alive;
  - `unknown` for every other case: a non-Claude app, an unrecognised status, or no session file.
  It is never a guess from screen text. `state_since` is the
  `statusUpdatedAt` value (ms, 0 when unknown).
- `tuiui wait <app> --for idle|blocked|working|exited|change
  [--after MS] [--timeout SECS] [--json]`:
  - `--for idle,blocked` (a list) returns on the first state reached.
  - `--after MS` avoids the stale-idle trap. A script that just ran `send`
    passes the `state_since` it read before sending, and a state counts only
    once `state_since > MS`. Without `--after`, a state that already holds
    returns at once.
  - `change` returns on any state transition after `--after`.
  - Exit codes:
    - 0: reached;
    - 3: timed out;
    - 4: the app exited (unless `exited` was asked for);
    - 1: no such app, or no apphost;
    - 2: usage error.
  - It polls, opening a fresh short connection each round (about 250 ms),
    and never holds one connection open past the 3 s I/O bound.
- Other agents (Codex, opencode, Hermes) stay `unknown` until each has a
  documented state source. Adding one is a new `agent` module function, not
  a heuristic.

CLI-only: no apphost protocol change. taOS's `tuiui_conduit.py` speaks the
apphost wire directly. For state it shells out to `tuiui ps --json` and
`tuiui wait`, or it reads the same Claude session files.

## 2. Read-only view

`tuiui view <app> --read-only` shows one app full screen without touching
it. It sends no `Input`, no paste and no mouse; `Resize` is also not sent,
because the size is shared app state, so the view letterboxes or crops to
the app's own size. Local scrollback of what is on screen is allowed. Kill
and `Shutdown` are impossible from the viewer.

Enforcement is an allowlist at the one place requests leave the viewer
(a `ViewSink` that only passes `Watch` and `ReadText` in read-only mode),
not deleted call sites. A unit test pushes every request kind through the
read-only sink and asserts only the allowlist passes.

The whole desktop has no read-only mode in v1. The daemon serves one client,
and a second attach takes the desktop over. Watching the desktop read-only
needs shared attach (12-06 spec section 5), which is later work.

## 3. Transport the taOS gateway ends: `tuiui bridge`

As in the 12-06 spec (sections 3 and 6a): a stdio pipe run inside the place
by the carrier. Two modes:

- `tuiui bridge --app <app> [--read-only]` (the default for phone and web). It is
  INTERACTIVE by default: Jay wants control from the phone. `--read-only` is
  an opt-in for watch-only or shared views. A gateway caller chooses the
  mode explicitly: taOS views from phone and web are read-only by default,
  with typing as a separate grant (tsk-ylouzp). So taOS passes `--read-only`
  unless the person holds the typing grant. The interactive default applies
  only to tuiui's own CLI.
  It pipes the apphost wire protocol, scoped to one app:
  - **Scope.** `Watch` is rewritten to just that app, while `ReadText`,
    `Input` and `Resize` for any other app are dropped, as are `ListApps`
    rows for other apps.
  - **Request filtering.** `Spawn`, `Kill`, `Respawn`, `SetMeta` and
    `Shutdown` are always dropped, and unparseable lines are dropped. With
    `--read-only`, `Input` and `Resize` are dropped too.
  - **Many watchers.** Several bridges can watch at once beside the desktop.
- `tuiui bridge --desktop`: pipes the daemon client protocol and takes over
  the desktop (the 12-06 hand-off). Interactive only, with no read-only
  variant in v1.

Backpressure: a phone on a bad link must never stall the app or the other
watchers. The bridge reads the apphost on one thread and writes stdout on
another. For each app it keeps only the newest pending Frame
(drop-to-latest), while other events queue in order. The apphost already
serves each connection on its own thread, so a stalled bridge only ever
slows itself.

The daemon desktop attach (`--desktop`) is an explicit "take the desktop"
action with a confirm on the client, never the default, because it kicks
whoever is at the desk.

Agent state for a phone without attaching: the carrier runs
`tuiui ps --json` (section 1) over the same tunnel.

The filter runs in the bridge process: the carrier trusts it, and the
remote end is untrusted. The bridge's stdout carries only protocol bytes,
and all diagnostics go to stderr. Stdin EOF detaches and never stops the
daemon or apphost.

Red test: through a read-only bridge, push `Input`, `Resize`, `Kill`,
`Shutdown` and a `Watch` of another app, then assert:
- the app's screen, size and liveness are unchanged;
- the other app's frames never appear;
- the apphost is still up.

**Merging:** Jay's ruling (bus 11288) covers building and merging all of
this after a lead security review (taOS-dev or Neon), not only bots. That
holds because the bridge adds no network listener and no auth path: tuiui
never listens off-box, and taOS authenticates.

## 4. Restore after reboot

What survives today:
- Apps survive client detach, ssh drops, frontend reloads and updates (the
  apphost is separate).
- They do not survive the apphost or the host stopping.
- `tuiui service install` runs the apphost under a systemd user unit. With
  `loginctl enable-linger`, it starts at boot, but with no apps.

Step 1, docs only (this card): a README section "After a reboot" stating
the above, and that agent CLIs resume their own sessions
(`claude --resume <id>`).

Step 2, a manifest. This is a separate, later card that needs its own
review, because argv may contain secrets.
- The daemon writes `$XDG_STATE_HOME/tuiui/restore.json` (mode 0600, in a
  0700 dir) with one entry per app: name, cmd, args, cwd, maximized, and the
  Claude session id if there is one.
- `tuiui start --restore` relaunches them. A Claude app comes back as
  `claude --resume <current session id>`, replacing any stale `--resume` in
  the saved args.
- An app whose argv has an `--api-key`/`--token`/`--password`-style flag, or
  a `KEY=value` assignment, is recorded as name and cwd only, and is not
  relaunched.

## 5. Work items (cards, RED first, one PR each)

1. `ps --json` `state`/`state_since`, then `tuiui wait` (CLI only, with
   pure-function seams in `src/agentstate.rs`).
2. `tuiui view --read-only` with the `ViewSink` allowlist. Merges after a lead
   security review.
3. `tuiui bridge --app [--read-only]` (interactive by default, drop-to-latest
   per watcher) and `--desktop`. Merges after a lead security review. Pocket
   Commander's phone speaks the apphost protocol per app (bus 11289).
4. README "After a reboot" (docs only). The restore manifest is a later card.
