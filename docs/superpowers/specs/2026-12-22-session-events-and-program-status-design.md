# Session events and program status (design, 2026-12-22)

Nothing here is built. Two pieces, in build order:

1. `tuiui ps --watch --json`: a live stream of the app list.
2. Program status (OSC 7501): the hosted program itself says whether it is
   working, waiting for the person, or idle.

They are for an outside client that shows every coding session on a machine
(the first is the taOS collector), and for the desktop, where a later step can
show "needs you" on any window, build or agent.

## Today

- `tuiui ps --json` is a snapshot. A client has to poll it, and each poll
  connects to the app server and scans the process table.
- `state` is known only for Claude Code, from its session files
  (`src/claude.rs`, `src/agentstate.rs`). Every other tool is `unknown`.
- `tuiui wait` polls every 250 ms.

## Rules

- Never guess a state from screen text, title glyphs or silence. No source
  means `unknown`.
- No change to a tool's settings and no hook installed.
- The app server never has to restart for this: an update must not close apps.
  A part that needs the newer app server says so and degrades until then.
- A state never approves anything and never gates an approval.

## Part 1: `tuiui ps --watch --json`

One JSON object per line, flushed per line:

```
{"event":"hello","proto":13,"mode":"push","instance":"...","server":{"pid":410,"started":88123}}
{"event":"app","app":{ ...the same row `ps --json` prints... }}
{"event":"ready"}
{"event":"app","app":{...}}
{"event":"gone","id":3,"pid":4100,"started":90210}
{"event":"ping"}
```

- After `hello` comes one `app` line per app, then `ready`. Later an `app` line
  is always the WHOLE row, new or changed, so a client never merges fields.
- `ping` after 20 s without another line, so both ends notice a dead pipe.
- Two new row fields, also in plain `ps --json`: `started`, the start time of
  the app's process (`/proc/<pid>/stat` field 22 on Linux, the kernel start
  time on macOS, `null` if unknown), and `tool` (Part 2). App ids start from 1
  again when the app server restarts and process ids are reused, so
  (`server`, `id`, `pid`, `started`) names one run of the APP; no part does
  alone. A run of a TOOL is `tool_pid` with `tool_started` (Part 2): two tools
  started one after the other in one shell share the app, not the run.
- There is no replay. A client that reconnects gets the full list again, and
  what is missing from it is gone.
- The app server ends: one `{"event":"server_gone"}` line, exit 5. The client
  starts the command again. No app server at start: exit 1, as `ps` does. A
  desktop reload does not touch the stream.
- `--instance` works as everywhere else. Without `--json`: usage error, exit 2.

### Where the changes come from

**Push (app server protocol 13).** A new request `WatchList` makes the app
server send its existing `AppList` reply on that connection now and after every
change. The client also sends `Watch {apps: []}`, so no frames come with it.
`WatchList` is sent only when the roster says `proto >= 13`, a FIXED floor
constant like `INPUT_REPLY_PROTO`. `MIN_COMPAT` stays 0.

The host keeps a counter that rises on spawn, respawn, exit, metadata, title
and status changes. The connection's existing tick compares that counter, and
builds a list only when it moved, at most every 100 ms. What is sent is always
the newest list, never a queue: a reader that is slow or stopped costs one
blocked thread and one list, holds no lock, and cannot delay an app or another
client.

**Poll (older app server).** The same command asks with `ListApps` once a
second on short connections and prints the same lines with `"mode":"poll"`.
So the stream works right after an update, with the old app server still
holding the person's apps.

**Claude Code's session files** are not known to the app server. While an app
runs Claude Code and has no program status, the command rereads them once a
second. The process table is scanned when the list changes, and otherwise at
most every 5 s, to notice a tool started inside a shell.

### What counts as a change

Every row field except `age_secs`. Several tools animate a spinner in the
title, so a change in only `app_title`, `label` or `name` is held back until
2 s after the last such line for that app; any other change goes out at once
and carries the newest title.

`tuiui wait` then reads the same source instead of polling. Its options, output
and exit codes stay.

## Part 2: program status (OSC 7501)

