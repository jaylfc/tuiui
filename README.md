# tuiui

<p align="center">
  <img src="assets/tuiui.png" alt="tuiui — a desktop environment running inside a terminal: floating windows, a dock, a menubar tray, and a mouse cursor" width="900">
</p>

**A desktop environment for the terminal.** tuiui is a windowing shell that runs *inside* a terminal: floating, overlapping windows — each hosting a real terminal application — with a mouse cursor, a top menubar + status tray, a bottom dock, configurable grid tiling, an app launcher, and an app store backed by the [awesome-tuis](https://github.com/rothgar/awesome-tuis) catalog.

It's a multiplexer at heart — like tmux, but with windows and a mouse: apps run as real child processes in PTYs, composited into windows, and **kept alive by a background daemon**. Detach and reattach from any terminal — or over SSH from another machine — and your whole desktop is exactly where you left it. Built from scratch in Rust.

> **Status: active development.** The shell, window management, a persistent daemon that runs apps in a **separate process so they survive a UI reload/update**, mouse passthrough into apps, an app launcher + store, a file manager, desktop icons, settings, theming, a macOS-style status tray, and configurable grid tiling all work today. GUI/Wayland streaming is on the roadmap below.

## What works today

- **Floating, overlapping windows** with drop shadows, each running a real TUI (btop, a shell, vim, …) in its own pseudo-terminal.
- **Faithful rendering** via a full terminal emulator ([`alacritty_terminal`](https://docs.rs/alacritty_terminal)) — even demanding apps like btop render correctly.
- **Mouse-driven**: drag titlebars to move, drag edges to resize, click the dock to focus, click titlebar buttons to minimize/maximize/close, and **scroll the wheel** over any app window to page back through its scrollback (typing snaps back to the live bottom). The mouse also **passes through into apps** that request it (btop, yazi, lazygit, vim with `mouse=a`): clicks, drag, scroll, and modifiers, in both windowed and full-screen views.
- **Configurable grid tiling** — set a rows×columns grid (e.g. 2×3 for an ultra-wide) and use drag-to-cell snapping (with a live preview), a one-key *tile-all*, an *auto-tile* mode, or send a window straight to a numbered cell.
- **Menubar status tray** — clock + date, CPU/memory, volume, WiFi, Bluetooth, and battery (Linux sysfs / macOS `pmset`), with click-through popovers that control the **host's** volume, switch to a known WiFi network, and connect a paired Bluetooth device. Clicking the clock opens a **month calendar** (today highlighted, `◂ ▸` to browse months) that also shows your **upcoming events** and underlines their days when [`khal`](https://github.com/pimutils/khal) is installed.
- **Notifications** — when a background or minimized app rings the terminal bell, its dock pill gets an attention dot and a 🔔 counter appears in the tray; the popover lists who rang and when — click an entry to jump to that window. Apps that copy via **OSC 52** (vim, tmux, …) have their clipboard forwarded to your real terminal.
- **Native image viewing**: real raster images inside windows via the Kitty graphics protocol (Ghostty/Kitty/WezTerm), with a cell placeholder fallback elsewhere. Open one with a launcher entry `command = "@image"`, `args = ["~/pic.png"]`, or from a script with `tuiui msg '{"OpenImage":"/path/to/pic.png"}'`.
- **File manager** — a native, mouse-and-keyboard file browser (launcher entry **Files**, or `@files`): **icon-grid, list, and Miller-columns** views, **desktop-style icon tiles + image thumbnails** (via the Kitty graphics layer), a **preview pane** (text head / PDF text / metadata), **tabs**, **Get Info** (size, kind, Unix permissions, symlink target), folder navigation with history, single/ctrl/shift selection, new folder, rename, copy/cut/paste, and **delete-to-Trash** (never a hard delete). Double-click/Enter opens each file with its default app; **right-click an entry** for the context menu (open / rename / delete / copy / …).
- **Default Apps** — a configurable file-type → app map (**Settings → Default Apps**): images open in the built-in viewer, text/code in your `$EDITOR`, and you can cycle the handler for each role. The file manager uses it to open files "just like a real OS."
- **Desktop icons** — clickable icons on the wallpaper, merged from your live `~/Desktop` folder and pinned shortcuts, **auto-refreshing within ~2s** when something else (a terminal, the file manager) changes the folder. Double-click to open (via Default Apps), drag to rearrange (snaps to a grid, positions persisted), and right-click for a context menu (open / rename / move to Trash / new folder). Image files show thumbnails on Kitty-graphics terminals.
- **App launcher** — a Windows-95-style **cascading menu** (a one-click **Shell** quick-launch first, then categories that fly out submenus of apps on hover/arrow) *and* a Spotlight search overlay. Navigate the cascade by mouse (hover to open, click to launch) or keyboard (`↑/↓`, `→` into a submenu, `←` back, `Enter` to launch). A **`+` button** at the dock's bottom-left opens a new shell instantly. Installed catalog apps that are **CLI tools rather than TUIs** (gum, himalaya, khal, …) show a **`CLI` tag** and launch into a shell with the tool's `--help` printed first — ready to use, instead of a window that runs-and-exits.
- **App store** — browse/search/install from a curated, **100%-verified** catalog of **600+** TUIs — including a dedicated **AI** category (Claude Code, Gemini CLI, Aider, opencode, Codex, Crush, Goose, …) and a full **terminal office suite** (word processor, spreadsheets, presentations, email, calendar, contacts, notes) — OS-aware so Linux-only tools never show on macOS and vice-versa. If an app needs a toolchain you don't have (Go, Rust, Node, Python), the installer **detects it and offers to install it first**.
- **Custom apps** — add your own launcher entries (name + command) from **Settings → Apps**.
- **Working-directory picker** — launching a coding agent (Claude Code, Aider, …) opens a browsable file-tree so it starts in the project you choose; remembers recent directories. Installing Claude Code also adds a **Claude Code ⚠️** launcher variant running `--dangerously-skip-permissions` — behind a **warning dialog** so it's never launched by accident (your own `[[launcher]]` entries can set a `warn` message too).
- **Theming** — four built-in palettes (midnight, nord, gruvbox, dracula), switchable live from **Settings → Appearance**.
- **Dock app-grouping + window rename** — windows of the same app collapse into one dock pill with a colored **letter badge** (per-app color, configurable in `[dock.badges]`); click a grouped pill to choose between its windows. **Right-click a pill** for a context menu (minimise / maximise / close / reset size — Reset re-centres a stranded or mis-sized window at half the work area). **Rename** any window (double-click its titlebar or `Ctrl+Space r`) — the label changes but it stays grouped with its app.
- **Simple view mode** — a top-bar toggle (`⊞` desktop ⇄ `▦` simple) that flips to a tmux-style full-screen-single-app view (no window decorations), keeping the menubar + dock; the dock is your app switcher. Same running apps in both modes.
- **Persistent daemon + thin client, with live updates** (tmux-style): apps run in a separate **apphost** process and survive client detach, SSH disconnects, **and a frontend reload**: update the binary and **reload the UI without killing your apps** (menubar **Restart**, `tuiui reload`, or **Settings → Update & Reload**). Closing an app window (titlebar **✕**) asks **Detach / Kill / Cancel**: Detach (the default, `Enter` or `y`) minimizes the window and keeps the app running, **Kill** (click) closes it and ends the process, `Esc` or `n` cancels; built-in panels (Store/Settings/Files) close without asking. Every close is logged with its cause in `~/tuiui-debug.log`. `tuiui kill` stops everything (daemon + apphost), and works even while a client is attached.
- **Scriptable from any shell**: `tuiui start` runs the desktop headless, `tuiui launch` opens apps (`--cwd`, `--name`, `--max`, `--json`), `tuiui ps --json` lists them with their name, directory, coding tool and agent state (`tuiui ps --watch --json` keeps printing every change), `tuiui send` types into an app, `tuiui capture` / `tuiui text` read its screen or scrollback, `tuiui wait` blocks until a Claude Code app is idle, blocked or exited, `tuiui restart` swaps the program in a pane, and `tuiui view` / `tuiui open` show one app or the whole desktop in another terminal (only those two, `attach` and bare `tuiui` need a terminal). Apps are addressed by id or name; see [Scripting](#scripting).
- **Bare-console mouse (Linux)** — on a raw Linux VT with no GUI terminal, tuiui reads the mouse directly from the **gpm** daemon (`apt install gpm`); see [the gpm section](#mouse-on-a-bare-linux-console-gpm).
- **In-app updater** — check for and install updates from **Settings → Updates**. The default **main** channel installs the latest **prebuilt release** (a fast download, not a source recompile), reloads, and reopens Settings on the Updates screen — apps intact. A **dev** channel (toggle in the same section) tracks the dev branch from source for testing. Mouse-clickable. Updates never close your running apps. After an update the daemon also replaces an app server still on the older build on its own, as soon as it owns no running app (and **Settings → Updates** shows a **Restart app server** row if it is still busy), so you no longer have to run `tuiui kill` by hand to pick up an app-server fix (this needs an app server from 0.3.1 or later; for an older one, save your work and use that row once); if an update ever needed the restart while apps were running, a **safety dialog** warns you first and lets you save your work.
- **Systems switcher** — hop between tuiui sessions on different machines from the power menu (**host name ▾ → Systems**). Saved machines show a live **●/○ reachability dot** and switch in one click, over **[mosh](https://mosh.org)** when both machines have it and over ssh otherwise (see [Switching with mosh](#switching-with-mosh)); **+ Add Remote…** asks for an ssh target (+ optional password and per-system theme), then transfers your SSH key (`ssh-copy-id`, generating one if needed), installs tuiui on the remote (mac / Linux / WSL2) plus **gpm** for console mouse, and connects. Exiting the remote session drops you straight back into your local desktop — whose apps never stopped. Each system can carry its **own theme**, applied on attach via `TUIUI_THEME`. Passwords are used once for the key copy (via `sshpass`, which the installer sets up) and never saved.
- **Remote files** — every saved system gets a **Files on <name>** entry in the launcher (Systems category): browse the remote machine's disk over ssh, make/rename/trash folders, and **copy files between machines** — `Ctrl+C` in one window, `Ctrl+V` in another, and tuiui runs the `scp` in the background (local↔remote and remote↔remote via `scp -3`).
- **AI assistant** — the **✦** menubar button opens a persistent chat panel (or a floating window — pick in **Settings → Assistant**) running **[opencode](https://opencode.ai)**: one model-agnostic (Claude / GPT / Gemini / local via Ollama), MCP-extensible CLI rather than a menu of frameworks. The agent's instructions live in the repo's [`agent/`](agent/) pack — embedded in the binary and stamped as `AGENTS.md` into `~/.local/share/tuiui/assistant/` on every launch (the convention opencode reads), and that folder is forced as the agent's cwd. The briefing covers its role, the desktop-control CLI (`tuiui launch/tile/theme/msg`), the logs, the repo (so it can fix bugs and open PRs), **and all your saved systems** — so the agent can ssh/scp across your machines ("get that file from my ubuntu box onto this desktop") with the keys Add Remote already installed; the systems list is synced to remotes during setup so the assistant knows the same machines everywhere. The chat survives detach and reloads; install opencode from the Store with setup tips shown in the detail pane. Want broader OS/computer-use control? Add an MCP server in opencode's config — the panel inherits it. **Switch the agent between opencode and hermes in Settings → Assistant** (or point the panel at any other binary via `assistant_command` in config.toml).
- **Logs viewer** — launcher → **tuiui → Logs** opens a live view of `~/tuiui-debug.log` (logging is always on): scroll with `↑/↓/PgUp/PgDn` or the wheel, press **`c` to copy the log to your terminal's clipboard** (OSC 52 — works in Ghostty/Kitty/WezTerm, even over ssh), `r` to refresh. Perfect for pasting into a bug report.

## Controls

tuiui uses a **leader key** (`Ctrl+Space`) so its shortcuts never collide with macOS, your terminal, or the focused app. Press the leader, release, then a key:

| Shortcut | Action | Script / API |
|---|---|---|
| `Ctrl+Space` then `Space` | Spotlight launcher (type to filter, ↑/↓, Enter) | `tuiui msg '"ToggleSpotlight"'` |
| `Ctrl+Space` twice | Send the Ctrl+Space byte (0) to the program in the window, as `tuiui view` does | |
| `Ctrl+Space` then `a` | App menu (dropdown) | `tuiui msg '"ToggleMenu"'` |
| `Ctrl+Space` then `m` / `n` | Maximize / minimize focused window | `tuiui msg '"MaximizeFocused"'` / `'"MinimizeFocused"'` |
| `Ctrl+Space` then `[` / `]` (or `←` / `→`) | Snap focused window left / right half | `tuiui msg '{"SnapFocused":"Left"}'` (or `"Right"`) |
| `Ctrl+Space` then `t` | Tile all windows into the grid | `tuiui tile` |
| `Ctrl+Space` then `T` | Toggle auto-tile mode | `tuiui msg '"ToggleAutoTile"'` |
| `Ctrl+Space` then `1`–`9` | Send focused window to grid cell N | `tuiui msg '{"SendToCell":3}'` |
| `Ctrl+Space` then `s` / `,` | Open the Store / Settings | `tuiui msg '"OpenStore"'` / `'"OpenSettings"'` |
| `Ctrl+Space` then `A` | **Activity Monitor**: see and kill hosted apps | `tuiui msg '"OpenActivity"'`, or `tuiui ps --json` + `tuiui kill-app` |
| `Ctrl+Space` then `r` | **Rename** the focused window (type a new name, Enter) | `tuiui msg '"RenameFocused"'` |
| `Ctrl+Space` then `?` (or `h`) | **Help**: show this shortcut cheatsheet in-app (any key dismisses) | `tuiui msg '"ToggleHelp"'` |
| `Ctrl+Space` then `q` | Detach (apps keep running in the background) | `tuiui msg '"DetachClient"'` (what `tuiui attach --takeover` sends) |
| `Ctrl+Space` then `Q` | Shut down (stops the daemon and every app). Asks first, with **Cancel** selected: `←`/`→` or `Tab` to select **Shut Down**, then `Enter` | `tuiui kill` (asks too) |

Without the leader: `Ctrl+Alt+↑` / `↓` maximize / minimize, `Ctrl+Alt+←` / `→` snap left / right, `Ctrl+Alt+q` detaches.

Exit/Restart/Shutdown live in the top-right **host-name menu** (`▾`): **Exit** detaches, **Restart** reloads the UI keeping apps alive, **Shutdown** stops everything. **Systems** cascades the machine switcher: click a saved machine to open its tuiui session (its `⚙` sets how to connect; its `✕` opens a confirm, with an opt-in toggle to also revoke this PC's SSH key on that host), or **+ Add Remote…** to set up a new one (Tab/↑↓ between fields, `←`/`→` picks the theme, Enter connects). Setup also copies your terminal's **terminfo** to the remote (so Ghostty/Kitty `TERM`s like `xterm-ghostty` don't break curses apps there — with an automatic `xterm-256color` fallback on every connect) and syncs your saved-systems list. Troubleshooting a switch: every step logs to `~/tuiui-debug.log` (open it in-app via launcher → tuiui → **Logs**, press `c` to copy it); `TUIUI_DEBUG=1` additionally prints the exact ssh, mosh and setup commands.

CLI: `tuiui places [--json]` lists the places your `places_command` hook reports, and `tuiui launch --place <id> <command> [args]` opens a window running the command there through your `remote_launch` template. Both are off until configured; there is no launcher menu for places yet.

Forget a shortcut? Press **`Ctrl+Space` then `?`** for the in-app cheatsheet.

Set the grid (rows × columns), gap, and auto-tile from **Settings → Windows**.

In the **Activity Monitor** (`Ctrl+Space` then `A`): `↑`/`↓` select an app, `Enter` or `k` kills it (confirm with `Enter`/`y`, cancel with `Esc`/`n`), `K` kills every exited app, `r` refreshes, `Esc` closes. From scripts: `tuiui ps --json` and `tuiui kill-app <app|all>` (it asks first, see [Commands that end apps ask first](#commands-that-end-apps-ask-first)).

In the **working-directory picker** (opens when launching a coding agent): `↑`/`↓` to move, `→`/`←` to expand/collapse, `n` to make a new folder, `.` to toggle hidden dirs, `Enter` to open there, `Esc` to cancel.

In the **file manager** (launcher → **Files**, or `tuiui msg '"OpenFileManager"'`): `↑`/`↓`/`←`/`→` move the cursor, `Enter` opens (folder → navigate, file → default app), `Backspace` goes up, `Ctrl+C`/`Ctrl+X`/`Ctrl+V` copy/cut/paste, `Delete` moves to Trash (with confirm), `F2` renames, `Ctrl+N` makes a new folder, `1`/`2`/`3` switch icon/list/columns views, `Space` toggles the preview pane, `.` toggles hidden files, `Esc` closes. **Tabs:** `Ctrl+T` new, `Ctrl+W` close, `Tab` switch. **Get Info** (size, kind, Unix permissions, symlink target) is on the context menu. Click an entry to select, the toolbar `◂ ▸ ▲` to navigate, and the scroll wheel to move through long folders. Image folders show **thumbnails** in icon view on terminals with the Kitty graphics protocol.

On the **desktop** (the empty wallpaper): click an icon to select, **double-click to open** (folders → the file manager, files → their default app, pins → the app), **drag** an icon to rearrange it (snaps to a grid, position saved), and **right-click** an icon (open / rename / move to Trash) or the empty desktop (new folder / clean up). Icons come from your `~/Desktop` folder plus pinned shortcuts.

Mouse: click **tuiui** (top-left) for the app launcher, the **`⊞`/`▦`** toggle (next to it) to switch desktop/simple view, **✦** to open/hide the AI assistant panel, your **host name `▾`** (top-right) for the Exit/Restart/Shutdown menu, titlebar buttons (`– ▢ ✕`), and **double-click a titlebar to rename** the window. Drag titlebars/edges to move/resize, drag a window to a screen edge to snap it into a grid cell, click a tray indicator (clock/volume/WiFi/…) for its popover, and click dock pills to focus (a grouped pill opens a chooser) or **right-click a pill** for its context menu (minimise / maximise / close / reset size). Scroll the wheel over a shell/app window to read its scrollback. From the keyboard, `PgUp`/`PgDn` page through the focused app's history (`Home`/`End` jump to the top/bottom once scrolled back; any other key returns to live). Full-screen apps like vim or less still get those keys; `Shift+PgUp`/`Shift+PgDn` always scroll. Turn it off in Settings ("PageUp/Down scroll history"). The mouse passes through into apps that enable mouse reporting.

## Build & run

Requires a [Rust toolchain](https://rustup.rs).

### Install

**Prebuilt binary** (macOS arm64/x86_64, Linux x86_64/arm64, no Rust needed):

```bash
curl -fsSL https://raw.githubusercontent.com/jaylfc/tuiui/main/install.sh | sh
```

**Or build from source** with a [Rust toolchain](https://rustup.rs):

```bash
cargo install --git https://github.com/jaylfc/tuiui
```

Either way the `tuiui` binary lands on your `PATH`, so you can just run:

```bash
tuiui            # start the daemon (if needed) and attach
```

### Run tuiui like tmux

Coming from tmux? [tuiui and tmux, feature by feature](docs/tmux.md) shows what is there, what is different and what is missing.

```bash
tuiui start              # start the daemon headless (idempotent, no terminal needed)
tuiui start --size 180x50  # same, with a chosen headless desktop size (fresh start only)
tuiui launch htop        # open an app in the running desktop, no client attached
tuiui launch --max <cmd> # open it maximized, so its PTY fills the desktop
tuiui launch --cwd ~/proj --name myseat <cmd>   # pick its directory and permanent name;
                         # `tuiui send myseat ...` works even after its title changes;
                         # prints the new app id (--json for scripts)
tuiui launch --answer '❯ 1. Yes=Enter' <cmd>   # answer the app's own confirmation prompt
                         # when TEXT appears on one screen line (repeatable;
                         # --answer-timeout SECS, default 60); the daemon answers even
                         # with no client attached, and a rule that never matched shows
                         # up in `tuiui ps --json` as answers_unmatched
tuiui ps                 # list hosted apps (--json for scripts)
tuiui wait <app> --for idle|blocked|working|paused|exited|change [--after MS] [--timeout SECS] [--json]
                          # poll an app's agent state: exit 0 when a
                          # requested state is reached, exit 4 if the app
                          # exits first (unless `exited` was asked for),
                          # exit 3 on the default 600 s timeout
tuiui attach             # attach (or `tuiui open` to take over from another client)
                         # Ctrl+Space then q detaches; everything keeps running
tuiui kill               # stop the daemon and its apps (asks first)
```

#### Saved seats

A seat is a saved `tuiui launch` that `tuiui start` brings back, for example after a reboot:

```bash
tuiui seat add work --cwd ~/proj --max -- claude --continue
tuiui seat add logs -- tail -F /var/log/syslog   # no --cwd: the current directory
tuiui seat add bot --answer '❯ 1. Yes=Enter' -- claude   # answer this prompt at every start
tuiui start              # starts the daemon, then every enabled seat that is not running
tuiui seat list          # --json for scripts
tuiui seat stop work     # end the app and keep it stopped, also after the next `tuiui start`
tuiui seat start work    # open it now and enable it again
tuiui seat remove work   # forget the seat; its app keeps running
```

`seat stop --all` stops every seat and `seat start --all` starts every enabled one. Seats open `seat_stagger_secs` apart (`config.toml`, default 20). `tuiui start` exits 1 if a seat could not be started; the others still are.

A seat that exits by itself on a crash comes back: the daemon relaunches it after 5 s, doubling the wait per consecutive restart up to 5 min, and gives up (`failed`) after 5 exits within 30 min until you start it again. A clean exit (code 0) is deliberate and is not restarted, and a deliberate stop (`tuiui seat stop`, `tuiui kill-app`, the Kill button) disables the seat first, so it stays stopped. `tuiui seat list` shows the watch as a WATCH column (`restarting in Ns`, `failed (N exits)`); `--json` adds `restarting`, `restart_in`, `failed` and `exits`. The watch needs the app server to report exit codes: when the running app server is older than protocol v9, restart it once after updating (`tuiui kill` then `tuiui`, which closes every running app), or no seat is restarted.

If the app server itself ends (a crash, or the system stopped it), its windows close, and every saved seat that was running opens again once the next app server is up. That counts as a crash of the seat, with the same limit of 5 within 30 min. Other apps are not opened again.

`--answer` and `--answer-timeout` work as for `tuiui launch` and apply at every start of the seat, so save a rule only for a prompt you want answered with nobody watching. To change a rule, remove the seat and add it again.

Seats are kept in `~/.config/tuiui/seats.toml`, readable only by you. Each belongs to the instance it was added in (see `--instance` below), also when that is the default one: in a script where `XDG_RUNTIME_DIR` differs, name the directory with `--instance`. It is a plain file, so a command with an argument that looks like a credential (`--api-key`, `--token`, `API_KEY=...`) is refused: let the program use its own login or read a file.

#### Installing coding agents from a script

`tuiui store` lists and installs coding agents without the desktop, for scripts and for programs that start agents on several machines:

```bash
tuiui store list               # ids, what is installed, what is missing for an install
tuiui store install codex      # runs the vendor's installer, asks nothing, needs no root
```

With `--json`, `list` prints one object: `{"schema":1,"os":"linux","apps":[...]}`, each app with `id` (never changes), `name`, `program`, `category`, `installed`, `path`, `version`, `installable` and `why_not`. `installed` is `null` if a program of that name is there but is not proven to be this app: do not start it. `path` is what to start; it need not be on `$PATH`. `version` is `null` if the program names none, and always as root without `--allow-root`: nothing from a home folder is started then.

`install <id> --json` prints one object per line: `start` with the command, `output` with a `text`, `alive` when the installer is silent, and `end` with `result` (`installed`, `already` or `failed`), `path`, `version` and `error` (`code` is `unknown_id`, `not_installable`, `busy`, `timeout`, `command_failed`, `not_found_after`, `root` or `other_program`; `text` says it in words). Ignore events and fields you do not know. Exit code: 0 installed or already there, 1 failed, 2 wrong call. An install ends after 15 minutes, or when its reader goes away.

- **As root** `install` refuses with `root`, also under `sudo`: the vendor's installer would run as root and could leave files of root in your home folder. `--allow-root` allows it, for a machine or container whose only user is root. The installer then runs as root, and the two protections against it (no `sudo`, and on Linux no way to more rights) do nothing. `list` works as root; give it `--allow-root` too to see what else is missing.
- **Another program is not replaced.** If the installer may write over a program that is not one of the listed apps, in its own folder or in `~/.local/bin`, `install` refuses with `other_program` and names it. One of the same name elsewhere does not matter.
- **Only whole paths of `$PATH` count.** Empty and relative entries are ignored, so the folder you stand in decides nothing.

### Scripting

Every tuiui instance lives in its own socket directory (`$XDG_RUNTIME_DIR/tuiui-<user>`), and the daemon and apphost it spawns carry that dir on their argv:

```
tuiui --daemon --instance /run/user/1000/tuiui-<user>
tuiui --apphost --instance /run/user/1000/tuiui-<user>
```

To work with one exact instance, put `--instance DIR` (an absolute path) before any command:

```
tuiui --instance /home/me/scratch/t1 start          # a second, separate tuiui
tuiui --instance /home/me/scratch/t1 launch --name demo htop
tuiui --instance /home/me/scratch/t1 ps
tuiui --instance /home/me/scratch/t1 kill           # stops that one only
```

With the flag tuiui uses that directory as given and looks nowhere else, so a command can never reach another instance: if nothing runs there it says so. The directory is created private (mode 0700); an existing one that is not private is refused, and so is a name that is not UTF-8. This also holds for a directory of your own that lost its read bit. The default directory (no flag) is different: if it is yours and lost its read bit, tuiui repairs it to 0700 on Linux (through a file handle that needs no read permission and follows no symlink); on macOS it is refused, naming the directory and its owner and suggesting `chmod 700 DIR` only when the directory is yours. A directory owned by another user is refused on every platform, naming it and its owner. Settings (`~/.config/tuiui`) are still shared between instances. Programs running inside such a desktop must pass the flag too, or they reach the default instance. `tuiui service` always means the default instance and refuses the flag.

The tag also makes each instance's processes distinguishable in `ps`, so cleanup can target one seat without touching another. Never `pkill -f "~/.local/bin/tuiui --apphost"` -- every instance's processes look identical in `ps`, so a binary-path pattern can kill a real seat. Instead, name the instance:

```
tuiui --instance <dir> kill   # stop that instance's daemon and apphost
# list any straggler: -F takes the dir literally, then read the lines
ps -eo pid,args | grep -F -- "--instance <dir>"
kill <pid>                    # only a line whose dir is exactly <dir>
```

Do not hand the dir to `pkill -f`: it is read as a pattern, so a dot or bracket in it, or a dir that is only the start of another one (`/run/user/1000`), also matches other instances.

`tuiui ps --json` reports the instance dir at the top level (`"instance"`), so scripts can match it before killing.

Update later from inside the app (**Settings → Updates → Check / Update**), or manually:

```bash
cargo install --git https://github.com/jaylfc/tuiui --force
tuiui reload            # restart the desktop onto the new build; apps keep running
```

For an instance you named, put `--instance DIR` in both commands; without it they act on the default one.

### Updating tuiui in containers and servers

`install.sh` installs to `~/.local/bin` unless `TUIUI_BIN_DIR` says
otherwise, so running it again does NOT update a system-wide copy such as
`/usr/local/bin/tuiui`. The in-app updater (Settings) replaces the binary
where the running one lives, but a root-owned directory like `/usr/local/bin`
is not writable by your user, so that update fails there. To refresh a
system-wide copy, re-run the installer as root (or the owning user) with
`TUIUI_BIN_DIR` set:

```bash
curl -fsSL https://raw.githubusercontent.com/jaylfc/tuiui/main/install.sh | TUIUI_BIN_DIR=/usr/local/bin sh
```

Then `tuiui reload` (apps keep running) picks up the release; check with
`tuiui --version`.

### Run from a clone (for development)

```bash
cargo run --release        # starts the daemon (if needed) and attaches a client
```

tuiui runs as a **persistent daemon + thin client** (like tmux): the daemon owns
your windows and processes and keeps them alive, while the client renders to your
terminal. Detaching — or an SSH disconnect — leaves everything running; reattach
and it's all still there.

```bash
tuiui            # ensure the daemon is running, then attach
tuiui attach     # attach to an already-running daemon (refuses if one is attached)
tuiui attach --takeover  # detach the attached client and attach here (like tmux -d)
tuiui open       # start the daemon if needed, then attach, taking over any attached client
tuiui reload     # restart the UI only; apps keep running
tuiui ps         # list every hosted app (id, pid, cmd, age, alive)
tuiui ps --json  # same, machine-readable, with dock group + window label
tuiui ps --watch --json  # the list, then a line for every change
tuiui text <app>  # print an app's scrollback as plain text (--from N --count N)
tuiui view <app>  # show one app full-screen here (Ctrl+Space q to leave);
                 # --resize fits its PTY to this terminal if no desktop window shows it
                 # --read-only watches without sending input or resizing (numeric id only)
tuiui capture <app>  # print the last N lines of an app's screen (--lines N, --json)
tuiui send <app> [--enter] [--keys] <text>  # type into an app (--keys reads names like C-c Up Enter)
tuiui restart <app> [-- <cmd> [args]]  # replace the program in an app's pane, same window (asks first)
tuiui kill-app <app|all>  # kill one hosted app, asks first (`all` reaps exited apps)
tuiui version   # print the version (--json adds the protocol numbers)
tuiui kill       # shut the daemon down (closes all windows), asks first
tuiui <command> --help   # how to use a command; help never runs it

# Control a running desktop from any shell (also how the AI assistant drives it):
tuiui launch btop          # open a new window running btop
tuiui places [--json]      # list places from the places_command hook (see Configuration)
tuiui launch --place <id> btop   # run it in a place via the remote_launch hook
tuiui tile                 # tile all windows into the grid
tuiui theme nord           # switch theme
tuiui msg '"MaximizeFocused"'   # raw control message (ClientMsg JSON)
```

Detach with **`Ctrl+Space` then `q`** (apps keep running); to fully stop, **shut
down** from the top-right host-name menu (`▾`), `tuiui kill`, or `Ctrl+Space` then
`Q`. That same menu also has **Restart** (reload the UI, apps stay alive — see
*live updates* above). The socket lives in a per-user `0700` directory
(`$XDG_RUNTIME_DIR` or the temp dir).

#### Commands that end apps ask first

`tuiui kill`, `kill-app`, `restart` and `seat stop` ask before they end a running
app, and `service uninstall` (on macOS `service install` too) before it ends the
app server. In a terminal you see what would stop and answer `y`; `Enter` alone
keeps everything running. A script, or an agent inside a tuiui window, is not
asked but refused: nothing is stopped, the exit code is 6, and the text says what
would end, whether the caller's own session is among it, and the exact command
that confirms it:

```console
$ tuiui kill </dev/null
tuiui kill: nothing was stopped, this needs a confirmation.
This would end the app server of /run/user/1000/tuiui-me and 2 running sessions:
  app 1  work  (claude, working)
  app 2  logs  (tail, unknown)
You do not run inside one of them, as far as the process list shows.
If all of this is meant to end, run exactly:
  tuiui --instance /run/user/1000/tuiui-me kill --confirm 7e4b0c1d
The code is only for this list. If it changes, tuiui asks again.
```

The code fits these sessions only: when one starts or ends in between, tuiui
refuses again and shows the new list. For scripts, `--json` gives the same as one
line of JSON (not for `service`, which has no `--json`):

```bash
code=$(tuiui kill-app work --json | jq -r '.confirm // empty')    # .sessions lists what would end
[ -z "$code" ] || tuiui kill-app --confirm "$code" work
```

The desktop and the app server check this themselves: they end only for a stop
that was confirmed for them within the last minute. If an older copy of `tuiui`
or another program sends a stop, nothing ends, and a notice names the process.

`tuiui kill` and `kill-app` return once everything has ended, or exit 1 after 10
seconds and name what still runs.

`tuiui reload` ends no app and does not ask. Every stop leaves one line in
`~/tuiui-debug.log`: which command, from which process or app, and how it was
confirmed.

Configuration lives at `~/.config/tuiui/config.toml` (see [example below](#configuration)). On first run with no config, tuiui opens your `$SHELL` and auto-detects installed TUIs.

### Recommended terminal

tuiui wants a **truecolor, mouse-capable terminal**: **Ghostty**, Kitty, WezTerm, or iTerm2. Avoid macOS Terminal.app (weak truecolor + flaky mouse). Inline images (image viewer, file-manager thumbnails, desktop icon tiles) need a terminal that speaks the **Kitty graphics protocol** (Ghostty/Kitty/WezTerm); without it those fall back to text glyphs.

This works over SSH too: your **local** terminal emulator does the mouse + graphics reporting, so a headless remote box needs nothing special — the emulator on the machine you're sitting at sends the events.

### Mouse on a bare Linux console (gpm)

If you run tuiui **directly on a bare Linux virtual console** — no X/Wayland, just a shell on a TTY (locally, or after SSHing into a headless box and dropping to its console) — the kernel console emits no terminal mouse sequences. Install **gpm** (the General Purpose Mouse daemon) and tuiui will talk to it directly for full mouse support:

```bash
sudo apt install gpm        # Debian/Ubuntu (use your distro's package elsewhere)
# make sure the gpm service is running on the console, then launch tuiui
```

tuiui auto-detects the console and connects to gpm's socket — no config needed (`TUIUI_GPM=0` disables it, `TUIUI_GPM=1` forces an attempt). It speaks gpm's socket protocol directly (no `libgpm` linkage), so it stays MIT-clean. Recommended for anyone running tuiui on a Linux shell without a desktop. Note: a bare console still can't display the inline image tiles (those need a Kitty-graphics terminal); windows, the dock, the launcher, and the mouse all work.

### Run tuiui as a service

The **apphost** (the process that owns your running apps) is normally spawned on
demand and kept alive across frontend reloads/detaches. Install tuiui as a
per-user service to have the apphost start by itself and restart if it crashes,
and to have `tuiui start` open your [saved seats](#saved-seats) once each time:

```bash
tuiui service install      # set up and start the service for this platform
tuiui service status       # what is installed, what runs, and whether it starts at boot
tuiui service uninstall    # remove it; on macOS and systemd this closes the desktop and its apps (asks first)
```

Per platform (chosen automatically):

- **Linux / WSL with systemd** → two `systemctl --user` units: `tuiui-apphost.service`
  and `tuiui-seats.service`, which runs `tuiui start` once. They start **at boot** when
  lingering is on for your user, and `service install` turns it on if it is off
  (`loginctl --no-ask-password enable-linger <uid>`, never with sudo). Lingering keeps your
  user services, not only tuiui's, running after you log out. `service uninstall` turns
  it off only if tuiui turned it on. If the system refuses, the install still succeeds
  and prints the command to run, `loginctl enable-linger <user>`; `service status` shows
  where you stand. An update never turns lingering on. Without lingering the units start
  at your first login and end at your last logout.
- **macOS** → two launchd **LaunchAgents** in `~/Library/LaunchAgents`
  (`co.uk.janlabs.tuiui-apphost` and `co.uk.janlabs.tuiui-seats`). They start **when you
  log in**, not at boot. Because they run inside your GUI login session, the apphost gets
  **Keychain access**, which also lets tools like the Claude Code CLI stay logged in when
  run inside tuiui.
- **No user systemd (many containers, old WSL)** → a guarded block in `~/.profile` that
  runs `tuiui start` **when you log in**, with no restart after a crash. For a start at
  boot, have the container's own startup run `tuiui start` as your user; `service status`
  prints the exact command. On a machine that does run systemd, a shell from `su`, `sudo` or
  a container exec often cannot reach it and gets this fallback too: log in as that user
  directly and run `tuiui service install` again, which also removes the block.

If a seat cannot be started, `tuiui-seats.service` shows as failed
(`systemctl --user status tuiui-seats.service` names the seat); the daemon and the other
seats keep running.

On a machine or in a container that **taOS** looks after, `tuiui-seats.service` first asks
whether it may open your saved seats: after a planned restart they open, after a crash they
stay closed. If no answer comes within 60 seconds they stay closed too. The desktop runs in
any case, and a notice, `tuiui ps --json` (`seats_closed`), `tuiui ps --watch --json` and
`journalctl --user -u tuiui-seats` say why. `tuiui start` opens them all, `tuiui seat start
NAME` one of them; a command you type never waits for taOS. Without taOS nobody is asked.
Without a user systemd nothing asks either: the seats open when you log in.

If the apphost crashes, the service starts it again after 2 s, and the desktop connects to
it and opens the saved seats that were running. On systemd, a program that runs out of
memory ends alone: the units set `OOMPolicy=continue`, so the apphost and the other
windows stay (`systemd-oomd`, where it is on, can still end all of it). After
`systemctl --user stop tuiui-apphost` it stays stopped until you open an app or run
`tuiui start`.

An app server from 0.4.1 or older still ends on any stop message, also one that nobody
confirmed. On systemd the desktop then starts it again and opens the saved seats that were
running. After three times within 10 minutes it stays off, and a notice and `tuiui ps` say
so: something keeps sending stops, and `~/tuiui-debug.log` may show what. `tuiui start` opens
it again. This limit is for Linux with systemd only: on macOS, or without the service, the
desktop starts the next one each time.

The installer bakes your current `PATH`/`HOME`/`SHELL`/`LANG` into the service so it
can find and launch your apps, and `USER`/`TMPDIR`/`XDG_RUNTIME_DIR`/`XDG_CONFIG_HOME`
so it uses the same socket directory and the same saved seats as your shell. Run
`tuiui service install` again to pick up new values.

After an update, the next start of the desktop (the default instance) also brings the
installed files up to date, and creates the seats unit or LaunchAgent if only the app
server's was installed. It keeps the program path and values stored in them, and starts
or restarts nothing. It leaves alone a file you edited or symlinked (`tuiui service status`
names it, and `tuiui service install` replaces it) and a service that runs another copy of
tuiui. The apphost is idempotent: a redundant
start (service + the daemon's on-demand spawn) exits cleanly instead of fighting over
the socket.

### After a reboot

Apps survive client detach, SSH disconnects, frontend reloads and binary
updates: they run in the separate apphost process, not the UI you attach to.
They do not survive the apphost stopping or the host rebooting. After a reboot,
`tuiui start` opens your [saved seats](#saved-seats) again, and
[`tuiui service install`](#run-tuiui-as-a-service) makes that happen by itself;
`tuiui service status` says whether that is at boot or at login. Where taOS is
installed it may keep the seats closed after a crash of the machine; `tuiui start`
opens them. Apps you did not save as a seat do not come back.

Agent CLIs resume their own sessions: `tuiui ps --json` reports each Claude
app's session id in its `claude` field, so a saved seat can carry on where it
left off:

    tuiui seat add <seat> --cwd <dir> --max -- claude --resume <id> ...

### Current development setup

This project is currently developed and tested on **macOS** using **[Ghostty](https://ghostty.org)**, frequently driving a tuiui instance **running on a remote machine over SSH** (the Mac is the thin client; tuiui and the apps run on the host). Two things matter in that setup:

- **Truecolor over SSH:** SSH doesn't forward `COLORTERM`, so export it on the host before launching for full 24-bit color (otherwise tuiui falls back to a 256-color approximation):
  ```bash
  export COLORTERM=truecolor
  cargo run --release
  ```
- **Terminfo over SSH:** if `clear`/apps complain about an unknown `xterm-ghostty` terminal, install Ghostty's terminfo on the host once:
  ```bash
  infocmp -x xterm-ghostty | ssh user@host -- tic -x -
  ```
- **Missing terminfo (containers):** `tuiui attach` (and bare `tuiui` / `tuiui open`) never fails on a missing terminfo entry. When `TERM` (e.g. `xterm-kitty` from Kitty or `foot` from Foot) has no terminfo entry in the container, tuiui falls back to `xterm-256color` for the client and any daemon it spawns, and logs `term: no terminfo for <term>, using xterm-256color` to `~/tuiui-debug.log`. The original `TERM` is preserved in `TUIUI_ORIG_TERM` so Kitty graphics keep working; set `TERM=xterm-256color` by hand only if you want to skip the fallback.

Persistent remote sessions work today: the daemon + apphost run on the host and keep your apps alive, so you can SSH in, `tuiui attach`, detach (or just drop the connection), and reattach later — from the same terminal, a different one, or another machine — and find everything exactly where you left it.

### Switching with mosh

The machine switcher uses [mosh](https://mosh.org) by itself when it can. The session then survives a closed lid or a change of network, and on a slow line your typing shows at once. It needs:

- mosh **1.4 or newer** on both machines. If one of them has none, tuiui offers to install it with apt, dnf or pacman, or else with Homebrew: it shows the exact command and runs it only after your `y`, in your terminal, so `sudo` asks you there. After an `n` it uses ssh and does not ask again for that machine. If the packages of that system only have an older mosh (Ubuntu 22.04, for example), it does not offer them,
- a UTF-8 locale here,
- UDP ports 60000 to 61000 open towards the other machine. tuiui tries this first, for 4 seconds at most.

If one of these is missing, the switch goes over ssh as before, and one line says why, for example `mosh could not reach it, using ssh`. All steps share one ssh connection, so ssh asks for a password once.

If the other machine goes away for good, mosh keeps waiting for it and shows `Last contact … [To quit: Ctrl-^ .]`: press `Ctrl+^`, then `.`, to get back to your own desktop.

**mosh shows no pictures, and it passes on neither your ssh agent nor forwarded ports.** If you want them on a machine, keep it on ssh: **host name ▾ → Systems**, the **⚙** next to the machine, **Always use ssh**. The same dialog has **Install mosh and connect…**, also after an earlier `n` (the machines you said no for are the lines of `~/.config/tuiui/mosh-not-wanted`). In `~/.config/tuiui/systems.toml` the setting is `ssh_only = true`; run `tuiui reload` after you change the file:

```toml
[[systems]]
name = "studio"
host = "me@studio.local"
ssh_only = true
```

## Configuration

```toml
snapping_enabled = true   # drag-to-cell snapping
snap_threshold = 3        # edge band (cells) that engages snapping
window_shadows = true
theme = "midnight"        # midnight | nord | gruvbox | dracula

# AI assistant (the ✦ menubar button; also editable in Settings → Assistant)
# assistant_command = "opencode"   # the agent CLI: "opencode" or "hermes"
#                                  # (switch in Settings → Assistant), or any binary
# assistant_args = ["--model", "anthropic/claude-sonnet-4-6"]  # extra CLI args
assistant_mode = "panel"  # "panel" (right-docked) | "window" (floating)

# Places (off by default; tuiui does no discovery or auth, an external tool does).
# places_command lists places as a JSON array; remote_launch is the argv that
# runs a command in one ({place} is replaced in any element, no shell).
# places_command = ["taos", "term", "places", "--json"]
# remote_launch = ["taos", "term", "open", "--place", "{place}", "--"]

# In-app updater (Settings → Updates)
update_branch = "main"    # "main" = fast prebuilt releases; "dev" = build from source

# Tiling grid (also editable in Settings → Windows)
grid_rows = 2
grid_cols = 3
tile_gap = 0
auto_tile = false
page_keys_scroll = true   # PageUp/PageDown page an inline app's history (Settings → Windows)
launch_maximized = false  # true = new windows open maximized (Settings → Windows)
headless_size = "160x45"  # desktop size before any client attaches (COLSxROWS; cols 40-1000, rows 10-500)
seat_stagger_secs = 20    # pause between saved seats when `tuiui start` opens them

# Working-directory picker (for coding agents flagged requires_cwd)
default_project_dir = "~/Development"   # picker opens here (default: ~)

# Desktop icons (~/Desktop + pins) — no Settings toggle yet, config-only
desktop_enabled = true

# Window labels follow each app's terminal title (Claude Code windows always
# follow their session name; a window you rename keeps your name)
follow_app_titles = false

# File-type → app handlers (also editable in Settings → Default Apps)
[default_apps]
image = "@image"

# Auto-started at launch (and shown in the dock)
[[apps]]
name = "btop"
command = "btop"
[[apps]]
name = "shell"
command = "zsh"

# Extra apps offered in the launcher (installed TUIs are auto-added).
# Also addable from Settings → Apps.
[[launcher]]
name = "lazygit"
command = "lazygit"
category = "Git"

# Dock app-badge colors: keyword (matched in the app name/command) → color
# (a named color or #rrggbb). Unlisted apps get a stable color hashed from
# their name. The badge is the app's initial; renamed windows keep it.
[dock.badges]
claude = "orange"
kilo = "yellow"
```

Most of these are editable live from the in-app **Settings** panel, which writes this file back.

### Systems from another program

Another program can name machines and containers for tuiui. Put up to eight
`*.toml` files in `/etc/tuiui/systems.d/`. With no such file, nothing changes
and no program runs. The Systems menu does not show these systems yet, and
nothing here is written to `systems.toml`.

```toml
# /etc/tuiui/systems.d/example.toml
name = "Example"
list = ["/usr/local/bin/example-systems", "list"]
```

The file, `/etc/tuiui/systems.d` and `/etc/tuiui` must all be owned by root.
None of them may be writable by the group or by others, and none of them may
be a symbolic link. `list` is a program and its arguments. The program must
be a full path. tuiui runs it directly, with no shell and no expansion of
`~` or variables. It prints a JSON array:

```json
[{"id": "vm-1", "name": "Build", "kind": "vm", "reachable": true, "self": false}]
```

`reachable` and `self` may be left out; they then count as false. tuiui asks
about every 20 seconds and waits at most 3 seconds for each program. When the program fails, the
last good list is kept and marked stale after 90 seconds.

## Architecture

A pure-logic core (geometry, cell compositor, window manager, input routing) wrapped by I/O adapters (a `crossterm` terminal backend, a `portable-pty` + `alacritty_terminal` process host). A `SessionCore` owns the windows and apps and talks to the front-end through a `ClientMsg`/`Frame` boundary that **crosses a Unix socket**: the daemon serves a thin client over it (the thing you attach), and the apps themselves live in a separate **apphost** process behind a second socket, so they survive a frontend reload/restart.

Design docs and the slice-by-slice plan live in [`docs/superpowers/`](docs/superpowers/).
The client<->daemon wire protocol is documented in [`docs/protocol.md`](docs/protocol.md).

## Roadmap

- **✅ Slice 1 — Shell:** compositor, window manager, PTY host, chrome, launcher.
- **✅ Slice 2 — Daemon:** persistent daemon + thin client; detach/reattach keeps windows and processes alive.
- **✅ Slice 3 — Store:** browse/search/install a 100%-verified, OS-aware catalog (incl. an AI tools category).
- **✅ Slice 4 — Settings:** sidebar settings panel writing `config.toml` (Windows, Appearance, Updates, Apps).
- **✅ Slice 5 — Theming:** four live-switchable palettes from Settings → Appearance.
- **✅ Menubar tray:** clock/CPU/mem/volume/WiFi/Bluetooth/battery with host-control popovers (macOS + Linux backends).
- **✅ Grid tiling:** configurable R×C grid — drag-to-cell, auto-tile, send-to-cell, tile-all.
- **✅ Working-directory picker:** a browsable file-tree on launch for apps flagged `requires_cwd` (the AI CLIs); remembers recent dirs.
- **✅ Native image layer:** Kitty-graphics image rendering inside windows (image viewer; thumbnail engine for the file manager).
- **✅ Default Apps:** configurable file-type → app map (Settings → Default Apps).
- **✅ File manager:** native mouse+keyboard browser — icon/list/**columns** views, navigation, copy/cut/paste, rename, new folder, delete-to-Trash, open-with-default, **image thumbnails**, **tabs**, **preview pane**, and **Get Info** (permissions/symlink).
- **✅ Desktop icons:** clickable wallpaper icons from `~/Desktop` + pins; double-click to open, drag-to-grid (persisted), right-click menu (rename/Trash/new folder), thumbnails.
- **✅ Cascading launcher:** Windows-95-style flyout menu — categories cascade into app submenus on hover/arrow; mouse + keyboard navigable.
- **✅ Apphost/frontend split + live updates:** apps run in a separate long-lived process; the UI can **reload (or update) without killing apps** (menubar Restart, `tuiui reload`, Settings → Update & Reload).
- **✅ Mouse passthrough:** full-fidelity mouse (buttons/drag/scroll/modifiers) forwarded into apps that request it, in both views.
- **✅ Simple view mode:** `⊞`/`▦` top-bar toggle between the windowed desktop and a full-screen-single-app view.
- **✅ Dock grouping + window rename + app badges:** same-app windows group into one pill with a colored letter badge; rename windows (double-click titlebar / `Ctrl+Space r`).
- **✅ Bare-console mouse (Linux):** native `gpm` support for a mouse on a raw Linux VT (no GUI terminal needed).
- **✅ Apphost as a service:** `tuiui service install` runs the apphost as a per-user service (launchd / systemd `--user` / `~/.profile` fallback) that starts by itself, restarts on crash (not with the `~/.profile` fallback) and opens your saved seats; the macOS LaunchAgent also restores Keychain access (e.g. Claude Code login) inside tuiui.
- **✅ Smart installs:** the store detects a missing toolchain (Go/Rust/Node/Python) before an install and offers to set it up first; a Detach / Kill / Cancel dialog guards closing an app window.
- **✅ Terminal office suite:** word processor (`wordgrinder`), spreadsheets (`sheets`/`sc-im`/`visidata`), presentations (`slides`/`presenterm`), email (`himalaya`/`aerc`), calendar (`khal`/`calcure`), contacts (`khard`/`abook`), and notes (`nb`/`nap`) — all in the store.
- **✅ Systems switcher:** power menu → Systems — saved machines with live ●/○ dots; Add Remote transfers SSH keys, installs tuiui + gpm + your terminal's terminfo on the remote, syncs the systems list, and connects; per-system themes; drop back to the local desktop when the remote session ends.
- **✅ Clock + calendar:** date+time in the menubar; click for a month calendar with `◂ ▸` navigation and `khal` events.
- **✅ Notifications:** background bell → dock attention dot + 🔔 tray popover (click to focus); apps' OSC-52 copies forwarded to the host clipboard.
- **✅ Remote files:** browse saved systems over ssh in the file manager; copy between machines with Ctrl+C/Ctrl+V (background scp, `-3` for remote↔remote).
- **✅ Logs viewer:** launcher → tuiui → Logs; `c` copies the log to the host clipboard via OSC 52.
- **✅ Scrollback:** the mouse wheel, or `PgUp`/`PgDn` on the focused app, pages back through any app window's history.
- **✅ Versioned releases + update channels:** semver in `Cargo.toml`, a `CHANGELOG`, and a main/dev channel switcher in Settings → Updates (main installs prebuilt releases fast; dev builds from source).
- **✅ AI assistant:** the ✦ chat panel/window — switchable between the opencode CLI (model-agnostic, MCP-extensible) and hermes (Settings → Assistant), the repo `agent/` briefing pack, desktop control via the `tuiui` CLI, cross-machine awareness.
- **✅ Scripting CLI:** headless `start`, `launch` flags, `send`, `capture`, `text`, `wait`, `restart`, `view` (incl. `--read-only`), `open`/`attach --takeover`, and `ps --json` with names, cwd, agent state and the instance dir.
- **Slice 6 — GUI/Wayland mode** (host real GUI apps; audio/video streaming to the client) — plus a parked idea: a fullscreen **browser PWA** of tuiui (multiple simultaneous frontends on one apphost).
- **Slice 7 — Standalone "TUI-OS" app** (bundle a GPU terminal + tuiui into a fullscreen app).

## Documentation gate

tuiui runs a documentation gate (`scripts/check_doc_gate.py`, `.github/workflows/doc-gate.yml`): changing `src/`, the command line or settings (`src/clihelp.rs`, `src/config.rs`), the wire protocol (`src/protocol.rs`) or `install.sh` requires a matching doc update (`CHANGELOG.md`, `README.md` or `docs/protocol.md`) in the same PR. The rules live in `docs/doc-gate.toml`.
The escape hatch is a `Docs-Reviewed: <why>` trailer on the commit that makes the change; it waives the rules tripped by the files that commit touches. Generated catalogue output from the update-catalog workflow never triggers the gate.

## Credits

The app catalog is generated from [rothgar/awesome-tuis](https://github.com/rothgar/awesome-tuis) via `scripts/gen_catalog.py`. tuiui stands on the shoulders of `alacritty_terminal`, `crossterm`, and `portable-pty`.

## License

**[MIT](LICENSE)** © 2026 [JAN LABS LTD](https://janlabs.co.uk). Use, modify, and
distribute freely — including commercially — provided the copyright notice and
license text are retained.

tuiui's dependencies are permissive (MIT / Apache-2.0 / BSD / Zlib / Unlicense, plus
one MPL-2.0 crate used unmodified); their notices are collected in
[THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md).
