# tuiui as the session layer under every taOS terminal (design, 2026-12-06)

Owner ruling (Jay, 2026-12-06): "i want full support for tuiui in pocket
commander too. every terminal app that runs in taOS should use the tuiui
daemon. so a user could just open an app groups terminal and tuiui opens
with all of their claude code sessions etc."

So any terminal surface (taOSterm on the desk, an app group's terminal,
Pocket Commander on the phone) opens the same per-person tuiui desktop for
that place, with the apps and agent sessions already running there.

## 1. Where daemons live

- One tuiui stack (daemon + apphost) per person per place. A place is the
  host, an app group (container), an agent container or a VM. The stack
  runs INSIDE the place, as the person's own Linux account there (taOS
  law: per-person Linux accounts), so apps see that place's files, tools
  and PATH.
- Sockets stay where tuiui puts them today, inside the place:
  `$XDG_RUNTIME_DIR/tuiui-$USER/` (or `tuiui-<uid>` when `USER` is unset,
  #58), 0700 dir, 0600 sockets, plus a peer-uid check on every accept
  (lane card, filed).
- Agent sessions (Claude Code, agy, kilo, opencode) are apphost apps of
  that place, so every surface that attaches sees the same sessions, and
  they survive frontend reloads (today) and apphost updates (hot handoff,
  #60).
- No daemon serves another place, and no socket is bind-mounted across a
  container boundary: container uids are id-mapped, so a host-side peer
  check against a forwarded socket would compare the wrong numbers.

## 2. Opening a terminal on a place: `tuiui open`

New CLI verb, the one thing every launcher runs inside the place:
start the stack if it is not running, then attach, taking over from any
client that is attached elsewhere (the desk-to-phone hand-off). Today a
bare `tuiui` refuses while another client is attached, and only
`tuiui attach --takeover` takes over.

The client that loses the desktop must not leave its terminal blank: it
restores the terminal and prints one line ("tuiui moved to another
terminal; run `tuiui open` to bring it back") and exits 0.

Launchers:
- **App-group terminal** (and the `devapps` wrapper): `incus exec <group>
  --user <uid> --group <gid> --cwd <home> --env HOME=... --env USER=...
  --env XDG_RUNTIME_DIR=... --env LANG=C.UTF-8 --env TERM=$TERM
  --env COLORTERM=truecolor -- tuiui open`.
- **taOSterm tuiui tab**: a session profile whose command is `tuiui open`,
  run by taos-hold in the chosen place (decision (a), 2026-12-06), so
  taOSterm's reach, sealed channel, permission and audit apply unchanged.
- **Plain shell**: anyone can type `tuiui open`.

## 3. Remote attach (Pocket Commander, taOSterm away): `tuiui bridge`

tuiui adds no network listener, no auth and no crypto. A carrier that
already authenticates and encrypts provides those; tuiui provides a byte
pipe to its own client protocol.

- `tuiui bridge` runs inside the place as the person (started by the
  carrier the same way `tuiui open` is), starts the stack if needed, and
  copies stdin/stdout to and from the daemon socket. It speaks nothing of
  its own; the remote end speaks the daemon client protocol.
- Carriers: Pocket Commander's paired, encrypted session (a new stream
  kind in its protocol, owned by PocketCommander-dev), taOSterm's sealed
  channel, or plain `ssh host tuiui bridge`. Their post-quantum and
  pairing rules apply; tuiui never defines a wire or key format.
- Reconnect: a dropped carrier is a detached client. Apps keep running;
  the phone reattaches through a new bridge, and the daemon sends a full
  frame on attach, so there is nothing to resume byte by byte.

## 4. The client protocol for a native phone client

The phone renders cells, not video: kilobytes instead of a video stream,
crisp text at any size, and it works on a weak link. Pocket Commander's
existing video stream stays as the fallback and for graphical apps.

- Wire: newline-delimited JSON, `ClientMsg` up and `FrameMsg` (cell
  diffs plus `Flags`) down, exactly what the terminal client uses.
- Handshake (new, additive): `ClientMsg::ClientCaps` gains
  `#[serde(default)]` fields `proto` (client protocol version), `client`
  (a name such as "pocketcommander"), `touch: bool`; the daemon answers
  with its own `proto` in `Flags`. A client refuses a daemon older than it
  needs, with a plain message.
- Input: keys as `ClientMsg::Key` bytes (Pocket Commander's key row sends
  Esc, Tab, Ctrl, arrows); taps as `MouseDown`/`MouseUp` (tuiui's mouse
  already drives windows, dock and menus), long press as `MouseRightDown`,
  two-finger drag as scroll; `Resize` on rotation and keyboard show or hide.
- Layout: a client that reports `touch` or is narrower than 80 columns
  starts in simple view (one app full screen, already in tuiui), which
  the person can switch off.
- A written protocol reference (`docs/protocol.md`) is the contract the
  Kotlin client is built against; protocol changes keep the existing rule
  (new fields `#[serde(default)]`, no new variants where a field will do).

## 5. More than one surface at a time

v1 (this design): one attached client per stack, `tuiui open` takes over.
Desk and phone hand the same desktop back and forth.
Later, if wanted: shared attach (several clients, one keyboard owner, the
grid follows the keyboard owner's size, as taOSterm's spec does). It needs
a daemon change and is not part of this design.

## 6. Rollout of 0.2.15 into the dev-apps app group

Needs Jay's typed word for the release. Then:
1. The lead replaces `/usr/local/bin/tuiui` in the container.
2. Each person runs `tuiui reload` (frontend restart; apps keep running).
3. The running apphost keeps its old code until it is replaced. Until hot
   handoff ships, features that need a newer apphost (ReadText) wait for a
   quiet moment to restart the app server, which closes its apps. After
   hot handoff ships, `tuiui apphost-upgrade` does it with apps running.
4. When `tuiui open` ships, the `devapps` wrapper runs it instead of `bash`.

## 6a. Review additions (Neon, 2026-12-06)

- **Elevated sessions stay bare.** Administrator or elevated terminals
  never run `tuiui open`; they are a plain shell, matching taOSterm's
  elevation rule. Every launcher keeps a fallback for when tuiui is
  missing or cannot start: `tuiui open || exec "${SHELL:-sh}" -l`, and
  `tuiui open` exits non-zero with a stderr line when the stack cannot
  start.
- **`tuiui bridge` takes over by default.** The desk-to-phone hand-off is
  its purpose, so no flag is needed. Its stdout carries only the daemon's
  bytes (every diagnostic, including daemon auto-start, goes to stderr),
  and stdin EOF detaches cleanly: it closes its connection and never stops
  the daemon or apphost.
- **Cold containers.** `incus exec` bypasses PAM, so `XDG_RUNTIME_DIR` may
  name a directory that does not exist. tuiui uses it only when it is a
  real directory owned by the person, else the temp dir, and refuses a
  socket dir that is a symlink or owned by someone else (a pre-created
  `/tmp/tuiui-<uid>`), fixing the mode to 0700 when it is ours.
- **Protocol numbers and limits.** The client protocol version starts at
  1; 0 (the serde default when the field is missing) always means a peer
  older than the handshake. Every newline-JSON reader caps one line:
  1 MiB for client messages to the daemon, 16 MiB on the apphost socket,
  64 MiB for frames to a client (they can carry images); an oversized line
  closes that connection only. `docs/protocol.md` records both.

## 7. Work items

tuiui (lane cards, small, red-first):
- `tuiui open` (start or attach with takeover) and the clean message on
  the client that is taken over.
- `tuiui bridge` (stdio to daemon socket, starts the stack if missing).
- `ClientCaps` handshake fields and the daemon's `proto` in `Flags`.
- Simple view by default for touch or narrow clients.
- Socket dir fallback and ownership checks; per-line size caps on every
  socket reader.
- `docs/protocol.md` (written by the tuiui seat, not a lane).

Pocket Commander (PocketCommander-dev, its own repos and rules): a tuiui
stream kind over its paired session that starts `tuiui bridge` on the
host, and a native cell renderer in the app with the key row and touch
mapping above.
