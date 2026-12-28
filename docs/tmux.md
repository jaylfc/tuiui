# tuiui and tmux, feature by feature

For people who use tmux today and want to know what tuiui does, what it does
differently, and what it does not do.

**As of 2026-12-25: tuiui 0.4.1 beside tmux 3.5a, on Linux.** Not checked on macOS.

tuiui is not a replacement for tmux in scripts today. `tuiui tmux` reads a
tmux 3.5a command line, `-V` prints `tmux 3.5a`, and then every command says
it is not built yet. It does not read `.tmux.conf`, and tools that call `tmux`
do not see apps that run in tuiui. Both can run side by side, and tmux runs
fine inside a tuiui window.

How each row was checked:

- **live**: tried with the released 0.4.1.
- **code**: read in the source, not tried.
- **not tried**: only what the README says.

## Sessions

| tmux | tuiui 0.4.1 | Checked |
|---|---|---|
| Start, list, detach, attach; apps survive a lost terminal | Yes: `tuiui launch`, `ps`, `attach`, and `Ctrl+Space` then `q` to detach | live |
| Several sessions, each with its own windows | No. One desktop with one flat list of apps. A second desktop needs its own directory: `tuiui --instance DIR` | live |
| Start with an environment (`-e`) or size (`-x`, `-y`) | No. The size of a desktop without a terminal can be chosen: `tuiui start --size` | live |
| Two terminals on one session | One terminal per desktop: the second is refused or takes over. Two can show the same app with `tuiui view` | live |
| Different terminal sizes | Partly: `tuiui view` cuts or centres the picture; `--resize` fits the app if no desktop window shows it | code |
| Read-only attach | Partly: `tuiui view --read-only`, one app, by its number only | live |
| A program that ends at once | `tuiui launch` waits 5 seconds and reports a failure | live |
| Keep a finished pane and its exit status (`remain-on-exit`) | No. The app disappears from the list. Saved seats keep an exit count | live |
| Start again after a reboot (plugins) | Saved seats open again at `tuiui start` | live |
| | `tuiui service install` starts that with the machine on Linux with a user systemd, once lingering is on for you (it tries to turn that on). Without them, and on macOS, it starts when you log in | not tried |
| Survive an update of the program | The desktop: yes, `tuiui reload`. The app server keeps its old version while apps run | code |

## Windows and panes

| tmux | tuiui 0.4.1 | Checked |
|---|---|---|
| Open, close, switch | Yes. Closing asks: keep it running, end it, or cancel | live |
| Move and resize | Yes, with the mouse: windows float and may overlap | live |
| Split a window into panes | No. Windows can be tiled beside each other instead | code |
| Layouts | One grid with rows and columns you choose. `Ctrl+Space` then `t` tiles all windows, `T` keeps them tiled, `[` and `]` give half the screen, `1` to `9` a cell. Two windows can share a cell; the upper one hides the other | live |
| Swap panes | Yes, from the next release, while windows are kept tiled (`Ctrl+Space` then `T`). Dropping one on another at the edge of the screen swaps their tiles, and both stay visible. In 0.4.1 the dragged one covers the other and the first tile is empty | code |
| Zoom | `Ctrl+Space` then `m`. From the next release a tiled window comes back in its tile, and one snapped to the left or right half comes back in that half, unless tuiui was reloaded in between. In 0.4.1 it comes back at the size it had before it was tiled | code |
| Break, join, rotate panes | No | code |
| Type into several panes at once | No | code |
| Popups and menus from scripts | No | code |

## Keys and mouse

| tmux | tuiui 0.4.1 | Checked |
|---|---|---|
| All keys reach the app | **Partly.** F keys and Insert do not arrive. Alt is lost with letters and `Enter`, and Ctrl, Alt or Shift with arrows: `Alt+b` arrives as `b`, `Ctrl+Right` as `Right`. `Ctrl+/` and a few like it arrive as a wrong character. Arrow keys do not follow the mode that some full-screen programs ask for | live |
| Prefix key of your choice | No, it is `Ctrl+Space` | code |
| Send the prefix to the app (`send-prefix`) | No. An app that needs `Ctrl+Space` does not get it, and neither does a tuiui inside a tuiui | live |
| `bind-key`, key tables | No | code |
| `send-keys` | Partly: `tuiui send --keys` knows letters with Ctrl or Alt, arrows, `Home`, `PageUp`, `Tab`, `Escape` and `Enter`; no F keys, `Insert`, `S-Tab`, `C-Left`, `M-Enter`, `C-Space` or raw bytes | live |
| Mouse in apps | Yes: click, drag, wheel and Ctrl arrive at the right cell | live |

## Scrollback, copy and paste

| tmux | tuiui 0.4.1 | Checked |
|---|---|---|
| Scroll back | Yes, 10,000 lines per app, with the wheel or `PageUp` and `PageDown`. Typing returns to the end | live |
| Copy mode: move, search and select with keys | No | code |
| Paste buffers | No | code |
| `capture-pane` | Partly: `tuiui capture` and `tuiui text` give plain text, the end or a range. No colours, wrapped lines are not joined | live |
| An app copies to your clipboard (OSC 52) | Yes | live |

## Scripts and configuration

| tmux | tuiui 0.4.1 | Checked |
|---|---|---|
| `.tmux.conf`, options, plugins | No. tuiui has its own `~/.config/tuiui/config.toml` | code |
| Formats, `#{...}` | No. The expansion is built, no command uses it yet. `tuiui ps --json` has the facts as JSON. | code |
| Hooks | No. `tuiui ps --watch --json` prints changes, but looks once a second: an app that starts and ends in between can be missed ([details](protocol.md#live-list-tuiui-ps---watch---json)) | code |
| `wait-for`, `pipe-pane` | No. `tuiui wait` waits for the state of a Claude Code app, or for the end of any app; other coding agents show as `unknown` | code |
| `respawn-pane` | Yes: `tuiui restart`. It asks first, and takes no environment of its own | live |
| A tmux command line (`new`, `ls`, `send-keys`, ...) | `tuiui tmux` reads it the way tmux 3.5a does, including the short names and the flags. `-V` prints `tmux 3.5a`. Every command then says it is not built yet | code |
| Control mode (`-C`, `-CC`) | No. `tuiui tmux -C` says control mode is not built yet | code |
| `kill-session`, `kill-server` | `tuiui kill-app`, `tuiui kill`. Both ask first; a script gets a code to confirm with. `tuiui tmux kill-session` is read and then says it is not built yet | code |

## Display, alerts and other machines

| tmux | tuiui 0.4.1 | Checked |
|---|---|---|
| Status line of your own | No. The menu bar and the dock are fixed | code |
| True colour, italics | Yes | live |
| Wavy underline, links (OSC 8), cursor shape, sixel, title of the outer terminal | No, they do not reach your terminal | live |
| Pictures | With the Kitty graphics protocol | live |
| Bell | An app in the background gets a dot in the dock and a bell in the menu bar, which lists it. Your own terminal does not ring | live |
| Activity and silence alerts | No | code |
| Sessions on other machines (tmux inside ssh) | The host name menu lists machines you saved and shows which can be reached | live |
| | Choosing one switches to its tuiui over ssh | not tried |
| Lock, access lists, clock mode | No | code |

## What tuiui has and tmux does not

Floating windows, a launcher and an app store, a file manager, the state of
Claude Code sessions (working, waiting for you, idle) with a command that waits
for it, and a question before anything ends that is still running.

## Keeping this page right

Whoever changes one of these rows in tuiui changes this page in the same pull
request, with the new version and how it was checked.
