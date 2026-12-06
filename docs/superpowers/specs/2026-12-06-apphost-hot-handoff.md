# Apphost hot handoff and session resume (design, 2026-12-06)

Owner ask (2026-12-06): "a suspend/hibernate function for apps, so if someone
has coding agents or claude/agy/kilo sessions etc they are frozen and resumed
after update".

## Why freezing alone is not enough

Apps are PTY children of the apphost. When the apphost process exits, the
kernel closes every PTY master it holds and sends SIGHUP to each app's
session. A frozen (SIGSTOP) app is killed by that SIGHUP as soon as it is
continued. What must survive an apphost update is the PTY master file
descriptor and the parent/child relationship, not the app's run state.

Today the only path for an apphost that must be replaced is the
`MIN_COMPAT` dialog "restart the app server, closes your apps". Frontend
reloads already keep apps (the apphost split).

## Layer 1: hot handoff (apps never stop)

The running apphost replaces its own program image with the new binary
(`execv`), keeping its PID and its open file descriptors.

1. **Trigger.** The daemon sends `HostReq::Handoff { exe }` (next proto version) with
   the absolute path of the newly installed binary, then reloads itself the
   way `tuiui reload` does today. CLI: `tuiui apphost-upgrade [exe]`. The
   updater calls it after installing, instead of the restart dialog.
   The apphost validates `exe` before anything else: an absolute path to a
   regular file (not a symlink target outside the user's control) owned by
   this uid or root and not group- or world-writable; anything else is
   refused with `HandoffRefused`.
2. **Probe first.** The old apphost runs `exe --handoff-probe` (capped, via
   `run_capped`). The new binary prints the handoff state versions it can
   read. No match, or any failure: refuse, log, keep running. Nothing is lost.
3. **Quiesce, without freezing apps.** Park every PTY reader thread at a
   parse boundary (each reader polls its master plus a wake fd; on the
   park request it finishes the bytes in hand and stops reading). Apps keep
   running; anything they write meanwhile waits in the kernel's PTY buffer,
   and an app that fills it simply blocks until the new apphost reads.
   Apps are NOT stopped with SIGSTOP: measured 2026-12-06, stopping the
   foreground group under an interactive bash makes bash report the job
   stopped and take the terminal back, the app stays stopped after SIGCONT,
   and the next line typed into the window goes to bash as a command.
4. **Capture state** (versioned, `HANDOFF_VERSION = 1`) in two parts.
   *Critical* (tiny; adopt fails only if this is unreadable): per app the
   `AppId`, child pid, master fd number, cols/rows, meta blob, title, spawn
   age; plus the apphost's `next_app_id` and the listener fd. *Optional*
   (best effort, per app; if missing or unreadable the app is adopted with
   a blank emulator and repaints on SIGWINCH): the primary grid with its scrollback, the
   alternate grid if active, cursor and saved cursor, and the DEC mode bits
   (alt screen, application cursor keys, mouse modes, bracketed paste,
   focus events, cursor visibility). alacritty_terminal's `serde` feature
   (on by default) derives Serialize for `Grid<Cell>`; a spike must first
   confirm a `Term` can take back grids and modes through the public API,
   and measure the size of a full 10k-line grid (a compact encoding, not
   one JSON object per cell, if it is large).
   Kitty images are not carried;
   apps re-send them when they redraw.
5. **Hand over.** Write the state atomically (temp file created with mode
   0600, then renamed) in the 0700 socket dir; it holds screen and
   scrollback text, which can be sensitive, and it is unlinked on every
   failure path as well as by the adopter. Clear
   `FD_CLOEXEC` on the PTY masters AND the listening socket (client
   connections stay close-on-exec), and `execv(exe, ["tuiui","--apphost","--adopt",
   state_path])`. If `execv` returns, it failed: re-arm `FD_CLOEXEC`,
   delete the state file, unpark the readers and keep going. Apps were
   never stopped, so nothing is sent to them (an unsolicited SIGCONT
   would also resume jobs a person stopped with Ctrl-Z).
6. **Adopt.** The new apphost reads and deletes the state file, wraps each
   fd in an `AdoptedMaster` (implements `portable_pty::MasterPty`: read and
   write by `dup`, resize by `TIOCSWINSZ`) and each pid in an
   `AdoptedChild` (implements `portable_pty::Child`: `waitpid(WNOHANG)`,
   `kill`), so `AppInstance` keeps one shape. It restores the emulator
   state into a fresh `Term` with a muted responder (no replies to the app
   during restore), takes over the inherited listener (it does not bind a
   new one), re-arms `FD_CLOEXEC` on the listener and every PTY master so
   apps it spawns later do not inherit them, then sends each app's
   foreground group SIGWINCH so full-screen apps repaint.
   The listener is inherited, never rebound: during the exec gap the socket
   stays bound and new connections queue in its backlog. Without this, any
   `tuiui`, `tuiui ps` or daemon start in the gap sees no answer and spawns
   a second apphost (`server.rs` removes and rebinds the socket path,
   `main.rs` spawns when connect fails), and the adopting apphost would
   then find "another instance running" and exit, hanging up every app.
   In `--adopt` mode the apphost never probes, rebinds or exits early.
7. **Result is observable.** The apphost reports a handoff generation
   (incremented by each adopt, `#[serde(default)]` in the roster) and the
   build it runs; `Handoff` is answered by `HandoffRefused { reason }` when
   refused, so the daemon and `tuiui apphost-upgrade` can tell success from
   refusal and only then reload.
8. **Frontend.** The daemon's reload reconnects; the roster carries the
   same `AppId`s and meta, so `restore_windows_from_host` rebuilds every
   window unchanged.

Same PID throughout, so systemd and launchd see no restart, and children
can still be reaped. Works the same on Linux and macOS (`execv` keeps fds
on both).

**Risk accepted:** a new binary that passes the probe but crashes while
adopting takes the apps with it. The probe, the critical/optional split
(adopt never drops an app over emulator state) and a handoff integration
test keep this narrow; Layer 2 is the net. The test workflow (#61, Linux
and macOS, since the exec path differs) runs on every PR.

## Layer 2: session resume (after reboot, crash or a refused handoff)

No process survives a reboot without CRIU (root, fragile, not pursued).
The agent CLIs resume their own sessions instead.

- Catalog field `resume`: an argv suffix template, e.g. Claude Code
  `["--resume", "{session_id}"]`. Only apps whose resume flag has been
  verified get one (kilo, opencode, codex: each checked first). Verified
  2026-12-06 by review: the agy CLI resumes with `--conversation <id>`
  (`-r`/`--resume`) and continues the last one with `-c`/`--continue`.
- Each window's meta records the app key, cwd and, where known, the
  session id (Claude's is already tracked in `src/claude.rs`).
- On a cold start that finds saved windows whose apps are gone, the
  desktop offers "Resume N sessions" (config `resume_sessions = "ask"`,
  also "auto" and "off"), relaunching each in its cwd with its recipe.

## Build order (each a small red-first PR)

0. CI: a `cargo test` + clippy workflow on Linux and macOS (done, #61).
1. `AdoptedMaster` / `AdoptedChild` and `AppInstance::adopt` with a blank
   emulator: an app detached from one `AppInstance` (fd kept open) keeps
   working when adopted by another, in-process.
2. Handoff over exec, blank emulator: reader parking, `--handoff-probe`,
   `--adopt` (inherited listener and masters), `HostReq::Handoff` and
   `HostEvt::HandoffRefused` (next proto version after #54's v4,
   `MIN_COMPAT` unchanged), handoff generation in the roster,
   `tuiui apphost-upgrade`. The test drives the real binary and asserts the
   generation went up (so a refused or no-op handoff fails), the same pid
   is alive and input still echoes; a second test connects during the exec
   gap and asserts no second apphost starts.
3. Spike then build: emulator state capture and restore (grids, modes),
   optional per app.
4. Updater wiring: handoff instead of the restart dialog when both sides
   support it; the dialog stays for older apphosts.
5. Layer 2 resume recipes, starting with Claude Code.
