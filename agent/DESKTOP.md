# Driving the desktop

These commands talk to the running tuiui daemon (same user, local socket).
They are how you open windows and arrange the user's desktop.

- `tuiui launch <command> [args…]`   open a new app window running <command>
  - Launching a catalog-tagged **CLI tool** (gum, himalaya, khal, dust, …)
    with **no args** automatically opens a shell with the tool's `--help`
    printed first, instead of a window that prints usage and dies. Passing
    args runs the command exactly as given.
  - `--cwd DIR` starts it in DIR, `--name NAME` gives it a permanent name
    to target it by (refused if a running app has it), `--max` opens it
    maximized, `--json` prints `{"app","pid","name"}` (flags go before the
    command).
- `tuiui tile`                       tile all windows into the configured grid
- `tuiui theme <name>`               switch theme (midnight|nord|gruvbox|dracula)
- `tuiui reload`                     reload the UI (apps keep running)
- `tuiui msg '<json>'`               raw control message (ClientMsg JSON), e.g.

```sh
tuiui msg '"MaximizeFocused"'
tuiui msg '{"SnapFocused":"Left"}'
tuiui msg '{"SendToCell":3}'
tuiui msg '{"Launch":{"name":"btop","command":"btop","args":[]}}'
```

Reading and typing into running apps (`<app>` is an id, a `launch_name` or a
`name` from `tuiui ps --json`; the launch name never changes):

- `tuiui ps --json`                  list hosted apps (id, name, cmd, cwd, tool, state, ...)
- `tuiui ps --watch --json`          the same, then one line per change, until stopped
- `tuiui capture <app> [--lines N]`  print the last N lines of an app's screen
- `tuiui text <app> [--from N] [--count N]`  read an app's scrollback as text
- `tuiui send <app> [--enter] <text>`  type text into an app
  (`--keys` reads key names like `C-c Up Enter`)
- `tuiui wait <app> --for idle|blocked|working|paused|exited|change`  wait for a
  Claude Code app's state (exit 0 reached, 3 timeout, 4 app exited)
- `tuiui restart <app> [-- <cmd> [args...]]`  replace the program in an
  app's pane, keeping its window (ends the old one; confirm with the user first)
- `tuiui kill-app <app>`             kill one app (confirm with the user first)
- `kill-app`, `restart`, `seat stop` and `kill` stop nothing at first: they exit
  with 6 and print what would end and the command that confirms it. Show the user
  that list, and run the command only after they said yes.
- `tuiui <command> --help`           how to use a command; never runs it

Examples of arranging a workspace:

```sh
tuiui launch btop          # system monitor
tuiui launch lazygit       # git UI
tuiui tile                 # arrange everything into the grid
```

Apps are installed via the in-app Store (600+ curated TUIs), or you can
install them yourself with the user's package manager and then `tuiui launch`.

Other things worth knowing when helping the user:
- Scroll the mouse wheel over any app window to read its scrollback; typing
  jumps back to the live bottom. From the keyboard, PageUp/PageDown page the
  focused app's history (Shift+PageUp/PageDown always do).
- Closing an app window with its titlebar ✕ asks Detach / Kill / Cancel;
  Detach (Enter) minimizes it and keeps the app running.
- Updating tuiui is **Settings → Updates** (default channel downloads the
  latest prebuilt release; a "dev" channel builds the dev branch from source).
- The version is in `Cargo.toml`; release notes are in `CHANGELOG.md`.