The Program Status Protocol (revision 0.4,
<https://www.superlogical.com/rex/docs/build/program-status>) lets a program
tell its terminal its state: `idle`, `working`, `blocked` (with `kind`:
`permission`, `question`, `auth`), `done`, `error`. A program asks with
`OSC 7501 ; ? ST` whether the terminal supports it. tuiui IS the terminal of
its apps, so it only has to answer and remember.

### What the tools do

Measured on Linux on 2026-12-22 by starting each tool in a bare test terminal
that answers the query, with no prompt sent:

| Tool | Asks | Reported |
|---|---|---|
| Grok 1.0.112 | yes | `blocked`/`permission`, then `clear` at exit. Nothing when the query was not answered |
| Antigravity CLI 1.5.32 | yes | `blocked`/`auth`, `blocked`/`permission`, then `idle` at exit |
| Claude Code 2.1.355 | yes | only `clear` at exit; stopped at first-run setup, so no turn was seen |
| Kilo 7.8.40 | **no** | nothing; it did ask for the terminal version and attributes |

Not measured: `working`, `idle` and `done` during a real turn, for any tool.
Read, not measured: Codex (openai/codex#52725), OpenCode (#71422) and Hermes
have it upstream. Hermes has an open bug where `blocked` stays after a question
was answered (NousResearch/hermes-agent#173256).

So the expectation, not yet the proof, is one mechanism for Grok, Antigravity,
Hermes, Codex, OpenCode and Claude Code with no module per tool. **Entry gate
for piece D:** one real turn with a permission question in each installed tool,
recorded in the test terminal. The mapping table below is corrected to what
that shows.

**Kilo is an open decision.** The string is absent from 7.8.40 and from the
newest release, 7.10.0 (read from the binary, not run). The request is
Kilo-Org/kilocode#14973; its parent project has it, so it may arrive by itself.
Routes:
1. wait, and show `unknown` until then (this design's default);
2. offer the change to the Kilo project;
3. a small Kilo plugin that reports its session status to the terminal. Its
   plugin interface does expose that status, but this adds a file to the
   person's Kilo setup, so it needs the owner's yes.

Rejected for Kilo:
- its database: nothing in it names the process a session runs in, two Kilos in
  one folder look the same, and the file can be tens of gigabytes;
- OSC 9;4 progress: it cannot say "waiting for you", so a waiting Kilo would
  show as working or idle.

### Reading it

`alacritty_terminal` drops unknown OSCs, so a `StatusTap` sits in the reader
thread beside `GraphicsTap`, in its own module, pure and testable without a
terminal. It only observes; the bytes reach the emulator unchanged.

- Accepts BEL and ST, and sequences split at any byte between reads. Keeps at
  most 4096 bytes of an unfinished sequence, then drops it.
- Follows the spec's grammar and limits: a report is checked whole before any
  record changes; unknown keys are ignored; an unknown `state` drops the report;
  base64 that does not decode, or decoded control characters, drop it.
- 64 records per app (the spec's minimum), least recently updated removed first.
- The query is answered through the app's own input queue BEFORE the same bytes
  reach the emulator. Tools send a device attributes request right behind the
  query and take the first answer: with the order reversed they conclude
  "unsupported" for the whole session. The answer holds nothing from any report.
- Invisible formatting and direction characters are removed from `msg` and
  `title` before they leave the app server.

### When a record ends

- `state=clear`, a full reset (`ESC c`), or the app's exit or respawn: all.
- A new shell prompt (OSC 133 `A`): `working` and `blocked` go.
- A crash inside a shell without prompt marks would leave `working` for ever.
  Each record therefore keeps the terminal's foreground process group from the
  moment it was reported. When that group no longer exists, `working`,
  `blocked` and `idle` go. This is checked when a list is built and once a
  second while any app has a record.

### From records to one state

| Records | `state` |
|---|---|
| any record `blocked` | `blocked`; `waiting_for` is its `kind`, or `other` |
| else the root record; without one, `working` if any record is | `working` or `idle` |
| root `done` or `error` | `idle`, with `outcome` `done` or `error` |
| none | the next source, else `unknown` |

A blocked child counts, although the root may say `working`: something waits
for the person, and a client that sends text must see that.

**Two sources for Claude Code.** Its session file works today, and once tuiui
answers the query it reports as well. When both know a state, the more cautious
one wins: `blocked`, then `working`, then `idle`. Otherwise a report of `idle`
while the file says `busy` would make `tuiui wait --for idle` return in the
middle of a turn. It also covers the known dialog that sends no report
(anthropics/claude-code#111941). A wrong `blocked` costs a look; a wrong `idle`
lets a client type into a question.

That rule trusts the file more than today's lookup deserves: it matches on the
process id only, and files of ended sessions stay behind, some still saying
`waiting`. Piece P comes first: a file counts only if its `procStart` and
`pidDomain` match the live process. Its status `shell` stays `unknown`.

New row fields, all additive: `state_source` (`program`, `claude`, `none`),
`outcome`, `tool`, `tool_pid`, `tool_started`, `status_msg` (the tool's one line; it can hold a command or a
question, so it is never written to the debug log). `state_source` names the
source that decided.

`state_since` is when the app server saw the state change, not the report: a
repeated `working` does not move it.

### Which tool is it

`tool` comes from the program running in the app, never from the report's
`app` key, which any program can set. A table maps executable names to stable
keys (`claude`, `codex`, `opencode`, `kilo`, `grok`, `antigravity`, `hermes`,
`cursor`, `pi`, `command-code`, `devin`, `muse`, `amp`, `copilot`). It looks at
the app's process and its descendants, also through `node` and `python`
launchers, and takes the one nearest the app. `tool_pid` and `tool_started` are
that process and its start time. No match: all three `null`. Each name is
checked against the real program before it enters the table; `pi` and `amp` are
short enough to need more than the name.

### Trust

Everything in a report is untrusted. Any program that writes to that terminal,
even `cat` on a hostile file, can claim any state for THAT app, and none for
another. So a state is a display and a brake, never a permission: a client may
refuse to type because of it, but may not approve because of it. The limits
above bound the memory. A program that reports as fast as it can write causes
at most ten list lines a second.

### Through `tuiui bridge`

The bridge gives one app only. Its filter lists every request by name, so
`WatchList` does not build until someone decides, and the decision is: refused.
A list through a bridge is cut to the granted app, as now, so another app's
`status_msg` never passes. It does carry the granted app's own.

### Older app servers

Records live in the app server, so state from reports needs an app server with
protocol 13. Until the person restarts it the state stays as today. A tool asks
only once, at its start: tools running before that need their own restart too,
which the app server restart brings anyway. The release notes say both.

`AppListEntry` gains `status` as a `#[serde(default)]` field: old and new sides
read each other.

## Tests

Part 1, over a private `--instance`:
- list, `ready`, launch, rename, exit and `kill-app` each give the right line;
- a title spinner at 10 Hz gives at most one line per 2 s, while a state change
  in the middle arrives at once;
- a reader stopped for 5 s: another client's keystroke still echoes within
  200 ms, the server's memory does not grow, and the reader then gets the
  newest row;
- app server killed: `server_gone`, exit 5. Desktop reload: no line lost;
- against protocol 12: same lines, `mode: poll`;
- ten idle apps and a stream open for 30 s: under 1% of one core.

Part 2:
- the tap, table-driven, each case fed whole and byte by byte: every limit, BEL
  and ST, repeated keys, bad base64, control characters, a bad `id`;
- the query followed by `CSI c` in one write: our answer comes first;
- a hosted script that reports `working` and is killed by signal inside a plain
  shell ends as not `working`;
- root `working` with a `blocked` child gives `blocked`;
- report `idle` with a Claude file `busy` gives `working`; a file whose
  `procStart` does not match is ignored;
- two tools one after the other in one shell give two different tool runs;
- a bridge refuses `WatchList` and never shows another app's `status_msg`;
- by hand before release, each installed tool through one real turn with a
  permission question: `working`, `blocked`, `working`, `idle`. A tool that
  fails this is named in the notes, not in the supported list.

## Size and order

| # | Piece | Depends on |
|---|---|---|
| P | Claude session file: check `procStart` and `pidDomain` | none |
| A | `ps --watch` in poll mode, `started`, change rules | none |
| B | protocol 13: change counter, `WatchList`, push mode | A |
| C | `StatusTap`: parser and records, pure | none |
| D | records in the app server, query answer, lifetimes, `status` field | B, C |
| E | row mapping, `state_source`, `outcome`, `status_msg`, `tool` and its run | P, A, D |
| F | `tuiui wait` on the stream | B |

A alone already gives a client a usable stream without an app server restart.
B and D ship in ONE release, so that people restart the app server once. That
restart closes their apps, so that release needs the owner's yes.

## Not in this design

A tool's own conversation id and message texts (the client's reader finds them
from pid, start time and folder); show and hide on the desktop; badges for
"needs you"; tuiui reporting its own status to an outer terminal; answering a
question from outside.
