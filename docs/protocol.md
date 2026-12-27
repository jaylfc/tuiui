# tuiui client<->daemon wire protocol

This document describes exactly what goes over the tuiui daemon socket, as the
code does today. It is written for third-party clients (for example
PocketCommander, a native phone client) so they can implement tuiui support
without reading Rust. Every claim cites the source file and function it comes
from.

The protocol runs between three processes:

- the **client** (`src/client.rs`, `src/main.rs`): the thin renderer you attach
  to a terminal; it holds no session state and routes keys using the `Flags`
  the daemon sends each frame (`src/client.rs`),
- the **daemon** (`src/daemon.rs`): owns `SessionCore` (all UI state) and serves
  one client at a time (`src/daemon.rs:run`),
- the **apphost** (`src/apphost/`, `src/ptyhost.rs`): owns the PTY apps and
  survives frontend reloads (`src/main.rs`).

The layout is client <-socket-> daemon <-socket-> apphost (`src/main.rs`).

## 1. Processes and sockets

The daemon binds `socket_path()` (`src/protocol.rs:socket_path`), which is
`socket_dir()` joined with `daemon.sock`. `socket_dir()` returns a per-user
directory (`$XDG_RUNTIME_DIR` or the temp dir, named `tuiui-$USER` or
`tuiui-<uid>`, mode `0700`) created and verified by `ensure_private_dir`
(`src/protocol.rs:socket_dir`, `src/protocol.rs:ensure_private_dir`). The daemon
also binds `daemon_ctl_path()` (`src/protocol.rs:daemon_ctl_path`), the same
directory joined with `daemon-ctl.sock`: an out-of-band control socket that
works even while a client is attached, because the main socket is served
serially (`src/daemon.rs:run`). With no client attached the daemon sits in
`accept()` on the main socket, so the CLI follows a control message with an
empty "wake poke" connection there (`src/main.rs:send_control`); the poke
carries the message only when the control socket could not be reached. The
apphost socket lives at
`apphost_socket_path()` (`src/protocol.rs:apphost_socket_path`), joined with
`apphost.sock`.

`daemon.sock` is the socket the single attached client talks on.
`daemon-ctl.sock` is for out-of-band control (`tuiui kill`, `tuiui reload`,
`tuiui attach --takeover`, `tuiui launch/tile/theme/msg`). The daemon serves
one client at a time (`src/daemon.rs:run`).

## 2. Framing

Every message is one line of newline-delimited JSON. The client serialises a
`ClientMsg` with `send()` (`src/client.rs:send`): `serde_json::to_vec` plus a
trailing `\n`. The daemon writes a `FrameMsg` the same way
(`src/daemon.rs:serve_client`). Both sides read capped lines with
`read_line_capped` (`src/protocol.rs:read_line_capped`).

The longest `ClientMsg` line the daemon accepts from a client is the constant
`MAX_CLIENT_LINE` (`src/protocol.rs:MAX_CLIENT_LINE`), 1 MiB (`1 << 20`). A line longer than
that without a newline is rejected with `ErrorKind::InvalidData` and the
connection is closed, so a hostile peer cannot grow the reader's buffer without
bound. Frames the client reads from the daemon (`FrameMsg`) are capped at
`MAX_EVENT_LINE` (256 MiB) (`src/protocol.rs:MAX_EVENT_LINE`).

## 3. Handshake

The attaching client identifies itself with `ClientMsg::ClientCaps`
(`src/session.rs:ClientCaps`), fields `{ kitty_graphics, proto, client, touch
}`. `CLIENT_PROTO` starts at 1 (`src/protocol.rs:CLIENT_PROTO`), and `0` (the serde default
when the field is missing) always means an older peer that predates the
handshake (`src/protocol.rs:CLIENT_PROTO` doc comment). Every frame the daemon sends carries
`Flags.proto` (`src/protocol.rs:Flags`).

The daemon stores the caps in `client_caps: ClientCapsInfo`
(`src/session.rs:ClientCapsInfo`, `src/session.rs:client_caps`). When
`ClientCaps` arrives it sanitises `client`: control characters (including
newlines) are dropped and the name is capped at 64 chars
(`src/session.rs`, the `ClientMsg::ClientCaps` branch of `apply`), then logs
`client: <name> proto=<n> touch=<b> kitty=<b>` (`src/session.rs`, `dbg_log`).
On detach or takeover the daemon forgets the caps
(`src/session.rs`, `ClientMsg::DetachClient` sets `client_caps =
ClientCapsInfo::default()`).

The terminal client sends `Resize` and then `ClientCaps` right after attaching,
setting `proto = CLIENT_PROTO`, `client = "terminal"`, `touch = false`
(`src/client.rs:run`, `src/client.rs:terminal_client_caps`).

## 4. Daemon to client: FrameMsg and Flags

The daemon sends `FrameMsg` (`src/protocol.rs:FrameMsg`):

- `changes: Vec<CellChange>`: the cell diff for this frame.
- `cursor: Option<Point>`: where to paint the cursor.
- `flags: Flags`: UI-state flags the client uses to route keyboard input.
- `images: Vec<ImagePlacement>`: where each visible image goes
  (`#[serde(default)]`).
- `image_data: Vec<ImageBlob>`: PNG bytes (base64) for images not yet sent to
  this client, sent once (`#[serde(default)]`).
- `clear: bool`: set when the screen was re-baselined (attach or resize); the
  client must erase all cells and delete every image placement before applying
  the frame (`#[serde(default)]`).
- `switch_to: Option<SwitchSpec>`: set when the user picked a system in the
  power menu; the client exits and hands this to `main`, which runs `ssh -t`
  in the real terminal (`#[serde(default)]`, `None` on normal frames).
- `clipboard: Option<String>`: text to place on the host terminal's clipboard
  via OSC 52, one frame only (`#[serde(default)]`).

`ImagePlacement` (`src/protocol.rs:ImagePlacement`): `id`, `rect`, `cols`,
`rows`, `visible` (`visible = false` tells the client to remove the placement).
`ImageBlob` (`src/protocol.rs:ImageBlob`): `id` and `png_base64`.

`Flags` (`src/protocol.rs:Flags`) carries, among others: `proto`
(the daemon's client protocol version, `0` means older than the handshake),
`launcher_open`, `spotlight_open`, `store_focused`, `settings_focused`,
`settings_editing`, `dirpicker_open`, `dirpicker_creating`, `help_open`,
`filemanager_focused`, `filemanager_editing`, `filemanager_context`,
`desktop_editing`, `detach`, `detach_reason`, `reload`, `app_area`,
`renaming`, `confirm_close`, `launch_warn`, `power_editing`, `logs_focused`,
`activity_focused`, `activity_confirming`. All optional fields use
`#[serde(default)]` so old peers degrade gracefully
(`src/protocol.rs`).

`detach_reason` is `Some("takeover")` when another client took over
(`tuiui attach --takeover`), `None` for a normal user detach
(`src/protocol.rs:Flags.detach_reason`; `src/session.rs:apply`, where
`ClientMsg::DetachClient` sets `detach_reason = Some("takeover")`; every other
detach leaves it `None`, and `src/session.rs:clear_quit` resets it to `None`
after each detach). The client
being taken over from sees `Flags.detach` with
`detach_reason = Some("takeover")`, then restores its terminal and prints
`tuiui moved to another terminal; run tuiui open to bring it back`
(`src/client.rs:run`, `src/client.rs:takeover_message`).

## 5. Client to daemon: ClientMsg

The client sends `ClientMsg` (`src/session.rs:ClientMsg`), newline-delimited
JSON, one variant per line. A third-party client must send only the variants
listed here: unknown enum variants fail the whole parse (section 7).

Input:
- `Key(Vec<u8>)`: raw bytes forwarded to the focused app.
- `MouseDown(Point)`, `MouseDrag(Point)`, `MouseUp(Point)`: left-button
  press/drag/release.
- `MouseDouble(Point)`, `MouseRightDown(Point)`: double-click / right-click.
- `MouseInput(crate::mouse::MouseInput)`: raw mouse event for the focused
  app's PTY (passthrough).
- `Resize { w, h }`: terminal resized to `w` x `h` cells.
- `ScrollAt { p, lines }`: scroll the scrollback of the PTY window under `p`.

Window ops:
- `Launch { name, command, args, cwd, maximized, answers, answer_timeout }`:
  spawn a new PTY-backed app window. `cwd` is optional (`#[serde(default)]`, an
  absolute path the child starts in); senders that predate it omit it and the
  child starts in the default directory. `maximized` (`#[serde(default)]`,
  false) opens the window maximized whatever `launch_maximized` says.
  `answers` (`#[serde(default)]`, empty) is the list of `TEXT=KEYS` rules the
  `tuiui launch --answer` flags build (see `autoanswer::AnswerSpec`); each rule
  sends its keys once, when its TEXT appears on a screen line. `answer_timeout`
  (`#[serde(default)]`, 0) is the seconds a rule may wait; 0 means the 60 s
  default, and any other value is clamped to 1..=600.
- `MaximizeFocused`, `MinimizeFocused`: toggle maximize / minimize.
- `SnapFocused(SnapZone)`: snap to a screen half.
- `TileAll`, `ToggleAutoTile`: tile all windows / toggle auto-tile.
- `SendToCell(u8)`: send focused window to grid cell N.
- `RenameFocused`, `RenameChar(char)`, `RenameBackspace`, `RenameCommit`,
  `RenameCancel`: rename the focused window.

Widgets and panels:
- `OpenFileManager`, `FileManagerUp/Down/Left/Right`, `FileManagerActivate`,
  `FileManagerBack`, `FileManagerParent`, `FileManagerToggleView`,
  `FileManagerViewIcon/List/Columns`, `FileManagerTogglePreview`,
  `FileManagerToggleHidden`, `FileManagerNewFolder`, `FileManagerRename`,
  `FileManagerDelete`, `FileManagerCopy`, `FileManagerCut`, `FileManagerPaste`,
  `FileManagerChar(char)`, `FileManagerBackspace`, `FileManagerCommit`,
  `FileManagerCancel`, `FileManagerClose`, `FileManagerNewTab`,
  `FileManagerCloseTab`, `FileManagerNextTab`: file manager.
- `OpenStore`, `StoreUp/Down`, `StorePrevCategory/NextCategory`,
  `StoreChar(char)`, `StoreBackspace`, `StoreActivate`, `StoreClose`: app store.
- `OpenSettings`, `SettingsUp/Down`, `SettingsPrevSection/NextSection`,
  `SettingsLeft/Right`, `SettingsToggle`, `SettingsChar(char)`,
  `SettingsBackspace`, `SettingsCancelEdit`, `SettingsClose`: settings panel.
- `OpenActivity`, `ActivityUp/Down`, `ActivityKill`, `ActivityConfirmKill`,
  `ActivityCancelKill`, `ActivityKillDead`, `ActivityRefresh`, `ActivityClose`: activity monitor.
- `OpenImage(String)`: open an image in the viewer.
- `DirPickerUp/Down`, `DirPickerExpand/Collapse`, `DirPickerConfirm/Cancel`,
  `DirPickerToggleHidden`, `DirPickerNewFolder`, `DirPickerChar(char)`,
  `DirPickerBackspace`: working-directory picker.
- `DesktopChar(char)`, `DesktopBackspace`, `DesktopCommit`, `DesktopCancel`: desktop overlay.
- `ToggleMenu`, `ToggleSpotlight`, `ToggleHelp`: launcher / spotlight / help.
- `LauncherUp/Down/Left/Right`, `LauncherEnter`, `LauncherEsc`,
  `LauncherChar(char)`, `LauncherBackspace`: navigate the open launcher menu
  or type into spotlight.
- `LogsUp/Down`, `LogsPageUp/PageDown`, `LogsCopy`, `LogsRefresh`,
  `LogsClose`: the Logs viewer.
- `ConfirmCloseYes`, `ConfirmCloseNo`: the close-window dialog's keyboard
  answers. `ConfirmCloseYes` carries out the selected button: Detach at first
  (the window is minimized, the app keeps running), but Kill ends the app when
  that is selected. `ConfirmCloseNo` cancels.
- `LaunchWarnYes`, `LaunchWarnNo`: launch or cancel an entry behind a warning.
- `PowerFormChar(char)`, `PowerFormBackspace`, `PowerFormNext/Prev`,
  `PowerFormLeft/Right`, `PowerFormCommit`, `PowerFormCancel`: the Systems
  "Add Remote" form.
- `SetTheme(String)`: apply and persist a theme by name.

Lifecycle:
- `ClientCaps { kitty_graphics, proto, client, touch }`: the handshake, sent
  on attach (section 3).
- `AttachStatus`: control-socket query; the daemon replies
  `{"attached":bool}`; never reaches the session.
- `DetachClient`: detach the attached client (apps keep running); sent on the
  control socket by `tuiui attach --takeover`.
- `Shutdown`: shut the daemon down (kills all apps); sent by `tuiui kill` once
  it is confirmed. On the control socket it counts only with the note of a
  confirmed stop (section 13, "The note of a confirmed stop"); on the client
  socket it is `AskShutdown`. `tuiui msg` refuses it.
- `AskShutdown`: open the Shut Down dialog on screen (`Ctrl+Space` then `Q`),
  with Cancel selected. While it is open, `ConfirmCloseYes` carries out the
  selected button and `ConfirmCloseNo` cancels.
- `SeatsClosed`: the saved seats stay closed after this start of the machine; show
  the reason kept in the instance directory. `tuiui-seats.service` sends it.
- `Reload`: restart the frontend only, keeping the apphost and apps alive.

## 6. Takeover

`tuiui open` starts the daemon if needed, then attaches and takes over from any
client attached elsewhere (`src/open_mode.rs:parse_mode`: `"open"` returns
`(true, true)`; `src/main.rs:attach`). `tuiui attach --takeover` (or `-d`)
does the same without spawning (`src/open_mode.rs:parse_mode`; `src/main.rs`).

When a second attach arrives while a client is attached, the CLI first asks the
control socket whether a client is attached (`AttachStatus`)
(`src/main.rs:attach_status`, `src/daemon.rs:serve_control`). If so and
`--takeover` was given, it sends `ClientMsg::DetachClient` on the control
socket (`src/main.rs:attach`, `src/daemon.rs:serve_control`, which queues it
for the render loop, `src/daemon.rs:apply_ctl`). The attached
client gets a normal detach: `Flags.detach` with `detach_reason =
Some("takeover")`, then it restores its screen and prints
`tuiui moved to another terminal; run tuiui open to bring it back`
(`src/client.rs:run`, `src/client.rs:takeover_message`). The daemon forgets
the old client's caps (`src/session.rs`, `ClientMsg::DetachClient`) and the new
client connects once the daemon is free (`src/daemon.rs:run`). Apps keep
running the whole time.

## 7. Version skew rules

Every new field on `FrameMsg` or `Flags` is `#[serde(default)]` so version skew
(old daemon to new client, old apphost to new frontend) degrades gracefully:
missing fields default instead of failing the parse
(`src/protocol.rs`). Prefer new fields on existing messages over new enum
variants: unknown enum variants fail the whole parse
(`src/protocol.rs` module doc; `src/session.rs:ClientMsg`).

Consequently a third-party client must send only the `ClientMsg` variants
listed in section 5, and must tolerate any `FrameMsg`/`Flags` field it does not
recognise (missing fields default). `CLIENT_PROTO` starts at 1 and `0` means an
older peer; every frame carries `Flags.proto` so both sides can detect the
handshake gap (`src/protocol.rs:CLIENT_PROTO`, `src/protocol.rs:Flags.proto`).

## 8. Transport and authentication

The daemon listens only on Unix domain sockets; there is no TCP listener and no
token. `daemon.sock` and `daemon-ctl.sock` are created with mode `0600`
(`src/daemon.rs:run`) inside the per-user `0700` directory from section 1
(`src/protocol.rs:ensure_private_dir`). Every accepted connection is checked
against the daemon's own uid with `SO_PEERCRED` on Linux or `getpeereid` on
macOS, and dropped and logged on a mismatch (`src/peercred.rs:check_or_log`,
called from `src/daemon.rs:run` and `src/daemon.rs:serve_control`). The apphost
socket gets the same check (`src/apphost/server.rs`).

So the protocol is local-only by design. A remote client must bring its own
transport that ends in a process running as the same user on the host: for
example ssh running `tuiui` there, or ssh forwarding the Unix socket.

## 9. Resize

`ClientMsg::Resize { w, h }` ("Terminal was resized to w × h cells") is defined
in `src/session.rs:ClientMsg` (the `ClientMsg::Resize` branch of
`src/session.rs:apply` sets `self.w` and `self.h`, refits the work area via
`self.wm.set_work_area(Rect::new(0, 1, w, h - 2))`, re-lays out the desktop grid,
and re-syncs any maximized window and its app). The terminal client sends it
immediately after attaching, before `ClientCaps` (it reads `Terminal::size()`
and sends `Resize` in `src/client.rs:run`), and again on every terminal
`Event::Resize` (`src/client.rs:run`, the `Event::Resize` branch).

The daemon handles it in `src/daemon.rs:serve_client`: it resizes the
compositor (`comp.resize(w, h)`, which discards both buffers so the next paint
is a full repaint, `src/compositor.rs:resize`), applies it to the session
(`core.apply(ClientMsg::Resize { w, h })` → `src/session.rs:apply`), sets
`clear_pending = true`, and clears the set of image ids already sent to this
client so the blobs are re-transmitted (`src/daemon.rs:serve_client`).

`clear_pending = true` makes the next frame carry `clear: true`
(`src/daemon.rs:serve_client`), and on the client `clear` triggers a full erase
(`\x1b[0m\x1b[2J` plus the Kitty graphics wipe `\x1b_Ga=d,d=A\x1b\\`) and clears
the transmitted-image and active-placement tables before the new cells are
painted (`src/client.rs:run`, the reader thread). That is the frame
re-baseline: after a resize the emulator's screen and image state can diverge
from the incremental model, so only a full re-baseline is trustworthy.

Whose size wins: the daemon serves one client at a time (`src/daemon.rs:run`),
so the attached client's size wins. Takeover does not reset the size: the
session keeps the previous client's `w`/`h` until the new client's first
`Resize` arrives. The path is: `src/daemon.rs:serve_control` queues `ClientMsg::DetachClient` from
`tuiui attach --takeover`, `src/daemon.rs:apply_ctl` applies it to
`SessionCore`, `src/session.rs:apply` (`ClientMsg::DetachClient`) sets
`detach_reason = Some("takeover")`, clears `client_caps`, and flags the old
client for quit, then `src/daemon.rs:run` accepts the new connection
(`core.clear_quit`, `attached = true`, `serve_client`), and `serve_client`
re-baselines at the size it already has (`comp.resize(comp.width(),
comp.height())`, `clear_pending = true`, fresh `sent_image_ids`); none of these
steps touches `SessionCore`'s `w`/`h`. The new client sends its own `Resize` from its terminal dimensions as soon as it
attaches (`src/client.rs:run`), so the new client's terminal size governs from
its first Resize frame.

## 10. Reconnect

After a dropped socket, the next attach gets a full frame, not deltas:
`src/daemon.rs:serve_client` begins every attachment with
`comp.resize(comp.width(), comp.height())`, which discards both compositor
buffers so the next `diff()` reports every cell (`src/compositor.rs:diff`),
sets `clear_pending = true` so the first frame carries `clear: true`, and
creates a fresh `sent_image_ids` set so every image blob is re-sent (all in
`src/daemon.rs:serve_client`). The client erases all cells and images on `clear`
(`src/client.rs:run`, the reader thread) and paints the full cell set.

The daemon resets its last-frame state per client inside
`src/daemon.rs:serve_client`, which `src/daemon.rs:run` invokes once per
accepted connection: the compositor buffers are recreated
(`src/compositor.rs:resize`), `clear_pending` starts true, and
`sent_image_ids` starts empty: nothing from the previous client's incremental
stream carries over.

There is no resume token or sequence number: not supported. `ClientMsg` and
`FrameMsg` carry no such field (`src/session.rs:ClientMsg`,
`src/protocol.rs:FrameMsg`); a reconnecting client simply re-attaches and
receives a fresh full frame. A plain dropped socket never sets
`Flags.detach_reason` (only `ClientMsg::DetachClient` does, section 4), so the
reconnecting client can tell a flaky-link drop from a takeover. Like any attach,
the reconnecting client sends `Resize` first (section 9), so reconnecting from a
terminal of a different size changes the session size.

Apps keep running: yes. The apphost is a separate process that outlives any one
client (`src/apphost/server.rs:run`, started by `tuiui --apphost` in
`src/main.rs:main`); the daemon's `run` loop keeps `SessionCore` alive across
attach and detach cycles (`src/daemon.rs:run`), and only `Shutdown` stops it and
kills the apps (`src/session.rs:shutdown` kills every app via `apphost.kill`,
called from `src/daemon.rs:run` when the loop exits without a reload). A dropped
socket detaches the client (`serve_client` returns when the reader thread hits
EOF, `src/daemon.rs:serve_client`), but the session and its PTY apps survive for
the next attach.

## 11. Input encoding

`ClientMsg::Key(Vec<u8>)` carries raw bytes ("Raw input bytes to forward to the
focused app", `src/session.rs:ClientMsg`); the daemon forwards them straight to
the focused app's PTY with no terminal-code translation on either side
(`src/session.rs:apply`, `ClientMsg::Key` → `self.apphost.input(aid, &bytes)`).
One exception: keyboard scrollback. Before forwarding, the daemon checks the
bytes against the xterm page/navigation keys (`src/scrollkeys.rs:classify`:
`ESC[5~`, `ESC[6~`, `ESC[5;2~`, `ESC[6;2~`, and Home/End in their `ESC[H`,
`ESC[F`, `ESC[1~`/`ESC[7~`, `ESC[4~`/`ESC[8~` and `ESC O` forms). For an app
on the main screen, PageUp/PageDown scroll its history instead of reaching
it when `page_keys_scroll` is on (default), Shift+PageUp/PageDown always do,
and Home/End jump to the top/bottom only while already scrolled back
(`src/session.rs:page_key_scroll`, deciding from the apphost's
`Frame.scroll_offset`, apphost proto v8). An app on the alternate screen
(vim, less) always gets the bytes.

The terminal client encodes keys in `src/client.rs:encode_key`, as xterm does.
A third-party client should send the same bytes. `m` is
1 + Shift + 2 x Alt + 4 x Ctrl:

| Key | plain | with modifiers |
|---|---|---|
| Up, Down, Right, Left | `ESC[A`, `B`, `C`, `D` | `ESC[1;mA` ... |
| Home, End | `ESC[H`, `ESC[F` | `ESC[1;mH`, `ESC[1;mF` |
| Insert, Delete, PageUp, PageDown | `ESC[2~`, `3`, `5`, `6` | `ESC[2;m~` ... |
| F1 to F4 | `ESC O P`, `Q`, `R`, `S` | `ESC[1;mP` ... |
| F5 to F12 | `ESC[15~`, `17`, `18`, `19`, `20`, `21`, `23`, `24` | `ESC[15;m~` ... |
| Enter, Tab, Backspace, Esc | `\r`, `\t`, 0x7f, 0x1b | Alt puts ESC in front, Shift and Ctrl change nothing |
| BackTab (Shift+Tab) | `ESC[Z` | the same |

A character is sent as UTF-8; Shift is already in the character crossterm
reports. With Ctrl, a letter becomes its control byte (Ctrl-C = 0x03), and
space, `@`, `2` = 0x00; `[`, `3` = 0x1b; `\`, `4` = 0x1c; `]`, `5` = 0x1d;
`^`, `6` = 0x1e; `_`, `7`, `/`, `-` = 0x1f; `?`, `8` = 0x7f. Any other character
is sent as if Ctrl was not held. Alt puts ESC in front of the result. Every
other key sends an empty vector.

Always send the plain arrows, Home and End as `ESC[A` and so on: the app server
turns a single one into `ESC O A` when the app has asked for application cursor
keys (DECCKM, `src/ptyhost.rs:cursor_key`).

The desktop leader is `Ctrl+Space`. Leader then plain `Space` opens the
Spotlight launcher; the leader pressed again -- `Ctrl+Space` twice, or leader
then `KeyCode::Null` -- sends `ClientMsg::Key(vec![0])`, the NUL byte, to the
focused app, so a program in a window can receive Ctrl+Space as tmux's
`send-prefix` would.

Paste: the client enables bracketed paste on the real terminal in
`Terminal::enter` (`EnableBracketedPaste`) and disables it in `Terminal`'s
`Drop` (the single restore path for detach, takeover, reload, system switch
and panic unwinding). `Event::Paste(text)` is sent as one
`ClientMsg::Key(ESC[200~ text ESC[201~)` (`paste::paste_bytes`; no new
variant). It is dropped while a tuiui widget or text field has the keyboard
(`paste::paste_reaches_app` over the `Flags`). In the daemon's `Key` branch,
`paste::prepare_paste` forwards a single frame unchanged only if the focused
app enabled DECSET 2004, otherwise it strips the markers so the app gets
plain text. The mode rides apphost proto v6 as `HostEvt::Frame.bracketed_paste`
(`#[serde(default)]`; an old apphost reads as false, so markers are stripped,
the previous behaviour).

Mouse: `src/client.rs:route_mouse` sends `ClientMsg::MouseInput(ev)` (raw
passthrough to the focused app's PTY) when the pointer is in `f.app_area`;
otherwise it emits the WM chrome variants `MouseDown`, `MouseUp`, `MouseDrag`,
`MouseDouble`, `MouseRightDown`, and the wheel sends `ScrollAt` (or panel scroll
for store, filemanager, logs). `src/client.rs:to_mouse_input` maps crossterm
mouse events to `MouseInput`.

IME and composed text: not supported as such. There is no IME or
composition-event handling. Text that crossterm reports as a single
`KeyCode::Char` (including composed characters) goes over the wire as UTF-8
bytes in `Key` (`src/client.rs:encode_key`); dedicated composition or IME events
do not exist.

## 12. Backpressure

There is no backpressure protocol and no frame queue. The render loop sends
exactly one frame per tick (`std::thread::sleep(Duration::from_millis(16))` in
`src/daemon.rs:serve_client`), and each frame is `comp.diff()` (every cell that
differs from the last committed front buffer, `src/compositor.rs:diff`),
serialised to one JSON line and written with a blocking `write_all`
(`src/daemon.rs:serve_client`). After the write succeeds, `comp.commit()`
promotes the back buffer to front (`src/compositor.rs:commit`), so the "last
sent" state is always the latest state: if a slow client falls behind, the
render loop blocks in `write_all` so no further frame is produced until the
write completes, and the next `diff()` is taken against the last committed
frame. No frames are queued or overwritten and no backlog builds; the cost is
that a slow client's writes stall the daemon's render loop.

On a write error the client is dropped: `if writer.write_all(&buf).is_err() {
return; }` (`src/daemon.rs:serve_client`), `serve_client` ends, the session and
its apps keep running, and the client may re-attach (section 10).

## 13. Scripting tuiui

The `tuiui` binary doubles as a scripting CLI; none of these need a terminal
except `tuiui view`, which renders full-screen in the current one.

- `tuiui view [--resize|--force-resize] [--read-only] <app>`: subscribe to one
  app and render it full-screen in the current terminal. `--read-only` makes
  the viewer a watch-only sink: it forwards only `Watch` and `ReadText`
  requests and drops every other `HostReq` variant (input, paste, mouse,
  resize, kill, respawn, metadata, shutdown, spawn, list). In read-only mode
  the viewer also never sends `Resize`, even with `--resize`/`--force-resize`,
  because app size is shared state; it renders the app at its own size and
  shows a `read-only` status line. The tuiui leader (`Ctrl+Space` then `q`)
  still detaches/quits the viewer locally. Read-only mode takes a numeric app
  id only (resolving a name needs `ListApps`, which the sink drops; exit 2), and
  forwards a `Watch`/`ReadText` only for that one app.

- `tuiui start [--size COLSxROWS] [--json]`: start the daemon detached and headless. Idempotent.
  `--size` sets the provisional desktop size for this start (cols 40..=1000,
  rows 10..=500, else exit 2); it beats the `headless_size` config key
  (default `160x45`) and travels to the daemon in `TUIUI_HEADLESS_SIZE`. When a
  daemon is already running it prints a one-line note that `--size` applies
  only to a fresh start and still exits 0. A client that attaches later
  resizes the desktop to its own terminal; maximized windows follow.
  Exit 0 and prints `tuiui: started` (or `tuiui: already running`); with
  `--json`, `{"started":true|false,"running":true}`. Exit 1 with a message on
  stderr if the daemon does not answer within 5 seconds.
  Once the daemon is up (also when it already was), it launches every enabled
  saved seat of this instance that has no live app with its launch name, after
  the stdout line and with progress on stderr. Exit 1 if one could not be
  started; the daemon and the other seats are up. An unreadable `seats.toml` is
  exit 1 before anything is started. Run by `tuiui-seats.service`, it may leave
  the seats closed, with exit 0 (see "Saved seats after a start of the machine").
- `tuiui seat add <name> [--cwd DIR] [--max] [--answer 'TEXT=KEYS'] [--answer-timeout SECS] -- <cmd> [args...]`,
  `seat list [--json]`, `seat remove <name>`, `seat start <name>|--all`,
  `seat stop [--confirm CODE] [--json] <name>|--all`: saved seats, kept in `seats.toml` beside
  `config.toml`. The daemon knows nothing about them: the CLI launches a seat
  with the same `ClientMsg::Launch` as `tuiui launch` and ends it with
  `HostReq::Kill`. `list --json` prints an array of `{"name","cwd","max",
  "command","args","answers","answer_timeout","enabled","running"}`; no app
  server is not an error there, nothing is running then. `answers` holds the
  `--answer` rules as typed (`TEXT=KEYS`), sent with every launch of the seat;
  `answer_timeout` is the seconds in effect, 60 when none was saved. Exit 2
  for a usage error or an argument that looks like a credential, 1 for anything
  else that fails.
- `tuiui launch [--place <id>] [--cwd DIR] [--name NAME] [--max] [--json] [--answer 'TEXT=KEYS'] [--answer-timeout SECS] <cmd> [args...]`:
  open an app window in the running desktop. Flags are accepted in any order
  but only BEFORE the command (`--` also ends them); everything from the
  command on goes to the app untouched, so `tuiui launch echo --json` passes
  `--json` to `echo`. `--cwd` starts the app in DIR (a relative path is
  resolved against the CLI's current directory; exit 2 if it is not an
  existing directory). `--name` sets the launch name (default: the command
  basename): the dock name, the window's first label, and the app's permanent
  address, which `tuiui ps --json` reports as `launch_name`. With an explicit
  `--name`, exit 1 and launch nothing when a running app already has that
  launch name (two launches racing can both pass this check); exit 2 for an
  empty name or a number.
  `--max` opens the window maximized (filling the work area) whatever
  `launch_maximized` says, and sizes the PTY to that rect; it travels as
  `Launch.maximized` (`#[serde(default)]`, false when absent).
  `--answer 'TEXT=KEYS'` (repeatable) adds a rule that answers the app's own
  confirmation prompt with no one watching: when TEXT appears on one screen
  line for at least 250 ms across two reads, the daemon sends KEYS (sendkeys
  names: `Enter`, `Down Enter`, …) once. A rule ends when it fires, at its
  timeout, or when the person types into the app; one that never matched is
  listed in `tuiui ps --json` as `answers_unmatched`. Include the selection
  marker in TEXT (e.g. `❯ 1. Yes=Enter`): some prompts start on "No", and a
  bare Enter would answer no. `--answer-timeout SECS` is how long a rule may
  wait (default 60, accepted 1 to 600; `0` on the command line is a usage
  error); only the wire field `Launch.answer_timeout` treats 0 as the 60 s
  default. Both travel as `Launch.answers` and `Launch.answer_timeout`.
  `--place` runs it through the `remote_launch` hook. The CLI sends `Launch`,
  asks the desktop which app it opened (next paragraph), and prints `launched
  app <id>` or, with `--json`, `{"app":ID,"pid":PID|null,"name":"NAME"}`, also
  for a program that has already ended. For a running one it waits up to 3 s
  more until the app carries its launch name, so that `send NAME` works
  straight away. Exit 1 with one stderr line if no daemon is running, the app
  could not be opened, or the desktop did not say within 5 s which app it
  opened (10 s while no app server is running); the app may still open then, so
  look at `tuiui ps` first. Exit 2 on a usage error. It works with no client
  attached.
  The `Launch` message carries a random `token`. `launch` then asks on a control
  connection of its own with `{"LaunchResult":{"token":T}}` and reads one JSON
  line: `{"token":T,"app":N,"pid":P}`, `{"token":T,"error":"..."}` or
  `{"token":T,"waiting":true}` (ask again; a token the desktop does not know gets
  this answer too). The desktop keeps the last 64 launches. An older desktop
  closes the connection without an answer; the CLI then compares the app list
  before and after, every 100 ms, where a program that ends at once can be
  missed. `token` is optional in `Launch`.
- `tuiui ps --json`: list hosted apps.
- `tuiui ps --watch --json`: the list as a live stream, see
  [below](#live-list-tuiui-ps---watch---json).
- `tuiui text <app> [--from N] [--count N]`: print an app's scrollback as text.
- `tuiui capture <app> [--lines N] [--json]`: print the last N lines of an
  app's screen (default: the app's current rows), trailing blank lines
  trimmed, like `tmux capture-pane -p`. With `--json`,
  `{"app":ID,"lines":[...]}`. An app with no text yet prints nothing.
  Exit 0; 1 for no apphost, an unknown app id, an
  apphost older than protocol v4 or a timeout; 2 for bad arguments.
- `tuiui restart [--confirm CODE] <app> [--cwd DIR] [--json] [-- <cmd> [args...]]`: replace
  the program in an app's pane, keeping its window, app id, label and dock
  entry. `--json` and `--cwd` are recognised only BEFORE `--`; everything
  after it is the new command, passed through untouched (`tuiui restart 5 --
  echo --json` gives `echo` the `--json`). With no command, or a bare `--`,
  the app's previous command, arguments and directory are reused; `--cwd`
  alone relaunches the previous command somewhere else. It prints `restarted
  app <id> (pid <pid>)` (`-` when the pid is unknown) or, with `--json`,
  `{"app":ID,"pid":PID|null}`. Exit 0; 1 for no apphost, an unknown app id
  (`no app <id>`), a command that cannot start (the old program keeps
  running), an apphost older than protocol v7 (`tuiui: the running app server
  is too old for restart (proto N, needs 7). ...`), a bad or missing roster,
  or the 5 second deadline; 2 for bad arguments. See "Respawn" below.
- `tuiui send <app> [--enter] [--keys] [--json] [--] <text...>`: write input
  to an app's PTY. The text words are joined with single spaces. `--enter`,
  `--keys` and `--json` are recognised only BEFORE `--`, so `tuiui send 5 --
  --json` sends the literal text `--json`. `--enter` appends `\r` after the
  text. `--keys` reads the text as space-separated, tmux-style key names, each
  encoded to its bytes: `Enter`, `Tab`, `Esc`/`Escape`, `Space`, `BSpace`,
  `Up`, `Down`, `Left`, `Right`, `Home`, `End`, `PageUp`, `PageDown`, `C-<letter>`
  (control byte, `C-c` is 0x03) and `M-<char>` (ESC then the char); an unknown
  name exits 2 and sends nothing. Prints nothing on success; with `--json`,
  `{"app":ID,"bytes":N}` where N is the number of bytes queued for the app
  (it may not have read them yet). Exit 1 for no apphost, an unknown or exited
  app, a timeout, or an app that is not reading and whose input queue (1 MiB)
  is full: stderr then says what was not sent; 2 for bad arguments, an unknown
  key name or text over 192 KiB.

  Wire path: one `HostReq::Input { app, bytes, req_id }` on the apphost socket
  per write (the text, then the `\r`), each answered as described under "Input"
  below. Any apphost version accepts it; one older than v12 does not answer, and
  the CLI then makes a `ListApps` round trip instead. Bracketed paste rule:
  text that contains a newline or is longer than 256 bytes (the payload only,
  not the paste markers) is wrapped in `ESC[200~` ... `ESC[201~` ONLY if the
  app's latest `Frame` has `bracketed_paste` true (protocol v6+). The CLI
  subscribes to that app's frames and waits up to 300 ms for the first one;
  if none arrives, or the app has not enabled DECSET 2004, the text is sent
  raw. `--keys` text is never wrapped. The `\r` from `--enter` goes after the
  closing marker.
- `tuiui kill-app [--confirm CODE] [--json] <app|all>`: close one hosted app
  (`all` reaps exited apps, which needs no confirmation).
- `tuiui wait <app> --for STATE[,STATE...]|change [--after MS] [--timeout SECS] [--json]`:
  poll the app's agent state until a requested state is reached, print it,
  and exit 0. `STATE` is one of `idle`, `blocked`, `working`, `paused`,
  `exited`; `paused` has no time, so `--after` never lets it through;
  `change` returns on any state transition. `--after MS` makes a state count
  only once its `state_since` (ms) is greater than MS, which avoids the
  stale-idle trap right after `tuiui send`; without it, a state that already
  holds returns at once. Exit 3 on timeout (default 600 s), exit 4 when the
  app exits (unless `exited` was asked for), exit 1 for no such app or no
  apphost, exit 2 on a usage error. Each poll opens a fresh short-lived
  apphost connection; none is held open past 9 s (3 s without a byte). With
  `--json`, prints `{"app":N,"state":..,"state_since":N}`.
- `tuiui version [--json]`: print the version and protocol numbers.
- `tuiui kill [--confirm CODE] [--json]`: stop the daemon and the apphost.

**Confirming a stop.** `kill`, `kill-app`, `restart`, `seat stop`, `service
uninstall` and, on macOS, `service install` end running apps, so they ask. With
stdin and stderr on a terminal, outside every tuiui app and without `--json`,
the question is `[y/N]`. Everybody else is refused: exit 6, nothing stopped, the
question on stderr. With `--json` the refusal is one line on stdout instead
(not for `service`):
`{"stopped":false,"reason":"confirm"|"changed","command","instance",
"app_server":bool,"sessions":[{"id","name","cmd","pid","started","state",
"caller"}]|null,"caller_inside":bool,"confirm":CODE,"confirm_command"}`.
`app_server` says that the app server ends too, `sessions` is `null` when it
does not say what it runs, and `caller` marks the app the command runs in.
`--confirm CODE` carries the stop out if the code still fits. It is made from
the command, its arguments, the instance, and the pid and start time of the
server and of every app that would end; titles and states do not change it. If
it does not fit, the answer is a new refusal with `"reason":"changed"`. Nothing
to end means no question. After a confirmed stop, `kill`, `kill-app` and `seat
stop` wait until the processes are gone, 10 s at most, and print a line with
`"stopped":true` for `--json`; `restart` prints what is described above. If a
process still runs, `kill` and `kill-app` exit 1, with `--json`:
`{"stopped":false,"reason":"still running",..}`. For `kill` that also holds while
either socket still answers (`"answering"` names whose): a server whose pid or
start time cannot be read is in no note, so it refuses the stop.

**The note of a confirmed stop.** The daemon and the apphost carry out
`Shutdown` only if the file `stop-confirmed` in the instance directory names
them: `{"time":SECONDS,"processes":[{"pid":N,"started":N}]}`, mode 0600, written
under a temporary name and renamed. `started` is the start time as the system
counts it. The note is good for 60 s. One that is missing, unreadable, older,
from the future or for another process counts as none: nothing ends, and the log
and a notice on screen name the sender (pid and program). `Shutdown` from an
attached client opens the Shut Down dialog. Where the system tells no start
times, no note is needed.

An apphost older than this rule ends on any `Shutdown`. If systemd ran it, it
exited with code 0 and no note names it, the daemon starts the next one and
opens the saved seats that ran. It does so 3 times within 600 s, counted in the
file `comebacks` in the instance directory, `{"times":[SECONDS,..],"off":BOOL}`.
Then `off` is true and none is started: `tuiui ps` exits 1 and says so on
stderr. Opening an app starts one but keeps the count; `tuiui start` removes the
file.

**Saved seats after a start of the machine.** Only the `tuiui start` that
`tuiui-seats.service` runs asks, and only if `/etc/taos/asks-before-seats`
exists. The answer is the file `/run/taos/tuiui-seats`, two lines:

    boot=<boot id>:<start time of process 1>
    seats=open|wait

The boot id is `/proc/sys/kernel/random/boot_id`, the start time is field 22 of
`/proc/1/stat`, both as seen inside the machine or container that tuiui runs in.
The file and its folder must belong to root and be writable for nobody else, and
neither may be a link. Write it under another name and rename it. An answer that
fails any of this, or is for another start, counts as none, and tuiui looks again
every 0.5 s. `open` opens the seats. `wait`, or no answer within 60 s, leaves them
closed: the daemon runs, and the reason is in the file `seats-closed` in the
instance directory (`{"start":..,"why":LINE,"seats":[NAME,..]}`), in the log, in
a notice, in `tuiui ps --json` as `"seats_closed"`, a line of text or null, and
in `tuiui ps --watch --json` as the event `seats`. The line names no seat and no
folder. It is null again when none of those seats is still closed: `tuiui start`
opened them all, or each was opened with `tuiui seat start`, stopped or removed.
`wait` is final: the service does not look again. To open the seats later, run
`tuiui start` as that person.

**Help and mistakes.** `--help` or `-h` after any command prints how to use it
and never runs it. In `launch`, `seat add` and `restart`, what follows the
program or `--` belongs to that program. An unknown flag or a word too many is
exit 2, and nothing was done.

**App targets.** Every command above that takes `<app>` (`text`, `capture`,
`restart`, `send`, `kill-app`, `view`, `wait`) accepts an app id or an app name, like a
tmux target, because ids change when the app server restarts. A name is the
`launch_name` or the current `name` in `tuiui ps --json`; the launch name never
changes, so scripts should use it. Rules, in order: a target that parses as a
number is an id, even if some app is named "5" (so numeric ids behave as they
always did, and an unknown one keeps that command's `no app N` error); else an
exact launch name wins, so an app cannot take another app's address by setting
its title; else an exact current name wins; else a unique case-insensitive
prefix of either name wins. If several apps share the launch name, running ones
come before exited ones, then the one whose current name is also the target
wins. Anything else that matches several apps is ambiguous. No match exits 1 with `tuiui: no app named <x> (see tuiui ps)`; an
ambiguous target exits 2 with `tuiui: <x> matches apps <id1>, <id2>; use an
id`. In `send` and `restart` only the app position is resolved; the text and
the command after `--` are never touched. Example: `tuiui send taosmd-dev
--enter "hi"`.

**No terminal, no waiting.** Only bare `tuiui`, `tuiui open`, `tuiui attach`
and `tuiui view` are interactive: with stdin not a TTY they exit 2 at once with
`tuiui: needs a terminal (stdin is not a TTY); use tuiui start / tuiui launch
from scripts`, before spawning a daemon or connecting to anything. Every other
subcommand reads and writes its sockets with a 3 second timeout, so it cannot
hang.

Exit codes: 0 success; 1 failure (no daemon or apphost running, timeout or a
busy pre-v3 apphost, unknown app id), with exactly one line on stderr; 2 usage
error or a missing terminal; 6 nothing was stopped, because nobody confirmed it
(see "Confirming a stop").
`tuiui ps --json` prints `{"proto":N,"instance":DIR,"seats_closed":LINE|null,"apps":[...]}`, where
`instance` is this instance's socket directory (the same path its daemon and
apphost carry on argv as `--instance <dir>`, and the value `tuiui --instance
<dir> <command>` takes to reach exactly this instance). Besides the existing keys
(`id`, `pid`, `cmd`, `args`, `alive`, `age_secs`, `cols`, `rows`, `group`,
`label`, `app_title`, `user_renamed`, `on_desktop`, `minimized`, `claude`)
each row has `launch_name`, the app's permanent address (the same value as
`group`), `name`, what the window is called now (the label, else the dock
group, else the command basename; never empty), and `cwd`, the
directory the app was spawned in (`null` when the apphost predates protocol
v5). Each row also reports the app's agent state: `state` is `working`,
`idle`, `blocked` or `exited` for a Claude Code session (from
`~/.claude/sessions/<pid>.json`, never a screen-text guess) and `unknown`
otherwise; `state_since` is the session's `statusUpdatedAt` in ms (0 when
unknown); and `waiting_for` is what a `waiting` session is waiting for, or
`null`. Each row also carries `answers_unmatched`, the `tuiui launch --answer`
rules that ended without matching (timed out or cancelled by the person), as a
list of their TEXT; empty for every app that was not launched with `--answer`.

`tool` is the coding tool in the app's terminal now, whether tuiui started it
or a person typed its name into a shell: `claude`, `kilo`, `grok`,
`antigravity`, `hermes`, `codex`, `cursor`, `opencode`, `pi`, `command-code`,
`devin`, `muse-code`, `amp` or `copilot`, else `null`. It comes from the system
(which program is in front in that terminal), never from screen text.
`tool_pid` with `tool_started` names one run of it, and `tool_cwd` is its own
working directory, while `cwd` stays the one the app started in. `started` is
the start time of the app's own process, `null` once it has exited. Both start times are in the system's
own unit: compare them for equality only. When the tool is stopped, e.g. with
`Ctrl+Z`, `state` is `paused` and `state_since` 0. That 0 is no value for
`wait --after`: text sent now reaches the shell or waits, so send nothing until
the tool runs again. `state` is that of `tool`; it
is known only for Claude Code, and `unknown` for every other running tool.

Not seen: a tool on another machine or in a container that the terminal is
connected to, one inside `tmux` or `screen`, one in the background, and one
that runs under another name. Another program with exactly a tool's name counts
as the tool. `app_title`, `label` and `name` end after 1 KB. Clients should
accept new names and states.

### Live list (`tuiui ps --watch --json`)

One JSON object per line, until the app server ends or the reader closes the
pipe:

```
{"event":"hello","proto":12,"mode":"poll","instance":DIR,"server":{"pid":410,"started":88123}}
{"event":"seats","closed":null}
{"event":"app","app":{ ...one row of `ps --json`, without `args`... }}
{"event":"ready"}
{"event":"gone","id":3,"pid":4100,"started":90210}
{"event":"ping"}
{"event":"server_gone"}
```

- `hello` comes first: forget every row of that instance. `server` names one run
  of the app server; app ids start from 1 again in the next.
- `seats` comes once between `hello` and `ready`, and again when it changes:
  `closed` is the line that says why saved seats were left closed at the start of
  the machine, or null (see "Saved seats after a start of the machine").
- `app` is always the whole row, new or changed, only without `args`: launch
  arguments can hold secrets. After one line for every
  present app comes `ready`.
- Skip an event you do not know: a later version may add more.
- `gone`: the app left the list. A tool that ends in a shell that stays open is
  not `gone`: the row comes again with `tool` `null`.
- `ping` comes after 20 seconds without another line.
- `server_gone` is the last line, exit 5: start the command again. `tuiui
  reload` does not end the stream.
- Every field but `age_secs` counts as a change. Lines for a new title alone
  come at most every 2 seconds per app.

It looks once a second (`mode` is `poll`) and works with every app server that
answers `ps`. Exit 1: no app server at the start, or it runs but gives no answer
for 15 seconds. A reader that stops reading only holds up its own stream and gets
the present state when it reads again. Exit 2: `--watch` without `--json`, or another argument. A state
is information only: it approves nothing and does not prove who reported it.

### Input (`PROTO_VERSION` 12)

`HostReq::Input { app, bytes, req_id }` queues `bytes` for the app and never
waits for it to read them. At most 1 MiB waits for one app; a message that does
not fit is dropped whole. The sender, and only the sender, is told with
`HostEvt::InputDone { req_id, app, outcome }`:

- `Queued`: waiting for the app, or already read by it.
- `Full`: dropped, the app is not reading and its queue is full.
- `EnterHeld`: see below; nothing was sent.
- `Gone`: no such app, or it has exited.

With a `req_id` every input is answered. Without one (`req_id` absent or 0, what
the desktop and `tuiui view` send) only `Full` and `EnterHeld` are, with
`req_id` 0; both then show a line over the bottom row for 6 seconds.

**Held Enter.** When text was dropped, the Enter after it would submit whatever
the app had before. So the next lone `\r` from the same connection is held back,
once; a second one goes through. Text of more than one byte that is queued in
between lifts it, and so does a respawn of the app. A dropped mouse report or a
dropped Enter holds nothing.

An apphost older than v12 ignores `req_id` and never answers, so check the
roster `proto >= 12` before waiting for `InputDone`.

### Respawn (apphost protocol v7)

`tuiui restart` talks to the apphost directly with `HostReq::Respawn { req_id,
app, cmd, args, cwd }`, where each of `cmd`, `args` and `cwd` is optional
(`#[serde(default)]`) and `None` means "reuse the previous launch value". The
reply goes only to the requesting connection: `HostEvt::Respawned { req_id,
app, pid }` on success, or the existing `HostEvt::SpawnFailed { req_id, error }`
(`no app <id>` for an unknown app, or the spawn error).

Since `PROTO_VERSION` 10 (tsk-cwqmjh), a successful respawn is ALSO broadcast
as `HostEvt::Respawned { req_id: 0, app, pid }` to EVERY connection BEFORE the
new run's first frame, so a frontend that did not ask for the respawn still
learns the app's run changed (and can end its pending `--answer` rules).
`req_id: 0` marks an unsolicited broadcast: a request's `req_id` is never 0, so
a frontend completes no pending request with it. The broadcast is sent to
viewers (`Watch` connections) too. Each connection tracks the respawn total it
has already seen (seeded at its roster), so a late connection does not get a
stale `Respawned` for a run it already joined.

The apphost spawns the new child first, at the app's current size. Only if
that succeeds does it swap the new PTY and a fresh emulator into the SAME
`AppId` slot (scrollback starts empty), update the stored command and
directory (what `ps` and the roster show), then kill the old child and wait up
to 2 seconds for it to exit. All of this happens under the host lock, so no
connection sees the app as dead and the daemon's `reap_dead` does not close its
window. Window metadata is untouched.

`Respawn` arrived in `PROTO_VERSION` 7 (the current value is 12: v8 adds
`HostEvt::Frame.scroll_offset`, v9 `HostEvt::Gone.exit`, v10 the respawn
broadcast and the wide-char spacer columns, v11 `Roster.build` and
`ReplaceIfIdle`, v12 the answer to `Input`, each read as the old behaviour by
an older apphost) and `MIN_COMPAT` is unchanged: the daemon never sends
`Respawn`, and an apphost older than v7 skips the unparseable request line and
never answers, so the CLI checks the roster `proto >= 7` before sending it.

Since `PROTO_VERSION` 10 (tsk-cwqmjh), the `CellBuffer` carried by
`HostEvt::Frame.grid` has a `#[serde(default)]` `spacers` list: the sorted flat
cell indices (`y * width + x`, as `u32`) of the wide-char spacer columns (the
second column a wide char occupies, which the app never wrote and the emulator
fills). The list is sparse, and the app server leaves the key out entirely when
it is empty, so a frame with no wide char is no bigger than before. A reader skips
those columns instead of reading them as spaces, so a prompt's words on either
side of a wide char still match as one row (`tuiui launch --answer`). Real
spaces the app wrote are not spacers and stay. The field is empty (no spacers)
when omitted, which is the old behaviour, so an older apphost and an older
reader keep working; `MIN_COMPAT` is unchanged.
