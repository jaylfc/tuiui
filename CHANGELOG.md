# Changelog

All notable changes to tuiui are recorded here. The project uses
[semantic versioning](https://semver.org); while pre-1.0, minor versions may
carry user-visible feature work and the occasional breaking config change.

## [Unreleased]

### Breaking
- **A remote desktop shows no pictures any more if mosh is on both machines.** The machine switcher now uses mosh there (see Added), and mosh does not pass pictures on. Agent and port forwarding from your ssh configuration do not work over mosh either. To get them back, open **host name ▾ → Systems**, click the **⚙** next to the machine and choose **Always use ssh** (or add `ssh_only = true` to it in `~/.config/tuiui/systems.toml`, then run `tuiui reload`).
- **A `tuiui` from before this version can no longer stop a running desktop.** Its `kill` sends the stop, but the desktop and the app server stay, and that older copy still reports success. So does any program that writes `"Shutdown"` to a tuiui socket itself.
  - **What to do:** update every copy (`type -a tuiui` in bash or zsh lists them) and use `tuiui kill` of this version, which asks and then confirms the stop to the running processes. Your own programs run `tuiui kill --json`, then `tuiui kill --confirm CODE`.

### Added
- **`tuiui tmux` is being built.** So far it reads a command line the way tmux 3.5a does (`-V` prints `tmux 3.5a`, and the names and flags are recognised) and then says the command is not built yet.
- **A page that compares tuiui with tmux, feature by feature:** [`docs/tmux.md`](docs/tmux.md).
  - **Why:** the README says "like tmux", but not where that ends.
  - **What:** what 0.4.1 has, what works differently and what is missing, each with how it was checked. Among the gaps: some keys do not reach the app, there are no splits and no copy mode, and there is no `tmux` command for scripts.
  - **Limitations:** checked on Linux only. Nothing in tuiui itself changes.
- **Another program can hand over a list of machines and containers.**
  - **Why:** something else, such as taOS, may know machines and containers you never typed into the Systems menu.
  - **How:** as root, add a file under `/etc/tuiui/systems.d/` (up to eight, each named `*.toml`): `name = "Example"` and `list = ["/usr/local/bin/example-systems", "list"]`. The file, that folder and the folder above it must be owned by root, must not be writable by the group or by others, and must not be a link. tuiui runs that program itself, with no shell, every 20 seconds, and gives it 3 seconds. It should print a JSON array of objects with `id`, `name`, `kind`, and optionally `reachable` and `self` (both count as false when left out). If the program fails, the previous list stays and is marked stale after 90 seconds.
  - **Limitations:** the Systems menu does not show these yet. With no such file, nothing changes and no program runs. Nothing is written to `systems.toml`.
- **Switching to another machine uses mosh when both machines have it.**
  - **Why:** an ssh session hangs or ends when you close the lid or change the network, and on a slow line every key waits for the other machine. mosh keeps the session and shows your typing at once.
  - **How:** nothing to set. Choose a machine under **host name ▾ → Systems** as before. tuiui uses mosh if version 1.4 or newer is on both machines, your locale is UTF-8, and a trial of 4 seconds at most shows that its packets (UDP ports 60000 to 61000) arrive. Otherwise it uses ssh, as until now, and says in one line why. tuiui does not bring mosh along.
  - **Installing mosh:** if one of the two machines has none, tuiui offers to install it with apt, dnf or pacman, or else with Homebrew. It names the machine with its address, shows the exact command and runs it only after your `y`, in your terminal, so `sudo` asks you there. A `y` typed before the question does not count. After an `n` it uses ssh and does not ask again for that machine; the **⚙** next to it has **Install mosh and connect…** if you change your mind (clear **Always use ssh** there first, if it is set). On a machine kept on ssh, that setting goes only once mosh has worked there.
  - **Passwords:** ssh asks once for each switch, as before. All steps share one connection, whose socket is in a folder only you can open and is removed at the end.
  - **A machine that died** while connected with mosh leaves its session on the other side. It does not end by itself for a week. A switch there ends it if nothing has come from it for a minute; a switch before that says so, and the next one ends it.
  - **Limitations:** if the other machine goes away for good, mosh keeps waiting and shows `Last contact … [To quit: Ctrl-^ .]`; `Ctrl+^`, then `.`, brings you back to your own desktop. With mosh on both machines but its ports blocked, a switch takes about 4 seconds longer; **Always use ssh** saves them. A mosh older than 1.4 is not replaced; the switch uses ssh and says so. Where the packages of the system only have an older one (Ubuntu 22.04, for example), only Homebrew is offered, if it is there and you are not root.
  - **Upgrade:** `tuiui reload` after the update, on the machine you sit at. The other machine needs no update. **Rollback:** reinstall the previous version. It ignores `ssh_only`, and drops it from the file when you add or remove a machine.
- **45 more apps in the store.** Newly listed in awesome-tuis, each with a recipe that brings what it needs. Among them the coding agents AgenC Core, Keen Code and SynapsCLI, the file managers elio and FileView, and Mole, sabiql, sshs, lfk, linear-tui and xleak. Find them in the store by name or category.
- **A documentation gate:** pull requests that change `src/`, the command line or settings (`src/clihelp.rs`, `src/config.rs`), the wire protocol (`src/protocol.rs`) or `install.sh` now require a matching doc update (`CHANGELOG.md`, `README.md` or `docs/protocol.md`) in the same PR, checked by `scripts/check_doc_gate.py` on `.github/workflows/doc-gate.yml`; use a `Docs-Reviewed: <why>` trailer to waive a rule. The rules live in `docs/doc-gate.toml`.

### Changed
- **Ctrl+Space pressed twice now sends Ctrl+Space to the program in the window, as `tuiui view` already does.**
  - **Why:** a program in a tuiui window could never receive Ctrl+Space (the byte 0): the desktop took it as its leader. Emacs needs it to set the mark.
  - **What:** press Ctrl+Space, then Ctrl+Space again. Until now that opened the Spotlight launcher, the same as Ctrl+Space and then Space. The launcher is now only on Ctrl+Space and then Space **without** Ctrl, so let go of Ctrl before you press Space.
  - **Upgrade:** takes effect when you attach again with the new version; apps keep running.
  - **Rollback:** reinstall the previous version.
- **A typed letter shows up sooner, and the desktop rests while nothing happens.**
  - **Why:** the desktop looked about 60 times a second whether an app, a key or a `tuiui` command had brought something. So a letter waited for the next look, twice: on its way to the app and on its way back.
  - **What:** it sleeps until something happens and then acts at once; still at most about 60 pictures a second. Four times a second it looks for what only time brings; a new file in the desktop folder shows up within about two seconds, as before.
  - **Upgrade:** `tuiui reload` is enough, your apps keep running. **Rollback:** reinstall the previous version and `tuiui reload`. Nothing is stored.
  - **Limitations:** the program in your terminal still looks for keys in steps of up to 16 ms. While no terminal is attached nothing changes.
- **The menu bar starts far fewer programs, and none while no terminal is attached.**
  - **Why:** the clock started the program `date` three times a second, and the numbers for the network, the volume and Bluetooth were asked for all day, also when nobody was looking.
  - **What:** the clock asks only when a new minute begins. While no terminal is attached the menu bar asks for nothing (a round that has begun is still finished); when you attach, the time is right at once and the rest follows within a moment.
  - **Upgrade:** `tuiui reload` is enough, your apps keep running. **Rollback:** reinstall the previous version and `tuiui reload`. Nothing is stored.
  - **Limitations:** another time zone shows with the next minute, not the next second. For about a second after you attach, the processor number is the average of the time you were away. While a terminal is attached, the network, volume and Bluetooth tools still run every three seconds, and on macOS the battery is asked for every second.
- **The app server sends only the rows of a screen that changed.**
  - **Why:** for each typed letter it sent the whole screen to the desktop, about 150 bytes for every cell: 1.5 MB for a window of 200 x 50. On a small machine that took longer than everything else.
  - **What:** only rows that differ are sent, and neighbouring cells that look the same share one description. If a message is lost, the desktop notices it with the next change on that screen and then asks for the whole one again.
  - **Upgrade:** it needs the new app server. After an update tuiui starts the new one by itself as soon as no app is running (one from before 0.3.1 it cannot replace: save your work and use **Restart app server** in **Settings → Updates**); until then everything works as before, at the old speed. **Rollback:** reinstall the previous version and `tuiui reload`; old and new versions understand each other. Nothing is stored.
  - **Limitations:** `tuiui view` still gets whole screens, and so does your terminal's side of the desktop its cells one by one.
- **A stop that nobody confirmed ends nothing, whoever sends it.**
  - **Why:** since 0.4.1 the commands ask first, but an older copy of tuiui or another program could still send the stop itself, and every app ended.
  - **What:** the desktop and the app server end only for a stop that was confirmed for exactly these two processes within the last minute. Otherwise everything keeps running, and a notice and the log name the process that asked.
  - **How:** nothing to set. `tuiui kill`, the **Shutdown** entry in the host-name menu and `Ctrl+Space` then `Q` work as before, with their question.
  - **Upgrade:** `tuiui reload` protects the desktop. The app server is protected once it is of this version; tuiui starts that one by itself as soon as no app is running. **Rollback:** reinstall the previous version and `tuiui reload`. An app server of this version that still runs then refuses the older `tuiui kill`; to be rid of it too, run `tuiui kill` before you reinstall, which ends every app.
  - **Limitations:** it guards against mistakes. A program that may write to your files, or `kill PID`, can still end tuiui.
- **`tuiui kill` and `kill-app` say "stopped" only when it is true.** They wait until the processes are gone, 10 seconds at most. If something still runs then, they name it and exit with 1; with `--json` the answer is `"stopped":false,"reason":"still running"`.
- **An app server that was stopped without a confirmation comes back.**
  - **Why:** the app server you are running keeps its older code while apps run in it, and one from 0.4.1 or before still ends on any stop message. Where `tuiui service` runs it with systemd, it then stayed off.
  - **What:** the desktop starts the next one and opens the saved seats again that were running. Apps that are not saved seats do not come back. After three times within 10 minutes it stays off, so that a program that repeats its stop does not keep it going round for ever; a notice, the log and `tuiui ps` say so.
  - **How:** nothing to set. `tuiui start` opens it again and starts the count over; now it also does so without a saved seat, while the desktop runs. After `tuiui kill` or `systemctl --user stop tuiui-apphost` it stays off as before.
  - **Upgrade:** `tuiui reload` is enough. **Rollback:** reinstall the previous version and `tuiui reload`.
  - **Limitations:** the limit counts only where systemd runs the app server. On macOS, or without the service, the desktop starts the next one each time, as before.
- **Where taOS is installed, saved seats open by themselves only after a planned restart.**
  - **Why:** `tuiui-seats.service` opened every saved seat at each start of the machine or container, also right after a crash that one of them may have caused.
  - **What:** the service asks taOS first. After a planned restart the seats open. After a crash, or if taOS does not answer within 60 seconds, they stay closed. The desktop runs in any case. A notice, the log, the new field `seats_closed` in `tuiui ps --json` and the new event `seats` in `tuiui ps --watch --json` say why, until none of those seats is closed any more. **Without taOS nothing changes.**
  - **How:** nothing to set. `tuiui start` opens all of them, `tuiui seat start NAME` one.
  - **Upgrade:** it counts from the next start of the machine. **Rollback:** reinstall the previous version; the count of recent crashes of each seat then starts over.
  - **Limitations:** it needs a user systemd. In a container without one, the seats open when you log in, as before.

### Removed
- **Eight apps left the store because they cannot be installed any more** without root or on a current system, or are no longer kept up: Plandex, cointop, csol, ID-Spoofer, grv, Productivity Timer, WireGuard Monitor and CatenaVetus. A copy you have installed stays and still runs; start it from a terminal.

### Fixed
- **Dropping one tiled window on another swaps their tiles, and maximise puts a tiled window back in its tile.**
  - **What was wrong:** with auto-tile on, dragging a window by its title bar onto the other and dropping it near the edge of the screen left the dragged one exactly on top of the other. The first tile was empty, and the window underneath could not be seen. Maximising a tiled window, or one snapped to the left or right half, and maximising again brought it back floating at the size it had before it was tiled.
  - **Now:** while auto-tile is on (`Ctrl+Space` then `T`), the two windows exchange tiles, and both stay visible. A second maximise (`Ctrl+Space` then `m`, or the title-bar button) returns a tiled window to its tile and a snapped window to its half. If the screen size changes while a window is maximised, it comes back floating at its earlier size, so a tile from another screen size is never used. After `tuiui reload` a window that was maximised at that moment has forgotten its tile too.
  - **Upgrade:** `tuiui reload`. Your apps keep running. **Rollback:** reinstall the previous version. Nothing is stored.
- **A helper program that leaves something running in the background can no longer hold up the desktop past its time limit.** A check that starts a program, such as the menu bar, stops waiting when its time is up even if that program left something else running. **Upgrade:** `tuiui reload`, your apps keep running. **Rollback:** reinstall the previous version. Nothing is stored.
- **A tool that takes tuiui for tmux and sends its server SIGUSR1 can no longer end the app server and your apps.** The signal is noted in the debug log and otherwise ignored. It takes effect when the app server itself starts with the new version: `tuiui reload` keeps the running app server, so the old behaviour stays until then. **Rollback:** reinstall the previous version.
- **Store apps that could not be installed, or did not start afterwards, work again.**
  - **What was wrong:** nobody had checked the list since the apps were added. Packages had been renamed, moved or withdrawn, some recipes built a folder they never fetched, and Homebrew now refuses the short name of a formula from somebody's own collection. For 12 apps the store looked for a program of the wrong name, so they never showed as installed.
  - **Now:** 63 apps have a repaired recipe or program name, such as termshark, jellyfin-tui, siggo, managarr, nchat and turbo. Those built from source go to a folder of your own, without `sudo`.
  - **pipx:** 46 apps are installed with it. On a machine with Python but without pipx they failed with `pipx: command not found`; now the store offers to install pipx first, as it does for Rust or Go.
  - **Not offered for Windows any more:** dbee, DOOM-ASCII, lazytrivy, valveFM and vv.
  - **Linux only now:** dvtm and vv, which do not build on macOS at present.
  - **macOS only now:** lazytrivy and valveFM, whose packages do not install or start on a plain Linux.
  - **Upgrade:** `tuiui reload` after the update. An app you already installed stays as it is. **Rollback:** reinstall the previous version, installed apps stay.
- **The dialog that removes a saved machine keeps the keyboard, and the list of machines cannot be lost while it is saved.** Why: keys typed while it was open went to the app behind it, so Enter could run a command that was waiting in a shell; and a full disk could leave `~/.config/tuiui/systems.toml` empty. Now `Esc` goes back to the list, every other key does nothing (removing still takes a click), and the file is replaced in one step. **Upgrade:** `tuiui reload` after the update. **Rollback:** reinstall the previous version.
- **Function keys, Insert, and keys with Shift, Alt or Ctrl now reach the program in the window as they do in tmux.** Examples: Alt+b and Ctrl+Right move by words, F5 and F10 are seen by the app, and Ctrl+\ is delivered correctly. The keys are encoded in the xterm form expected by apps running with TERM=xterm-256color (plain Home/End stay as `ESC [ H` and `ESC [ F`). Takes effect when you attach again with the new version; apps keep running. Rollback: reinstall the previous version. Limitation: F3 with a modifier does not arrive yet (crossterm 0.29 reads it as a cursor report), and ESC ESC can be seen as one Esc.
- **Hermes is recognised as the version of today starts itself.** Why: `tuiui ps --watch --json` said that no coding tool runs in such an app, because Hermes now begins as a Python command text and shows its screen with Node.js. What: that Node.js program, `hermes-agent/ui-tui/dist/entry.js` in any folder, now counts as `hermes`; other files in a folder called `hermes-agent` do not. Nothing to set, for scripts and other programs that read this list. Upgrade: update tuiui; the command itself does the recognising, so running apps and the desktop need no restart. Rollback: reinstall the previous version, nothing is stored.
- **The debug log (`~/tuiui-debug.log`) no longer mixes lines, and is not emptied by mistake.** Why: the desktop and the app server write to the same file, each line in several pieces, so two lines could end up in one. And two kinds of log were emptied at the next start, because they looked like a log of a version before 0.3.3: one with a line break in an app's name followed by digits, and one that the update window had created itself, with the record of that update. What: each line is written in one piece, line breaks in it are shown as `\n`, and the update window starts a new log the way tuiui does. A log of a version before 0.3.3 is still emptied once, and one that has grown over 4 MB starts again. Nothing to set. **Upgrade:** `tuiui reload` after the update; an app server that keeps running writes its lines the old way until it is replaced. **Rollback:** reinstall the previous version.
- **`tuiui launch` answers at once and correctly for a program that ends right away.** Why: it found the new app by diffing the app list before and after, so a program like `true` was gone before it looked and it reported `no new app appeared within 5s` (and two launches at once could report each other). Now `launch` gives the desktop a token and asks it which app it opened; the desktop answers with the app number and pid even when the program already exited, and the wait for the name ends when the app has exited. `tuiui launch --json` prints `{"app":N,...}` and exits 0. If the desktop does not say in time which app it opened (5 s, or 10 s while the app server is being replaced), `launch` exits 1 and says so; it no longer guesses. With a desktop older than this it still compares the list before and after. **Also new:** `tuiui ps` and `tuiui ps --json` show an app that has ended for five more minutes (the last 128), as `dead` and `"alive":false`; a script that only wants running apps looks at `alive`. `ps --watch` shows running apps only, as before. **Upgrade:** `tuiui reload` (apps keep running); ended apps stay in `ps` once the app server itself runs the new version. **Rollback:** reinstall the previous version.
- **Only what you confirmed is stopped.** If a seat or an app became another process between the question and your yes, `seat stop`, `kill-app` and `restart` ended the new one unasked. Now they ask again and show it.
- **`tuiui service uninstall` asks about the app server that the service really runs,** also when it was installed from a shell with another `XDG_RUNTIME_DIR`. If that one cannot be reached, it asks and says so.
- **`tuiui seat stop` switches the seat off even if the app server does not answer.** Since 0.4.1 it only reported the error, and the seat opened again at the next start. It still reports the error, with exit code 1, and says what it did.
- **Notices under the bell are shown whole.** Each was cut off after 26 characters, and "clear all" covered the last one, so a single notice could not be read at all. Now a long one takes several rows, and a click on any of them goes to its window.
- **The question "Restart the app server?" closes by itself when the app server has been replaced meanwhile.** Its apps were no longer the ones in the question.
- **In a very narrow window, under 30 columns, Cancel and the button beside it no longer overlap** in the Shut Down, Remove and Add Remote dialogs, where a click on Cancel could confirm.
- **`tuiui send APP -h` shows the help since 0.4.1,** as every other command does. To type `-h` into an app: `tuiui send APP -- -h`. (This was missing from the notes of 0.4.1.)
- **A crashed seat no longer opens by itself after `tuiui kill` or a restart of the machine.** If it was waiting to be started again when the desktop ended, the next desktop opened it, even if you had not asked for your seats. Now `tuiui start` or `tuiui seat start NAME` opens it; `tuiui reload` keeps the wait as before.
- **Apps in tuiui no longer see the tmux that tuiui itself was started from.**
  - **Why:** with tuiui started inside tmux, every app had that session's `TMUX` and `TMUX_PANE`. A tool in the app then talked to the outer tmux, and some refused to run.
  - **What:** nothing to set. Opening an app, or restarting the program in its window, no longer passes those two variables on. The desktop and the program in your own terminal are unchanged.
  - **Upgrade:** takes effect when the app server starts with the new version. After an update tuiui starts that one by itself as soon as no app is running.
  - **Rollback:** reinstall the previous version.
- **Arrow keys, Home and End now work in full screen programs that ask for application cursor keys,** for example many curses menus. Those keys were arriving in the ordinary form, so the program read an arrow as Escape and the menu did not move. It takes effect when the app server itself starts with the new version: `tuiui reload` keeps an app server that has apps running. **Rollback:** save your work, close the apps, reinstall the previous version, then `tuiui reload`; with apps still open the newer app server stays, and so does the new form of these keys.

## [0.4.1] - 2026-12-23

`tuiui kill --help` ended every running app instead of printing its help. Now help never runs a command, a mistyped command does nothing, and every command that would end a running app asks first, in words an agent can read too.

Upgrade notes:
- Update from **Settings → Updates** (or re-run `install.sh`), then `tuiui reload`. Your apps keep running, and the app server does not have to be restarted.
- **Until you have updated,** do not run `tuiui kill --help` or `tuiui reload --help`: 0.4.0 and older carry the command out. `tuiui --help` is safe.
- **If a script or an agent of yours ends apps,** read "Breaking" below.
- Roll back by reinstalling 0.4.0 over the binary you run (`command -v tuiui`), then `tuiui reload`. Nothing is stored that 0.4.0 cannot read. The commands act without a question again then.
- **Tested for this release:** the automatic tests on Linux and macOS, among them every command with `--help`, with an unknown flag and with a word too many, next to a running app that had to stay. **Known gap:** `tuiui service uninstall` asks about the app server of the folder your shell uses (`XDG_RUNTIME_DIR`). If the service was installed with another one, it ends that app server without a question. **Not tested:** `tuiui service uninstall` with a really installed service, and the question on screen in every terminal program.

### Breaking
- **Scripts have to confirm a stop.** `tuiui kill`, `kill-app`, `restart` and `seat stop` no longer end a running app at once when nobody can be asked: without a terminal, or inside a tuiui window. Nothing is stopped then and the exit code is 6. The same goes for `tuiui service uninstall`, and on macOS `tuiui service install`, when that would end the app server.
  - **What to do:** ask first with `--json`, look at `sessions`, then pass on the code: `code=$(tuiui kill-app work --json | jq -r '.confirm // empty')`, then `[ -z "$code" ] || tuiui kill-app --confirm "$code" work`. An empty code means that nothing was running. `--confirm` goes right after the command. The code fits only the sessions that were listed, so it cannot be written into a script once and for all.
  - **No question** where nothing would end: `kill-app`, `restart` or `seat stop` when that app does not run, `kill-app all` (it only clears away apps that have ended), `tuiui reload`. `tuiui kill` also asks when no app runs, because it ends the app server.
- **Unknown flags and extra words are refused** with exit code 2, by every command. Many ignored them before, so `tuiui reload now` reloaded.
- **`tuiui msg` no longer passes on** `Shutdown`, `ConfirmCloseYes`, `ActivityKill` and `ActivityConfirmKill`, which end apps or answer a question on somebody's screen. Use `tuiui kill` or `tuiui kill-app`.

### Added
- **A question before apps end, for people and for agents.** Why: an agent that only wanted to read the help ended its own session and everybody else's.
  - **In a terminal** you see the sessions that would end and answer `y`. `Enter` alone keeps everything running.
  - **An agent or a script** gets the same as text (or JSON with `--json`): that nothing was stopped, the name and state of each session that would end, whether it runs inside one of them itself, and the exact command that confirms it. If a session starts or ends in between, that command is refused and the new list shown.
  - **`Ctrl+Space` then `Q`** opens the Shut Down dialog instead of ending everything at one key. **Cancel** is selected; `←`/`→` or `Tab` and `Enter` choose. The dialogs of the host-name menu (Exit, Restart, Shut Down) can be answered from the keyboard the same way.
- **Help for every command:** `tuiui <command> --help` (or `-h`) prints how to use it, `tuiui --help` lists them all. What follows `--` or the program of `tuiui launch` still belongs to that program: `tuiui launch htop --help` opens htop's help.
- **One line in `~/tuiui-debug.log` for every stop:** which command, from which process or app, which apps, and how it was confirmed. Stops on screen (the close dialog, the Activity Monitor, Shut Down) are logged too.

### Fixed
- **`--help` after a command no longer runs it.** `tuiui kill --help` ended the desktop with all its apps and `tuiui reload --help` reloaded it. In all earlier versions.
- **Restart app server in Settings → Updates asks first.** One `Enter` on that row closed every app. The dialog, which also opens after an update that needs the restart, can now be answered from the keyboard: **Keep apps** is selected, `←`/`→` or `Tab` and `Enter` choose.
- **The button `Enter` presses is the bright one** in the close, Exit, Restart, Shut Down and app server dialogs. In the close dialog it was the darkest of the three, so another button looked selected.

## [0.4.0] - 2026-12-23

The store can be used from scripts and other programs, tuiui does far less while nothing happens and shows what you type sooner, and it recovers by itself when its app server ends. It also refuses a saved machine whose address `ssh` would read as an option, and brings store recipes up to date.

Upgrade notes:
- Update from **Settings → Updates** (or re-run `install.sh`), then `tuiui reload`. Your apps keep running.
- **The app server you are running keeps its older code** as long as apps run in it, and nobody has to end a session for this update. Until it is replaced, typing is not faster yet and the app server uses as much CPU as before; the rest of this release works with it.
  - **Started by 0.3.1 or newer:** it is replaced on its own once no app is running.
  - **Started by 0.3.0 or older:** it is never replaced on its own. When it suits you, save your work, run `tuiui kill`, then `tuiui`. **This closes every running app.** Settings → Updates shows whether yours is still on an older version.
- Roll back by reinstalling 0.3.3 over the binary you run (`command -v tuiui`), then `tuiui reload`. Nothing is stored that 0.3.3 cannot read, and apps installed from the store stay.
- **If you opened a file in a file manager window of another machine before:** check the file with the same path on this machine. Such a window opened the file of this machine, not the one of the other, so an edit may have changed yours. Now it refuses and says so; copy the file here first.
- **Measured on one Linux machine,** the time from a key to its picture with `cat`: 44 ms before and 26 ms now in the middle, and 66 ms before and 35 ms now for the slowest in a hundred. On a busy machine it is slower: 48 before and 28 now, 80 before and 54 now.
- **Tested for this release:** the automatic tests on Linux and macOS, and an update from 0.3.3 with running apps and back again on both. With the installed service, an update from 0.2.19 and from 0.3.3 on Debian 13 and Ubuntu 24.04 (systemd 257 and 255), also after a reboot. Copying special file names with the `scp` of OpenSSH 8.9 to 10.5; the one of 8.2 refuses them, as described below. `tuiui store install` really installed all 14 agents on Linux (x86_64 and arm64) and on an Apple-silicon Mac, without administrator rights. The store recipes that changed were really installed on Linux (x86_64) and an Apple-silicon Mac, tui-shop and wb on Linux only and valveFM on the Mac only, as they are offered; bluetuith, SuperChat and BrogueCE also on Linux arm64. **Not tested:** the other store recipes, the files of bluetuith and SuperChat for an Intel Mac and for 32-bit systems, the file manager by hand against a second machine, copying with the `scp` of OpenSSH 8.7 and 8.8, a second machine whose login shell is zsh or tcsh, an agent after signing in to it, a whole install as root, an Intel Mac beyond building it, CPU use on macOS and on small boards such as a Raspberry Pi, a run of several days, and the update button in Settings.

### Security
- **Store recipes use the current address of each project.**
  - **What was wrong:** the recipes of bluetuith, BrogueCE, endcord, pass-cli, RadioGoGo, Slack-term, SuperChat, tui-shop and wb named an account the project has since left. The addresses of damon and valveFM were gone.
  - **Now:** each names the account the project belongs to today, checked by GitHub's own number of the project. For damon and valveFM that number is gone with the old address; there the code, its history and its author show that it is the same project. **endcord is now called donacord**, in the store too; its installer puts it into `~/.local/bin` without asking for `sudo`. **tizonia is no longer in the store:** its installer needs a server that was shut down.
  - **Also fixed:** BrogueCE is built for the terminal and put where the launcher finds it (before, its recipe built the version with its own window). SuperChat installs the program under the name the store starts; its own installer called it `sc`. bluetuith is installed from its released files, because its source does not build on macOS.
  - **Checked downloads:** bluetuith (0.2.7) and SuperChat (0.6.1) are installed in this one version, and only if the downloaded file has the SHA-256 checksum the recipe names. BrogueCE says which packages are missing instead of ending in a compiler error.
  - **What to do:** nothing for apps you have installed; they stay. endcord no longer shows up in the launcher by itself: install donacord from the store. valveFM can be installed on macOS only. A newer bluetuith or SuperChat comes with a later version of tuiui.
  - **Upgrade:** `tuiui reload` after the update. **Rollback:** reinstall the previous version, nothing is stored.
- **Three holes closed in how tuiui talks to your other machines.** They are in every version from 0.2.0 to 0.3.3. Nothing opens by itself: for the first two you have to open, copy or change something with a name that somebody else chose, for the third switch to or browse a machine whose address somebody else wrote. **What to do:** update; that fixes all three. **Upgrade:** `tuiui reload` after the update. **Rollback:** reinstalling an older version brings them back.
  - **Copying files between machines.** With an `scp` older than OpenSSH 9.0 on this machine, a file or folder name on the other machine could contain a command, and copying it in the file manager ran that command there, with your account on that machine. Now such paths go over SFTP, where no shell reads them.
  - **Browsing a machine whose login shell is fish.** A name with a backslash and a quote could run a command there when you opened a folder with that name, or renamed, moved or deleted a file or folder with it, in the file manager. Now a path with a backslash is refused with a message.
  - **A saved machine whose address starts with `-`.** `ssh` read it as an option, and an option can start a program on your own machine. It could only get there through `~/.config/tuiui/systems.toml` or the "Add Remote" form. Now the form does not accept it, switching to it says so, and the file manager's `ssh` and `scp` no longer take it for an option. No real machine name starts with `-`, so nothing else changes.
- **Copying brings only the file you chose.** `scp` read a name with `*`, `?` or square brackets on the other machine as a pattern, brought other files too, and could overwrite files of those names in the folder you copied into.

### Added
- **`tuiui store list` and `tuiui store install <id>`: the store for scripts and other programs.** Why: a program that starts coding agents on your machines, such as taOS, had no way to see which ones are there or to install a missing one. For 14 coding agents: Claude Code, Codex, opencode, Hermes, Kilo Code, Antigravity, Amp, Grok Build, Cursor CLI, Pi, Command Code, Devin, Muse Code and GitHub Copilot.
  - **How:** `tuiui store list` shows each one with its id, whether it is installed, its version, and what is missing if it cannot be installed here. `tuiui store install codex` installs it; the launcher shows it the next time you open it. With `--json` both answer in JSON (`list` one object, `install` one object per line); the README has the format. The desktop does not have to run.
  - **What an install may do:** it runs the vendor's own installer, with your rights only. It cannot ask questions, gets no `sudo`, does not see the caller's other environment variables, ends after 15 minutes at the latest, and ends when the caller goes away. Only the ids of the built-in list are accepted, never a command.
  - **As root it refuses,** also under `sudo`. `--allow-root` allows it, for a machine or container whose only user is root: the installer then runs as root, and the two protections (no `sudo`, and on Linux no way to more rights) do nothing. Without it, tuiui does not start an installed agent as root to ask for its version either: `list` leaves the version out, as does `install` for an app that is already there.
  - **It does not replace another program:** if the installer may write over one that is not a listed app, in its own folder or in `~/.local/bin`, the install is refused and names it. The same goes for a file there that cannot run, and for a link to nowhere, unless an app of the list left it behind.
  - **The folder you stand in decides nothing:** empty and relative entries of `$PATH` are ignored when looking for these apps and when installing.
  - **npm packages** go to npm's own folder if you may write to it, else to `~/.local`, so a Node.js that came with the system needs no root.
  - **Limitations:** Linux and macOS. An installer may add a line to your shell's startup file, as it does when you run it by hand. `install` does not update an app that is already there. On macOS `sudo` is kept away by a stand-in that comes first on the search path, not by the system as on Linux.
  - **Upgrade:** nothing to do. **Rollback:** reinstall the previous version; installed apps stay.
- **Seven more coding agents in the store:** Grok Build (xAI), Cursor CLI, Pi, Command Code, Devin, Muse Code and GitHub Copilot. Antigravity can now be installed from the store too.

### Changed
- **The app server rests while your apps do nothing, and passes on what they show sooner.**
  - **Why:** it copied the whole screen of every app about 60 times a second, for every attached desktop and viewer, only to find out that nothing had changed. A typed letter waited for the next of these steps.
  - **What:** it sleeps until an app or you do something, then sends only the apps that changed, once they have been silent for 2 ms, or for 8 ms while a larger part of a screen is being drawn, and after 16 ms at the latest; at most about 60 times a second. So a page that an app draws in several steps is shown whole in most cases. A key goes to the app at once. `tuiui ps` no longer copies screens to learn their size.
  - **How:** nothing to set.
  - **Upgrade:** this lives in the app server, and an update never ends your apps. A running app server of 0.3.1 or newer is replaced on its own once no app runs in it; until then it works as before. To have it at once, save your work, run `tuiui kill`, then `tuiui`. **This closes every running app.** If you installed the app server as a service from another copy of tuiui, first run `tuiui service install` with the copy you want to use; on macOS that restarts the service and closes the apps too.
  - **Rollback:** install the previous version, then the same steps; without them the running app server stays. Nothing is stored.
  - **Limitations:** the desktop itself still works in steps of 16 ms, so a typed letter still waits for those.
- **An attached desktop uses far less CPU while nothing happens.** Why: the desktop was drawn and sent to your terminal about 60 times a second, changed or not, and every open app made that dearer (about 20% of a core with 30 idle apps). What: it is drawn when an app, a key, the mouse, the menu bar or a `tuiui` command changes something, and at least once a second for the few things that only time changes; a frame that would change nothing on your screen is not sent. Nothing to set. Upgrade: `tuiui reload` is enough, your apps keep running. Rollback: reinstall the previous binary and `tuiui reload`.

### Fixed
- **A file manager window on another machine no longer opens or shows files of this one.**
  - **What was wrong:** opening a file there, its preview, Get Info and the small pictures used the file with the same path on this machine, if there was one. Someone could edit their own `/etc/hosts` and take it for the one of the other machine.
  - **Now:** opening a file and Get Info say that this is not supported yet, the preview says so too, and pictures show the icon of their kind. Folders open as before; listing, copying, renaming, moving and deleting always worked on the other machine.
  - **What to do:** copy the file to this machine to open it. If you edited a file in such a window before, check the file with the same path on this machine.
  - **Upgrade:** `tuiui reload` after the update. **Rollback:** reinstall the previous version, nothing is stored.
- **The file manager copies files with special characters in their name between machines, also with an older `scp`.**
  - **What was wrong:** `scp` before OpenSSH 9.0 (Ubuntu 22.04 and older, for example) passes the path on the other machine through the shell there. Names with spaces, quotes, parentheses and the like did not arrive.
  - **Now:** such paths are copied over SFTP, and only the file you chose is copied, also if its name has `*`, `?`, `[`, `]` or a backslash in it and other files there have similar names. Paths with plain names are copied as before. Nothing to set.
  - **Limitations:** needs OpenSSH 8.7 or newer on this machine and SFTP on the other one (the default of its ssh server). With an older `scp` such a file is not copied, nor is anything into a folder with square brackets in its name on the other machine, and `~/tuiui-debug.log` says that `scp` failed. Files with square brackets and otherwise plain names are copied with an older `scp` too.
  - **Upgrade:** `tuiui reload` after the update. **Rollback:** reinstall the previous version, nothing is stored.
- **The file manager says why something failed.** When a new folder, renaming, pasting or deleting did not work, the reason was cleared from the status line before it could be read. Now it stays until the next action. **Upgrade:** `tuiui reload` after the update. **Rollback:** reinstall the previous version.
- **The file manager refuses names with a backslash on another machine.** Not every login shell there reads such a name the same way. Opening a folder with such a name, or renaming, moving, deleting or copying a file or folder with one within that machine, or typing one as a new name, now says so in the status line and does nothing. Copying such a file to or from this machine works, with OpenSSH 8.7 or newer here. **What to do:** rename it in a terminal on that machine. Files on this machine are not affected. **Upgrade:** `tuiui reload` after the update. **Rollback:** reinstall the previous version.
- **New service files are read by systemd also if it is busy at first.** tuiui asked once, after the files were written, and never again; now it asks up to three times, and `~/tuiui-debug.log` says so if all of them failed. **Upgrade:** `tuiui reload` after the update. **Rollback:** reinstall the previous version, nothing is stored.
- **An app is found also where its installer puts it, and is not mixed up with another one of the same name.**
  - **What was wrong:** the launcher and the store looked only in the folders of `$PATH` and in `~/.local/bin`. opencode, Grok and Amp install into folders of their own and could be missing after the install. Kilo Code and the editor `kilo`, or the two different programs called `grok`, were listed for one another.
  - **Now:** for the 14 agents above tuiui also looks in the installer's own folder, and tells them apart by where the program really lies. If it cannot tell, it lists them as before.
  - **Upgrade:** `tuiui reload` after the update. **Rollback:** reinstall the previous version, nothing is stored.
- **Amp installs without Homebrew**, and opencode without Node.js: the store uses the vendor's own installer for both.
- **`tuiui kill`, `tuiui reload` and `tuiui launch` no longer depend on a second wake-up when nobody is attached.**
  - **What was wrong:** the daemon took up such a command only when a second, separate wake-up reached it. If that one got lost, the command had no effect: `reload` gave up after 5 seconds, and `kill` still said "shutdown requested".
  - **Now:** the daemon looks for waiting commands itself once a second. The wake-up still makes them work at once in the normal case.
  - **Upgrade:** `tuiui reload` after the update; your apps keep running. If that one reload has no effect, run it again. **Rollback:** reinstall the previous version, nothing is stored.
- **A Claude Code session that waits for you while its background shell runs now shows as `idle`.**
  - **What was wrong:** `tuiui ps`, `tuiui wait` and programs that read `tuiui ps --json` showed `unknown` for it, so `tuiui wait <app> --for idle` never ended. Renaming its window did not rename the session until the shell was done.
  - **Now:** it counts as `idle`, because you can type the next message. The background shell may still be working.
  - **Upgrade:** nothing to do. **Rollback:** reinstall the previous version, nothing is stored.

- **`tuiui kill` also works at once while tuiui is still starting.**
  - **What was wrong:** the daemon did not look at a `kill` that came during its start. If its app server was stopped by that same `kill`, or did not answer, the daemon went on waiting for it, for 5 to 10 seconds or more. A `tuiui start` in that time said "already running", and nothing was running soon after.
  - **Now:** the daemon gives up its start within about a second, and stops the app server it was starting. If the installed service (`tuiui service install`) is starting it, the daemon waits until it is up and stops it then, at most 15 seconds. If no app server comes up, `~/tuiui-debug.log` says why.
  - **Limitations:** an app server that the service needs more than about 5 seconds to start is not stopped; run `tuiui kill` again then. While the daemon waits, `tuiui start` can still say "already running".
  - **Upgrade:** nothing to do. **Rollback:** reinstall the previous version, nothing is stored.

- **One program that runs out of memory no longer closes every window, and tuiui recovers by itself when its app server ends.**
  - **What was wrong:** with `tuiui service install` on Linux, the system stopped the whole app server, with every window in it, as soon as one program in it ran out of memory. The app server came back empty, but the desktop stayed tied to the one that was gone: saved seats stayed closed, and `tuiui start` and `tuiui launch` said "no new app appeared within 5s" until you ran `tuiui kill`. The same happened on every system when the app server crashed.
  - **Now:** only the program that ran out of memory ends (the units set `OOMPolicy=continue`). If the app server itself ends, the desktop closes the windows that went with it, says so in the message list of the menu bar, connects to the next app server and opens the saved seats that were running, once each. `tuiui launch` and `tuiui start` work again at once. On Linux with the service, the service brings the app server back; otherwise the desktop does, after 5 seconds (on macOS through the installed LaunchAgent, if there is one).
  - **What stays as it was:** a seat you had stopped stays stopped, and nothing comes back after `tuiui kill` or `systemctl --user stop tuiui-apphost`. Opening an app or `tuiui start` brings tuiui back after such a stop.
  - **Limitations:** apps that are not saved seats are not opened again, and a program starts anew: what it had not saved is lost. A seat that takes the app server down with it counts as crashed, and is given up after 5 times in 30 minutes. Some systems have a separate guard (`systemd-oomd`) that can still end the whole app server.
  - **Upgrade:** `tuiui reload` after the update; your apps keep running. That also brings the installed units up to date, and the new memory rule holds for the app server that is already running. Units you edited are left alone: `tuiui service status` names them, and `tuiui service install` replaces them. **Rollback:** reinstall the previous version and run `tuiui reload`. It takes the new units for edited ones and leaves them alone; they work with it.

## [0.3.3] - 2026-12-22

A security fix for the debug log. Please update.

Upgrade notes:
- Update from **Settings → Updates** (or re-run `install.sh`), then `tuiui reload`. Your apps keep running.
- **Did you ever type a password into "Add Remote…" (host-name menu → Systems)?** Then it was in `~/tuiui-debug.log`. Change that password if other people can log in to that machine, or if you gave the log to someone or have it in a backup.
- **The debug log is emptied once**, at the first start of this version, together with the record of this update. Copies of it elsewhere are not touched.
- Roll back by reinstalling 0.3.2 over the binary you run (`command -v tuiui`), then `tuiui reload`. It writes such lines again; the next update empties the log again.
- **More than one tuiui running for your account** (`--instance`)? Update reloads one of them. Run `tuiui --instance <dir> reload` for each other one too: until then it still writes what you type into its forms to the same log.
- **Tested for this release:** the automatic tests on Linux and macOS, with every form, a key, launch arguments, an `--answer` rule and `tuiui send`. **Not tested:** the update button in Settings.

### Security
- **The debug log no longer holds what you type, and only you can read it.**
  - **What was wrong:** all earlier versions with that form wrote each character typed into a form of tuiui to `~/tuiui-debug.log`, also the SSH password in "Add Remote…". They also wrote the arguments of `tuiui launch`, of apps you start and of `places_command`, and the texts of `--answer` rules, which can hold a token. The file was created with the usual file rights, so on many systems other accounts can read it, and the Logs window has a key to copy it. Keys typed into your apps were not logged.
  - **Now:** the log names the message and leaves its content out, unless that content is known to be harmless. The file is readable for you alone.
  - **Upgrade:** nothing to do, see the notes above. **Rollback:** see above.
  - **Limitations:** the log still holds names, folders, host names and the program an app was started with, so look through it before you give it to someone.

## [0.3.2] - 2026-12-22

For programs that work with tuiui: a live list of your running apps that also names the coding tool in each terminal. The desktop itself looks and works as before.

Upgrade notes:
- Update from **Settings → Updates** (or re-run `install.sh`), then `tuiui reload`. Your apps keep running.
- **The app server you are running keeps its older code** as long as apps run in it, and nobody has to end a session for this update: the live list works with it.
  - **Started by 0.3.1 or newer:** it is replaced on its own once no app is running.
  - **Started by 0.3.0 or older** (corrected after the release; this note first said that it is replaced on its own too): it is never replaced on its own, also not when it is idle. When it suits you, save your work, run `tuiui kill`, then `tuiui`. **This closes every running app.** Settings → Updates shows whether yours is still on an older version.
  - Until it is replaced, each look of `tuiui ps --watch` adds a line to `~/tuiui-debug.log`.
- Roll back by reinstalling 0.3.1 over the binary you run (`command -v tuiui`), then `tuiui reload`. Nothing is stored that 0.3.1 cannot read.
- **Tested for this release:** the automatic tests on Linux and macOS, with stand-ins for the tools. By hand on Linux, `claude`, `grok`, `kilo` and `agy` typed into a shell were each named; the matching of names was made stricter after that and checked against their command lines only. **Not tested:** the other ten tools, real tools on macOS, and the update button in Settings.

### Added
- **`tuiui ps --watch --json`: the app list as a live stream.** Why: a program that shows your running sessions somewhere else had to ask again and again. What: it prints every app, then one JSON line for each change (new, changed, gone), and says so when the app server ends. How: run `tuiui ps --watch --json`; the lines are described in `docs/protocol.md`. They leave out an app's launch arguments, which can hold a password or token; `tuiui ps --json` still has them. It is a command for scripts, so there is no key or setting for it.
- **`tuiui ps --json` names the coding tool in each terminal, also one you typed into a shell yourself.** New fields: `tool` (14 known tools, else `null`), `tool_pid`, `tool_started`, `tool_cwd` (the tool's own folder) and `started`.
  - **How it knows:** it asks the system which program is in front in that terminal, also under `node`, `python` or a wrapper script. It never reads the screen.
  - **New state `paused`:** a tool stopped with `Ctrl+Z` keeps its name and is `paused` until you type `fg`. `tuiui wait <app> --for paused` waits for it.
  - **Upgrade:** nothing to restart, it works with the app server you are running. An app server started by an older version writes a line to `~/tuiui-debug.log` for every look of `ps --watch` (about 5 MB a day, and the log is emptied at 4 MB); that ends when it is next started anew. A script that lists every possible `state` should accept `paused`.
  - **Rollback:** reinstall the previous version; the fields and `--watch` are gone, nothing is stored.
  - **Limitations:** not seen are tools on another machine or in a container the terminal is connected to, inside `tmux` or `screen`, in the background, or under another name. Another program with exactly a tool's name, such as Debian's `pi`, is taken for the tool. The state is known for Claude Code only; other tools are `unknown` while they run.

### Changed
- **Titles, labels and names in `tuiui ps --json` end after 1 KB.** A program can set a title of any length, and each change of it is printed again. Nothing to set; rollback: reinstall the previous version.
- **`state` in `tuiui ps --json` and `tuiui wait` belongs to the tool in front.** With another coding tool in front of a Claude Code session in the same terminal it is now `unknown`; it was the state of that Claude session.

### Fixed
- **A session file left behind by an earlier Claude Code no longer gives its state or name to another program (Linux).** After a crash the file stays, and the system can give its process number to something else. tuiui now also compares the start time. Nothing to set; rollback: reinstall the previous version. On macOS only the process number is compared, as before.

## [0.3.1] - 2026-12-22

A fix release: the five steps that 0.3.0 asked you to do by hand are gone, and an app that hangs no longer freezes the others.

Upgrade notes:
- **Updating from 0.3.0 on Linux closes a desktop that is attached.** Your apps keep running; run `tuiui` to attach again. That is a fault in 0.3.0, fixed here.
- **Going back to 0.3.0 can print a failure although it worked:** its `tuiui reload` may say "the daemon did not exit for the reload within 5s". `tuiui ps` shows that your apps are still running.
- Update from **Settings → Updates** (or re-run `install.sh`), then `tuiui reload`. Your apps keep running.
- **One last time** two parts have to be restarted by hand, because the versions that are running now cannot do it themselves:
  - **The app server.** Until it is restarted it keeps the 0.3.0 code, without the fix for hanging apps. Save your work, run `tuiui kill`, then `tuiui`. **This closes every running app.** Settings → Updates shows whether it is still on the older version. From the next update on, an idle app server is replaced on its own. If you installed the service (`tuiui service install`) with another copy of tuiui, the app server starts from that copy: run `tuiui service install` with the copy you want before `tuiui kill`, also when you roll back.
  - **The client you are attached with.** Detach (`Ctrl+Space` then `q`) and run `tuiui` again. Later updates do this for you.
- **If a hanging app has already frozen everything** (0.3.0 and older): `tuiui kill` alone leaves the app server running, and ending the hanging app does not help. Run `tuiui kill`, find the app server with `ps -axww -o pid,args | grep -- --apphost`, end that process with `kill <pid>`, then run `tuiui start`. This closes every app of that desktop. If more than one app server is listed, take the one whose `--instance` is the socket directory of the frozen desktop (one without `--instance` belongs to the default desktop), and for a desktop other than the default use `tuiui --instance <dir> kill` and `tuiui --instance <dir> start`.
- **Start at boot on systemd:** run `tuiui service install` once more if you want it turned on for you.
- Roll back by reinstalling 0.3.0 over the binary you run (`command -v tuiui`), then `tuiui reload`. The app server keeps the 0.3.1 code until you restart it: save your work, run `tuiui kill`, then `tuiui` (this closes every running app). Before you go back, read the rollback line of the entries below.
- **Tested for this release:** a real update from the published 0.3.0 to this build and back, on Linux and macOS, with running apps: the file replaced, then `tuiui reload`. **Not tested:** the update button in Settings, a real reboot and a real logout. The automatic tests ran on Linux and macOS with stand-ins for the system services.

### Changed
- **`tuiui service install` now turns on the start at boot itself (Linux / WSL with systemd).** A start at boot needs systemd lingering, and tuiui only printed the command for you to run.
  - **What:** when lingering is measured off, install runs `loginctl --no-ask-password enable-linger <uid>` with your user id and measures again. It never uses sudo. Lingering keeps **all** your user services running after you log out, not only tuiui's. If lingering is already on, or cannot be read, nothing is run.
  - **How:** `tuiui service install`; `tuiui service status` shows `starts at boot: yes / no / unknown`. If the system refuses, the install still succeeds and prints `loginctl enable-linger <user>` for you to run.
  - **Uninstall:** `tuiui service uninstall` turns lingering off only if tuiui turned it on (it remembers that in `~/.local/share/tuiui/linger-enabled`, or under `$XDG_DATA_HOME`). Lingering that you turned on is left on.
  - **Upgrade:** run `tuiui service install` once more. An update on its own never turns lingering on, because you did not ask for it then.
  - **Rollback:** older versions do not turn lingering off. Before going back, run `tuiui service uninstall` (this closes the desktop and its apps), or run `loginctl disable-linger <user>` yourself.
  - **Limitations:** the refresh of the installed files after an update does not turn lingering on; only `tuiui service install` does. A refusal is reported without the system's own error text; run the printed command to see it. Lingering is one setting for your user: if something else came to rely on it after tuiui turned it on, uninstall still turns it off. An uninstall from a shell that cannot reach `systemctl --user` leaves it on.
- **After `tuiui reload`, the attached client moves to the new version too.** Why: the client reconnected but stayed the old process, so fixes in the client reached nobody until they detached and ran `tuiui` again. What: after a reload (`tuiui reload`, menubar **Restart**, **Settings → Update & Reload**), a client that finds a different file at the path it was started from first asks it for `version`, then replaces itself with it, keeping its process id, command line and environment; your apps keep running. If the file is gone or does not answer, the old client writes one `reexec:` line to `~/tuiui-debug.log` and carries on; on Linux it stays attached, on macOS it starts whatever is at its path, as before, and may exit. Upgrade: this works from the first update **after** the release that contains it; for the update that installs it, detach (`Ctrl+Space` then `q`) and run `tuiui` again. Rollback: reinstall the previous binary and `tuiui reload`; a client that has this change moves to the older file as well. Limitations: the path is resolved through symlinks at start, so an install that points a symlink at another file keeps the old client until you detach; `tuiui attach` (with or without `--takeover`) still exits with "no daemon running" on a reload, as before; checked on Linux only.

### Fixed
- **An app that stops reading its input no longer freezes every other app.** Pasting a lot of text into a hung or busy app locked up the whole desktop, and even `tuiui kill` left the app server running.
  - **Why:** the app server wrote input to the app and waited for it to be read, while holding the lock all apps share.
  - **What:** each app now has its own input queue, so only that app waits. A slow app still gets everything, complete and in order. If the queue is full, the window (or `tuiui view`) says so on its bottom row: "Not delivered: this app is not reading its input". The Enter after lost input is held back once, so it cannot submit something half typed; press it again to send it anyway. This counts per connection: an Enter sent from another one, such as `tuiui view`, is not held back. `tuiui view` now limits a paste to 192 KiB, as the desktop does.
  - **How:** nothing to set. This lives in the app server, so it takes effect once the app server runs the new version.
  - **Rollback:** reinstall the previous version. The running app server keeps this change until you restart it: save your work, run `tuiui kill`, then `tuiui` (this closes every running app). Nothing is stored.
  - **Limitations:** at most 1 MiB waits for one app. While that is full, new input for that app is dropped (a whole keystroke or paste at a time, never part of one), and `~/tuiui-debug.log` names the app once. That includes `Ctrl+C`; closing the window or `tuiui kill-app` still ends the app. `tuiui send` then exits 1 and says what was not sent; it also exits 1 if the app has ended by then. A `send` that succeeds means the input is queued for the app, not that the app has read it.
- **An idle app server on an older build is now replaced automatically after an update; no more manual `tuiui kill`.** Why: `tuiui reload` restarts only the daemon, so the running app server kept the previous build's code until a person ran `tuiui kill` by hand, which closes every running app and loses work that was not saved. The 0.3.0 release note had to tell everyone to do it. What: the app server now reports its build version on the roster (apphost protocol v11, additive; `MIN_COMPAT` is unchanged, so an older app server keeps working and is simply left alone). When the daemon connects to an app server of a different build that owns no running app, it asks that server to exit (the decision is made inside the app server in one atomic step under its host lock, so an app launched at that exact moment is never closed), waits for its socket to drop, and brings up the current build through the per-user service when one is installed, never leaving two. With apps running, nothing is closed: the replace is retried at the first moment none is running, even when no desktop is attached, and **Settings → Updates** shows a **Restart app server** row so you can do it yourself when you choose. An app that has exited but is still listed does not count as running, so it does not block the replace; its last output is already gone the moment it exited (the window closes on exit, as before), so the replace never destroys output you could still see. How: automatic; update and `tuiui reload` as usual. Upgrade: the first replace happens on the next daemon connect after the update; an older app server (protocol v10 or earlier) never answers the replace request and is left running, but **Settings → Updates** shows it is on the older version, so restart it once by hand to pick up the build. Roll back by reinstalling the previous binary: it ignores the build field and the replace request, so nothing changes. Limitations: builds are compared by version number, so a dev channel update that keeps the number does not trigger the replacement; a busy app server of an older build is not replaced until its apps end (Settings offers the manual row); an app server older than protocol v11 cannot be replaced automatically at all. If the service runs a different binary than the daemon, the daemon asks it to replace itself once and, when it comes back still on another build, keeps it and shows the **Settings → Updates** row instead of asking again; a launch that races that replacement now reports "the app server is being replaced after an update; try again in a moment" instead of a lost launch. The desktop stays usable while the replacement starts, and an app you launch in that moment (or the assistant) opens in the new app server: a line above the dock says "Starting <name>" at once, and the keyboard stays with the window you are in until the new one appears. If the app server does not start, the daemon tries again every few seconds until one answers, and what you launched meanwhile opens then; a `tuiui reload` before that drops it. If the whole replacement is over within a tenth of a second, `tuiui launch` can report that no app appeared although it opened: check `tuiui ps` before launching again. An app that cannot be started, at any time, is now named in a line above the dock ("Could not start <name>") instead of nothing happening; the reason is in the log (`~/tuiui-debug.log`).
- **A socket directory of your own that lost its read permission repairs itself again; tuiui no longer asks you to run `chmod 700`.** Why: since 0.3.0 a socket directory without a read bit for its owner was refused outright, and the fix was to run `chmod 700 DIR` by hand (the 0.3.0 release notes still list it as a stopgap). tuiui repaired such a directory itself before 0.3.0; the repair came back. What: on Linux, when opening your own socket directory fails because you have no read bit, tuiui reaches it through an open file handle that needs no read permission (`O_PATH`, following no symlink), checks it is a directory you own, and sets mode `0700` with `chmod` on that handle's own `/proc/self/fd/<n>` link WITHOUT opening it (the link leads to the same object and `chmod` checks only ownership, so the missing read bit does not block it); this works on every kernel, and tuiui verifies through a fresh open that it is the same directory, still yours, at mode `0700`. The check and the mode change land on the same object, so there is no window in which a different directory is touched. A directory owned by another user is still refused, with a message that names it and its owner. How: nothing to run; start the desktop as usual. Limitations: the handle-based repair is Linux only; on macOS a directory without a read bit for its owner is still refused, and the refusal names the directory and its owner, suggesting `chmod 700 DIR` only when the directory is yours. A directory owned by another user is never repaired on any platform. A directory given with `--instance` is still refused when it is not private.
- **Starting a second app server no longer hides the apps of the running one.** When the socket directory had lost its permissions, a second `tuiui --apphost` could not see the running server, repaired the directory and took over its socket: `tuiui ps` then said no apps were running, although they were. It now looks again after the repair and leaves the running server alone. Nothing to set up; the fix is in the app server that starts second. Rollback: reinstall the previous version; nothing is stored.
- **On Linux, an attached client no longer exits on a reload when the file it was started from was replaced and it has to start the daemon itself.** It could not start a daemon from a path that no longer named its program; it now uses the program it is already running. This covers the case above where the new file does not run.
- **An update now also brings the installed service up to date.** Files written by an older `tuiui service install` stayed as they were, so your saved seats did not come back after a reboot until you ran the command again.
  - **How:** nothing to run. Update as usual (**Settings → Updates**, or `install.sh` and then `tuiui reload`). Each time the desktop of the default instance starts, it compares the installed files with what this version writes, and writes only on a difference. It creates the missing seats unit or LaunchAgent, and on Linux, where `~/.profile` has tuiui's block, replaces only that block. `tuiui service status` shows the result, and the log (`~/tuiui-debug.log`, lines starting `service:`) names each file written or left alone.
  - **Upgrade:** the program path and environment stored in your files are kept. A unit installed by 0.2.x still takes `USER`, `XDG_RUNTIME_DIR` and the like from systemd, as it did before. To store the values of your current shell instead, run `tuiui service install` (with systemd this also opens missing seats right away).
  - **Rollback:** older versions do not undo the change. Going back to 0.2.18 or newer needs nothing. 0.2.17 and older have no `tuiui start`, so before going back to one of those, either run `tuiui service uninstall` (on macOS and systemd this closes the desktop and its apps) and then install the service again with the old version, or remove the seats part by hand: `systemctl --user disable tuiui-seats.service`, delete `~/Library/LaunchAgents/co.uk.janlabs.tuiui-seats.plist`, or delete the tuiui block in `~/.profile`.
  - **Limitations:** nothing is started or restarted, so a new seats unit or LaunchAgent acts from your next boot or login. A file you edited or symlinked is left as it is (`tuiui service status` names it; `tuiui service install` replaces it), and so is a file written by an unreleased development build. A service that runs another copy of tuiui than the one starting is not touched. A disabled seats unit stays disabled. The files are checked when the desktop starts, not while it runs.
- **`tuiui reload` no longer reports a failure for a reload that worked.** With a desktop attached, it could say "the daemon did not exit for the reload within 5s" and exit 1, although the new daemon was already running.
  - **Why:** the attached desktop starts the next daemon within milliseconds, and the command waited to see the moment without one.
  - **What:** it now succeeds when a different process answers. It still exits 1 when the old daemon stays, or when no new one comes up.
  - **How:** nothing to set; this is in the `tuiui reload` command, and it also works when the running daemon is an older version.
  - **Rollback:** reinstall the previous version; nothing is stored.
  - **Limitations:** on a system that does not tell which process owns a socket (neither Linux, Android nor macOS), it works as before.
- **`tuiui view <name>` shows an app that is not drawing anything at the moment.** The screen could stay blank until the app drew again; `tuiui view <id>` was not affected.
  - **Why:** the app server sends the current picture once, and the viewer dropped it when it came while the name was still being looked up.
  - **What:** the viewer keeps what arrives during the lookup and shows it.
  - **How:** nothing to set; this is in the `tuiui view` command, so it also works with an app server that still runs an older version.
  - **Rollback:** reinstall the previous version; nothing is stored.

## [0.3.0] - 2026-12-21

Upgrade notes for this release:
- Update from **Settings → Updates** (or re-run `install.sh`), then `tuiui reload`. Your apps keep running.
- Several fixes below live in the **app server** (apphost, apphost protocol v10) and only take effect once it is restarted: run `tuiui kill`, then `tuiui` (or `tuiui start` for a headless seat). **This closes every running app**, so save your work first. `MIN_COMPAT` is unchanged, so nothing forces this restart: an older app server keeps working with the new UI, it just lacks those fixes. Entries that need it say so. Two of them are the `--answer` fixes: the respawn broadcast that ends a pending rule when its app is restarted, and the wide-char spacer columns that let a prompt's words match across a wide char. Until the app server is restarted, a rule pending across a `tuiui restart` can still fire into the new run, and a prompt with wide chars may not match.
- The desktop key-encoder fix lives in the **client** you attached with: after `tuiui reload`, detach (`Ctrl+Space` then `q`) and run `tuiui` again so the new binary is the one reading your keys.
- Roll back by reinstalling the previous release over the binary you run (`command -v tuiui`): download the 0.2.19 binary from its GitHub Release into that directory, or `cargo install --git https://github.com/jaylfc/tuiui --tag v0.2.19 --root ~/.local --force` for the default `~/.local/bin` (cargo appends `/bin` to `--root`; without it the build lands in `~/.cargo/bin`), then `tuiui reload`.
- Five steps in these notes are **stopgaps**: you have to do them by hand in this release, and each has a fix planned that does it for you (not in this release):
  - restarting the app server after the update (`tuiui kill`, then `tuiui`);
  - detaching and running `tuiui` again to get the new client;
  - running `tuiui service install` once more, if you installed the service with an older version;
  - running `loginctl enable-linger <user>` for a start at boot on systemd;
  - running `chmod 700 DIR` if tuiui refuses your own socket directory because it has no read permission.

### Breaking
- **Enter / `y` in the close-window dialog no longer kills the app; it detaches.** Before, the titlebar ✕ dialog's keyboard confirm closed the window and killed the app. Now the keyboard default is Detach: the window is minimized and the app keeps running. If you relied on ✕ then Enter to end an app, click **Kill** instead, or use the Activity Monitor (`Ctrl+Space` then `A`, select the app, `Enter`, confirm with `Enter`) or `tuiui kill-app <app>`. Why: a reflexive Enter used to destroy a running agent session with no way back.

- **`tuiui launch --name X` is refused while a running app has the launch name X** (exit 1, nothing is launched, the message names the app id). An empty or numeric `--name` is a usage error (exit 2), because a number is always read as an app id. Why: the name is now the app's permanent address (see Added), so two running apps must not share it. If a script relied on launching twice with one name, give each its own name, or leave `--name` out: the same command still launches as often as you like without it.
- **An app target matches launch names before current names.** `send`, `capture`, `text`, `wait`, `view`, `restart` and `kill-app` used to match only the window's current name. If one app's title equals another app's launch name, the target now means the app that was launched with it; and a prefix can now match more apps and be reported as ambiguous (exit 2). Use the full launch name or the id.

### Added
- **`tuiui launch --answer 'TEXT=KEYS'` answers a confirmation prompt with no one watching.** Why: an agent that stops on a yes/no prompt sits there until a person sees it, and a script could only guess from screen text. What: every `--answer` (repeatable) is a rule that fires when TEXT appears on one screen line of that app for at least 250 ms across two reads, then sends KEYS (sendkeys names: `Enter`, `Down Enter`, …) once; a rule ends when it fires, when its `--answer-timeout SECS` (default 60, 1..=600) passes, when the person types or clicks into that app, or when the app is restarted (`tuiui restart`), and a rule that ends without matching is listed in `tuiui ps --json` as `answers_unmatched` (the list survives a `tuiui reload`). A view scrolled back into history never matches, so an old prompt in the scrollback is not answered into the live program. The daemon steps the rules at most 300 ms apart while any rule is pending, so even a 1 s timeout can be met. Wide-char spacer columns are skipped when matching (apphost protocol v10), so a prompt whose answer words sit either side of a wide char still matches on one line; a real space is kept. So an unattended launch is answered without a client. How: `tuiui launch --name deploy --answer '❯ 1. Yes=Enter' ./deploy.sh`. Include the selection marker in TEXT (e.g. `❯ 1. Yes=Enter`): some prompts start on "No", and a bare Enter would answer no. A script's `tuiui send` goes straight to the app server and does not count as the person typing, so it never cancels a rule. Upgrade: `tuiui reload` is needed after updating, and running apps keep the rules they were launched with (a reload drops pending rules; the apps themselves stay up). Limitations: matching is per screen line, so a prompt whose answer words sit on different lines needs the line that holds both; two reads 250 ms apart can both land before the prompt's own redraw settles, which is why the marker belongs in TEXT. A restart does not fully isolate the runs yet: if the app is restarted in the moment between the rule's last check and its keys reaching the app server, the keys still reach the new run. Roll back by reinstalling the previous binary: the old daemon ignores the `answers` and `answer_timeout` fields it does not know, so a mixed pair keeps working; a launch with `--answer` on the old daemon just never fires.
- **Saved seats: `tuiui seat add|list|remove|start|stop`, started by `tuiui start`.** Why: after a reboot or an app server restart tuiui came back empty, and only an outside script could open the same apps again. What: a seat is a saved `tuiui launch`, with a name, a directory, a command and its arguments. `tuiui start` now opens every enabled seat that is not running, also when the daemon was already up, and running it again adds nothing. How: `tuiui seat add work --cwd ~/proj --max -- claude --continue`, then `tuiui start` (or `tuiui seat start work` right away). `tuiui seat stop work` ends the app and keeps it stopped until `tuiui seat start work`; `--all` in place of a name means every seat for `stop`, and every enabled seat for `start`. `tuiui seat remove work` forgets the seat and leaves its app running. `tuiui seat list [--json]` shows each seat and whether it runs. A seat also takes the `--answer 'TEXT=KEYS'` and `--answer-timeout SECS` of `tuiui launch` (see the entry above): `tuiui seat add bot --answer '❯ 1. Yes=Enter' -- claude`. The rule is saved and fires once at every start of the seat, also after a reboot with nobody there, so save one only for a prompt you always want answered; `tuiui seat list --json` shows it, and to change it remove the seat and add it again. Where: `~/.config/tuiui/seats.toml`, readable by you only; seats start `seat_stagger_secs` apart (in `config.toml`, default 20, 0 for no pause). Each seat belongs to the instance it was added in, so `tuiui --instance DIR start` never opens the seats of your normal desktop. Without `--instance` that is the directory tuiui picks from `XDG_RUNTIME_DIR` (or the temp directory): started from a script or service where that differs, tuiui does not open the seats a second time there, and says which directory they belong to; name that directory with `--instance` to start them. Credentials: a command with an argument such as `--api-key`, `--token` or `API_KEY=...` is refused (exit 2) and not saved, because the file is plain text; it is a check by name, so it cannot spot a secret under a harmless one. Exit codes: `tuiui start` exits 1 when a seat could not be started (the daemon and the other seats are up, stderr names the seat) and when `seats.toml` cannot be read; in that case nothing is started and the file is left as it is. Upgrade: run `tuiui reload` before saving a seat with `--answer`, because a daemon from before the update opens the seat and ignores the rule; otherwise there is nothing to do, and without saved seats `tuiui start` works as before. Roll back: reinstall the previous binary; it ignores `seats.toml`, so the seats are not started. Limitations: plain `tuiui` and `tuiui reload` do not start seats; `tuiui start` runs by itself only with `tuiui service install` (see the next entry); a seat is matched by its launch name, so any running app with that name counts as the seat.
- **`tuiui service install` brings your saved seats back after a reboot.** Why: the service started only the app server, so after a reboot tuiui was empty until someone ran `tuiui start`. What: it now also runs `tuiui start` once: on Linux / WSL with systemd through a second user unit, `tuiui-seats.service`; on macOS through a second LaunchAgent, `co.uk.janlabs.tuiui-seats`; without user systemd the `~/.profile` block runs `tuiui start` instead of only the app server. `tuiui service status` shows what is installed, what runs, and `starts at boot: yes / no / unknown` with the reason. How: save your seats (`tuiui seat add ...`), run `tuiui service install`, then follow what it prints: on systemd, a start at boot needs `loginctl enable-linger <user>`, which tuiui names but never runs; in a container without systemd, have the container's own startup run the `tuiui start` command it prints. Run it from a real login of that user: a shell from `su` or `sudo` often cannot reach the user's systemd and gets the `~/.profile` fallback, which it says; installing again from a real login removes that block. If a seat fails, the unit shows as failed and the daemon and other seats keep running. The service now also gets your shell's `USER`, `TMPDIR`, `XDG_RUNTIME_DIR` and `XDG_CONFIG_HOME`, so it finds the same seats, and a `PATH` with spaces (WSL) is no longer cut short. `service install` now exits 1 and names the failing `systemctl` or `launchctl` command instead of reporting success (the macOS part has not been tried on a Mac). Run it again after a `tuiui kill` to get the desktop and your seats back. Upgrade: run `tuiui service install` once more; until then only the app server starts by itself, and `service status` says so. With systemd your apps keep running; **on macOS this restarts the app server, which closes every running app and the open desktop**; run `tuiui` again afterwards. Roll back: run `tuiui service uninstall` **before** reinstalling the previous binary, which does not know the second unit (on macOS and systemd this closes running apps and the open desktop), then `tuiui service install` with the old one. Limitations: the start at boot has not been tested with a real reboot yet; macOS and the `~/.profile` fallback start at login, not at boot; with the service installed, a desktop you ended with `tuiui kill` comes back at the next boot or login (`tuiui seat stop` keeps a seat stopped); the service always means the default instance; the `TMPDIR` of the installing shell is kept in the service, so do not install from a shell whose `TMPDIR` is temporary.
- **The name you give with `tuiui launch --name` stays the app's address.** Why: `tuiui launch --name seat-a ...` answered to `seat-a` only until the app changed its title (Claude Code does on a clear); then `send`, `capture` and `kill-app` said `no app named seat-a`. What: every command that takes `<app>` now finds an app by its launch name whatever its title says, also after a reload, and no other app can take that name by setting its title. The current name still works. `tuiui ps --json` shows the address as `launch_name` (the same value as `group`). How: `tuiui launch --name seat-a claude`, then `tuiui send seat-a --enter "hi"` at any later time. Upgrade: nothing to restart; the next `tuiui` command uses the new binary, and apps that are already running keep the name they were launched with. Roll back by reinstalling the previous binary. Limitations: two launches with the same name at the same moment can both succeed, and then the name is ambiguous until you end one by id.
- **A saved seat that crashes comes back by itself.** Why: a seat whose program exited on a crash stayed gone until a person noticed, so an unattended seat (an agent, a long job) sat down for good after one bad exit. What: the daemon now watches every enabled seat and relaunches it when its program exits by itself with a non-zero code, through the same path as `seat start`. A clean exit (code 0) counts as deliberate and is not restarted. A restart is not immediate: the first comes after 5 s, doubling per consecutive restart up to 5 min; five exits within 30 min give up (`failed`) until a person starts the seat again, and ten minutes of running resets the count. A deliberate stop is never restarted: `tuiui kill-app`, the Kill button in the close-window dialog and in the Activity Monitor, and `tuiui seat stop` all set the seat to disabled before they kill it, so a stopped seat stays stopped. How: nothing to configure; save a seat as usual and it is watched. `tuiui seat list [--json]` shows the watch: `restarting` (with the seconds to the next restart), `failed` (with the exit count), and a WATCH column in the plain list. The watch state lives in a 0600 file in the instance's socket directory, so a reload keeps the count; `seat start <name>` clears `failed`. Where: `~/tuiui-debug.log` gets one line per exit, restart and give-up, with the seat name and the exit code, never the command's arguments. Upgrade: **the exit code is carried by the app server (apphost protocol v9), so a seat is only restarted once the app server has been restarted**; an older app server sends no code, so no seat is restarted until you run `tuiui kill` then `tuiui` (this closes every running app, so save your work first). `MIN_COMPAT` is unchanged, so nothing forces the restart: an older app server keeps working, it just does not enable seat restarts. The daemon itself gets the watch on `tuiui reload`. Roll back: reinstall the previous binary; it ignores the watch state file, so seats are not restarted. Limitations: only an exit with a known non-zero code is restarted (a signal death reads as non-zero, a deliberate stop or an app server that sends no code does not); the seat must still be enabled and belong to the instance being watched; a seat whose program exits cleanly is not restarted.
- **`tuiui --instance DIR <command>` works with one exact instance.** Why: the only way to keep a second tuiui apart was to change `XDG_RUNTIME_DIR`, and when that named a missing directory tuiui fell back to the temp dir, so a cleanup `tuiui kill` could stop a desktop with real work in it. What: every command (`start`, `launch`, `ps`, `send`, `capture`, `wait`, `view`, `reload`, `kill`, and plain `tuiui`) takes `--instance DIR` before the command name, uses that directory as given and looks nowhere else. If nothing runs there it says so; it never reaches another instance. The daemon and app server it starts stay in the same directory, also after a reload or an in-app update. How: `tuiui --instance /home/me/scratch/t1 start`, then `tuiui --instance /home/me/scratch/t1 ps`, and `tuiui --instance /home/me/scratch/t1 kill` to stop only that one. DIR must be an absolute path; it is created with mode 0700, and an existing directory that is not private is refused (exit 2) and left unchanged, as is a name that is not UTF-8. Upgrade: nothing to do, and without the flag nothing changes; it also reaches instances that are already running (`tuiui ps --json` shows each one's directory as `instance`). Limitations: settings in `~/.config/tuiui` are shared between instances; programs running inside such a desktop must pass the flag themselves; `tuiui service` only manages the default instance and refuses the flag.
- **Keyboard scrollback.** Why: reading an inline app's history (a shell, agy, a REPL) needed the mouse. How: with the app focused, `PgUp` / `PgDn` page back and forward; once scrolled back, `Home` / `End` jump to the oldest line / back to live, and any other key returns to the live screen. `Shift+PgUp` / `Shift+PgDn` always scroll. Full-screen apps on the alternate screen (vim, less, htop) still get the keys. Where: on by default; turn it off in **Settings → Windows → "PageUp/Down scroll history"** or with `page_keys_scroll = false` in `~/.config/tuiui/config.toml`. Upgrade: the scrolled-back screen only shows once the app server is restarted (see the upgrade notes); until then the keys move an offset you cannot see.
- **`tuiui wait <app> --for idle|blocked|working|exited|change [--after MS] [--timeout SECS] [--json]`**, and agent state in `tuiui ps --json`. Why: scripts driving a Claude Code seat had to guess from screen text whether it was done. What: each `ps --json` row gains `state` (`working`, `idle`, `blocked`, `exited`, or `unknown` for apps that are not Claude Code sessions), `state_since` (ms) and `waiting_for`, read from Claude's own session file, never from the screen. How: `tuiui send seat --enter "run the tests"` then `tuiui wait seat --for idle --after <ms>`, where `--after` ignores a state set before your send. Exit codes: 0 state reached, 4 the app exited first (unless you asked for `exited`), 3 timeout (default 600 s), 1 no such app or no app server, 2 usage error (unknown option, repeated `--for`). Limitation: only Claude Code sessions report a state; other apps stay `unknown`.
- **`tuiui view --read-only <app>`**. Why: watching an agent seat from a second terminal risked typing into it or resizing it. What: shows one app full-screen and forwards nothing back: no keys, paste, mouse, resize or control requests (only watching and reading text reach the app server). Your terminal's own drag-to-select still works. Leave with `Ctrl+Space` then `q`. Limitation: takes a numeric app id only (resolving a name needs a request the read-only sink blocks); get the id from `tuiui ps`.
- **Instance tags on server processes.** Why: cleanup scripts that matched tuiui processes by binary path could kill a real seat. What: every spawned daemon and app server carries `--instance <socket-dir>` on its command line, and `tuiui ps --json` reports the same dir as top-level `instance`. How: stop a scratch instance with `tuiui --instance <dir> kill`, then list any straggler by its literal directory and stop it by pid; see README, Scripting.

### Changed
- **The close-window dialog is fully keyboard-operable.** Why: the dialog's buttons could only be chosen with a mouse, and a keyboard user could not tell which button `Enter` would press. What: every dialog control now has a keyboard path and the focused button is visibly highlighted. How: with the dialog open, `Left` / `Right` / `Tab` / `Shift+Tab` move focus between **Detach** (the default), **Kill** and **Cancel**; `Enter` or `y` confirms the focused button, `Esc` or `n` cancels. An old daemon that does not send `confirm_close_nav` falls back to the previous behaviour (only `Enter`/`y` = Detach, `Esc`/`n` = Cancel). Where: clicking an app window's titlebar ✕. Upgrade: the dialog is part of the UI, so it takes effect on `tuiui reload`; no app server restart.
- **The close-window dialog offers Detach, Kill or Cancel.** Where: clicking an app window's titlebar ✕. How: Detach (the default: `Enter` or `y`, or click) minimizes the window and keeps the app running; Kill (click) closes the window and kills the app; Cancel (`Esc`, `n`, or click) does nothing. Built-in panels (Store, Settings, Files) still close at once. See Breaking above for the keyboard change. Upgrade: the dialog is part of the UI, so it takes effect on `tuiui reload`; no app server restart. From the keyboard, `Left` / `Right` / `Tab` / `Shift+Tab` move the focus and `Enter` activates the focused button, so Kill needs no mouse (see Added); scripts can use `tuiui kill-app <app>`.

### Fixed
- **Race-free socket dir and fail-closed peer credentials.** Why: `ensure_private_dir` checked the socket dir's type and owner through the path and then chmodded the path, so a symlink swapped in between could be followed or chmodded; and `SO_PEERCRED` accepted any credential length, so a truncated or future struct could pass as valid. What: `ensure_private_dir` now opens the dir with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` and verifies (fstat) and tightens (fchmod) through the open fd, so a symlink or regular file at the path is refused without ever being followed or chmodded; on Linux `SO_PEERCRED` must return exactly `size_of::<libc::ucred>()` bytes or the connection is refused (logged). How: nothing to configure; every accept loop already calls `same_user`, which now fails closed. If your own socket directory has no read permission for you, tuiui now refuses it; run `chmod 700 DIR` on it. Upgrade: `tuiui reload` gives the daemon the fix; a running app server keeps the old peer check until it is restarted with `tuiui kill`, then `tuiui`, which **closes every running app**, so save your work first. Roll back: reinstall the previous binary (see the upgrade notes); an app server started by this version keeps the new check until it is restarted the same way. Limitations: the length check is Linux/Android only (the other `peer_uid` path has no length to check).
- **An in-app update no longer looks finished when the reload failed.** Why: the updater window closed either way, so a desktop could keep running the old version without a word. What: if the new version installs but the reload fails, the window stays open with the error and a shell, and `~/tuiui-debug.log` gets `update: installed, but the reload FAILED`. Where: **Settings → Updates → Update & Reload**. How to recover: run `tuiui reload` (with `--instance DIR` for a desktop you named). Upgrade: nothing to do; it applies to updates started from this version on.
- **`tuiui send <app> --enter "text"` now submits text in apps that read a burst as a paste.** Why: `--enter` appended `\r` to the text and wrote both in one input request, so an app that treats a burst of raw input as a paste took the trailing `\r` as a pasted newline instead of Enter and left the prompt unsubmitted. What: with `--enter`, `send` writes the text first and the `\r` as its own second write 100 ms later; empty text still sends only `\r` with no pause, without `--enter` nothing changes, and `--json` `bytes` still reports the total including the `\r`. It also waits up to the 3 s CLI I/O timeout (was 300 ms) for an app's first frame to learn whether bracketed paste is enabled, so multi-line text on a slow host keeps its paste markers instead of being sent raw. How: run `tuiui send <app> --enter "text"` as before. Upgrade: nothing to restart; the next `tuiui send` uses the new binary. Limitation: an app that still groups input arriving 100 ms apart can need `tuiui send <app> --keys Enter` to submit.
- **Running apps stay reachable when the socket directory disappears.** Why: a logout can make systemd remove `/run/user/<uid>` while tuiui is still running. The daemon, the app server and every app kept going, but `tuiui`, `tuiui ps` and `tuiui kill` could no longer reach them, and the only way back was a restart that closed the apps. What: the daemon and the app server now check their sockets every 5 seconds and bind them again at the same path when they are gone, retrying for as long as the directory cannot be created. Apps and attached clients are not touched, and a socket that another running tuiui owns is left alone until that process ends. How: automatic, no setting or command; afterwards `tuiui` and `tuiui ps` work as before. To see it happen, look for `socket path gone, re-bound <path>` in `~/tuiui-debug.log` (launcher, tuiui, Logs). Upgrade: `tuiui reload` gives the daemon the fix; the app server gets it only once restarted, which closes running apps (see the upgrade notes). Roll back: see the upgrade notes. Limitations: commands can fail for about 5 seconds after the directory is back; while `/run/user/<uid>` itself is missing tuiui waits for the system to create it again, and a `tuiui` run in that gap does not find the running one. On a machine you log out of, `loginctl enable-linger $USER` stops the removal in the first place.
- **A vanished window can now be explained from the log.** Why: windows that disappeared left no trace of whether a click or the app exiting closed them. What: every window close writes one line to `~/tuiui-debug.log` with its cause, e.g. `close window WindowId(1) cause=confirm-click` (Kill clicked), `cause=panel`, or `cause=app-exited cmd=claude`. Detach is logged separately (`detach window ... (minimized, app kept)`) and is not a close. Read it in-app via launcher → tuiui → Logs (`c` copies it).
- **The mouse wheel scrolls an app's history again** (seen with agy in kitty). Why: the wheel moved the app's scrollback offset but the screen snapshot ignored it, so nothing changed on screen. Now inline apps with no mouse mode (agy, shells, REPLs) page back through their history. A full-screen app on the alternate screen that asked for no mouse reporting gets the wheel as Up/Down keys, even when its window is not focused. Upgrade: needs the app server restarted (it holds the apps); see the upgrade notes.
- **Keyboard scrollback no longer swallows Home/End in apps with little history.** Why: tuiui guessed how far an app was scrolled back, so in a fresh shell `PgUp` then `End` or `Home` was eaten instead of reaching the line editor. Now the app server reports the real scroll position (`HostEvt::Frame.scroll_offset`, apphost protocol v8, additive). Kitty images are hidden while you are scrolled back into history and return at the bottom. Upgrade: needs the app server restarted; an older one reads as "not scrolled", so Home/End simply reach the app. Limitation: the daemon decides from the most recent frame's offset, so a Home/End pressed in the same instant as a scroll can be judged on a one-frame-old position.
- **Home, End, PageUp, PageDown, Delete and Shift+Tab reach apps on the desktop.** Why: the desktop's key encoder dropped them (only `tuiui view` sent them). They now arrive as the usual xterm sequences, and `Shift+PgUp` / `Shift+PgDn` as `ESC [5;2~` / `ESC [6;2~`. From scripts, `tuiui send <app> --keys Home End PageUp PageDown` already sent these. Upgrade: the fix is in the client; detach and run `tuiui` again after updating.
- **A headless `tuiui reload` leaves a daemon running.** Why: with no client attached nothing respawned the daemon after it exited for the reload, so the next `tuiui launch` failed. Now `tuiui reload` respawns it itself (apps keep running) and prints `tuiui: reloaded`.
- **CLI robustness for scripts.** `tuiui version`, `--version` and `-V` reject unknown arguments with a usage line (exit 2). A closed pipe (`tuiui ps --json | head`) ends quietly instead of panicking. `tuiui start` serialises daemon spawns with a lock, so racing starts spawn one daemon (the loser prints `tuiui: already running`), and it names what failed (lock, spawn, daemon timeout) instead of one generic message; a slow app server only warns.
- **`Ctrl` or `Alt` with `PageUp` / `PageDown` reaches apps instead of being swallowed as scrollback.** Why: the desktop key encoder mapped Ctrl+PageUp and Alt+PageUp (and their Shift combinations) to plain `ESC [5~` / `ESC [6~`, so tuiui's keyboard-scrollback claimed them and editors such as vim or less never saw the key. Now any Ctrl or Alt modifier (alone or with Shift) is sent in xterm's modifier form (`ESC [5;5~`, `ESC [6;3~`, `ESC [5;6~`, ...), while plain and Shift-only page keys stay as they were. How: use `Ctrl+PageUp` / `Alt+PageUp` / `Ctrl+Shift+PageUp` as the app expects, e.g. to page a prompt or scroll a document; `Shift+PageUp` / `Shift+PageDown` still page tuiui's own scrollback. Where: key encoding in the client (`src/client.rs`); `scrollkeys.rs` still recognises only the plain and `;2` forms, so modified keys reach the app. Upgrade: client-side, so detach and run `tuiui` again after updating (no app server restart).
- **`tuiui kill`, `reload`, `launch`, `tile`, `theme` and `msg` exit quietly when their output pipe is closed.** Why: they panicked on a closed pipe (`tuiui kill | head -c0`), which put panic text on stderr, and `kill` could stop before it had shut down an app server whose daemon was already gone. Now they exit 0 without a message, as `ps` and `version` do, and `kill` always stops the app server first. Upgrade: nothing to restart; the next command uses the new binary.

### Docs
- README: Controls lists `Ctrl+Space` then `Q` (shut down), the `Ctrl+Alt` arrow shortcuts, the Activity Monitor keys and each shortcut's `tuiui msg` / CLI path; the CLI list gains `capture`, `send`, `restart` and `version`; the config example gains `page_keys_scroll`; "What works today" and the Roadmap gain the scripting CLI. docs/protocol.md: `tuiui ps --json` reports `instance`, the apphost protocol is v8, the input-encoding section lists the new key sequences and keyboard-scrollback interception, and the ClientMsg list is complete. The assistant's briefing (`agent/DESKTOP.md`) now covers `ps --json`, `capture`, `text`, `send`, `wait`, `restart` and `kill-app`.
- README: new "After a reboot" section: what survives a reboot (client detach, SSH drops, frontend reloads and updates keep apps alive; the apphost or host stopping does not), how `tuiui service install` starts tuiui and your saved seats at boot with `loginctl enable-linger $USER`, and that agent CLIs resume their own sessions (`claude --resume <id>`; `tuiui ps --json` shows each app's Claude session id in its `claude` field).

## [0.2.19] - 2026-12-16

Upgrade: update from **Settings → Updates**, then `tuiui reload`; apps keep running. The `tuiui send` fix is partly in the app server and is complete only after it is restarted (`tuiui kill`, then `tuiui`; this closes running apps). Roll back by putting the 0.2.18 binary where `command -v tuiui` points (its GitHub Release, or `cargo install --git https://github.com/jaylfc/tuiui --tag v0.2.18 --root ~/.local --force` for the default `~/.local/bin`), then `tuiui reload`.

### Added

- **Roomy headless seats: `headless_size`, `tuiui start --size`, `tuiui launch --max`.** Why: a daemon with no client attached used a 100x30 desktop, so agent seats got a cramped PTY. What: the headless desktop now defaults to 160x45; set it with `headless_size = "COLSxROWS"` in `~/.config/tuiui/config.toml` (cols 40-1000, rows 10-500; anything else logs and falls back to 160x45) or per start with `tuiui start --size 180x50` (beats the config; applies only to a fresh start). `tuiui launch --max <cmd>` opens the window maximized so its PTY fills the desktop. A client that attaches later resizes the desktop to its terminal, and maximized windows follow. Keyboard equivalent for an open window: `Ctrl+Space` then `m`.

### Fixed
- **A maximized window stays maximized across a reload.** Why: after `tuiui reload` or an update, a `tuiui launch --max` seat shrank back to a fixed rect. What: window metadata now records `maximized`, so the window is re-maximized after a frontend reload and keeps following the desktop size. No app server restart needed (the metadata is opaque to it).
- **`tuiui send` no longer loses multi-line text.** Why: the app server dropped a connection when a frame write to it failed, before reading input the CLI had already queued, so a `send` that watched the app for its paste mode and then exited could vanish. What: the server now keeps applying a closed peer's queued requests, and `send` waits for a round trip after its input. Upgrade: the server half needs the app server restarted (see above).
- **`tuiui launch --name X` returns only once X is the app's name.** Why: the window name reached the app server just after the spawn, so a script's next `tuiui send X` could fail with `no app named X`. Now the launch waits for the name before returning.

## [0.2.18] - 2026-12-16

### Fixed
- **A headless `tuiui launch` could start its app twice**: the wake poke the CLI sends to an unattached daemon carried the message too, and when one wake had already drained it the poke was served as a client and applied it again (5 launches gave 6 apps). The poke is now empty, and the daemon also applies queued control messages right after a client detaches.
- **Pasting multi-line text into an app no longer submits every line**: tuiui now enables bracketed paste on the terminal and forwards a paste as one write, wrapped in paste markers only for apps that enabled it (plain text otherwise). Pastes are ignored while a tuiui widget has focus. Apphost protocol v6 (additive).
- **Scripted CLI never hangs or dumps**: every `tuiui` subcommand now bounds its socket reads and writes (3s), fails with one clear stderr line and a non-zero exit when no daemon or apphost answers (`launch`, `tile`, `theme`, `msg`, `reload` used to exit 0), and never prints a raw `Error: Os {..}` dump. Bare `tuiui`, `open`, `attach` and `view` with stdin not a TTY exit 2 up front with `needs a terminal`, before spawning or connecting. `tuiui ps --json` rows gain `name` (the label scripts should target) and `cwd` (the app's spawn directory; apphost protocol v5, additive).
- **`tuiui attach` never fails on a missing terminfo:** when `TERM` (e.g. `xterm-kitty` from Kitty or `foot` from Foot inside a container) has no terminfo entry, tuiui falls back to `xterm-256color` for the client and any daemon it spawns (logged as `term: no terminfo for <term>, using xterm-256color`) and preserves the original `TERM` in `TUIUI_ORIG_TERM` so Kitty graphics keep working.

### Added
- **App targets by name**: `send`, `capture`, `text`, `restart`, `kill-app` and `view` take an app id or an app name (the `name` from `tuiui ps --json`), e.g. `tuiui send taosmd-dev --enter "hi"`. Numeric ids behave as before; otherwise an exact name wins, then a unique case-insensitive prefix. No match exits 1 (`no app named <x>`), an ambiguous target exits 2 and lists the ids.
- **`tuiui send <app> [--enter] [--keys] [--json] [--] <text...>`**: type into an app's PTY from scripts (`--enter` appends Enter, `--keys` reads tmux-style key names like `C-c Up Enter`; flags only before `--`). Multi-line or long text is sent as a bracketed paste only if the app enabled it, raw otherwise. No protocol change.
- **`tuiui restart <app> [--cwd DIR] [--json] [-- <cmd> [args...]]`**: replace the program running in an app's pane while keeping its window, id, label and dock entry (no `--` command reuses the previous launch; `--json` and `--cwd` go before `--`). The apphost starts the new child first and swaps it in only if that succeeds, so a bad command leaves the old app running. Apphost protocol v7 (additive, `MIN_COMPAT` unchanged).
- **`tuiui capture <app> [--lines N] [--json]`**: print the last N lines of an app's screen text (default: its current rows, trailing blank lines trimmed), like `tmux capture-pane -p`. No protocol change.
- **`tuiui launch --cwd DIR --name NAME --json`**: start an app in a chosen directory under a chosen window/dock name (`tuiui ps --json` reports it as `name`), and print the new app id (`launched app <id>`, or `{"app","pid","name"}` with `--json`). Flags go before the command; everything after it is passed through. `ClientMsg::Launch` gains an optional `cwd` (additive, old senders still parse). Headless launches now push window metadata to the apphost, so `name` is right with no client attached.
- **`tuiui start [--json]`**: start the daemon headless (no terminal, safe with stdin on /dev/null) and return once it answers, like `tmux new -d`. Idempotent: prints `tuiui: already running` if a daemon is up. Exits 1 if it is not ready within 5s. The daemon is now spawned in its own session (`setsid`).

- **`tuiui --version`, `tuiui -V`, `tuiui version`**: print `tuiui <CARGO_PKG_VERSION>`; `tuiui version --json` prints `{"version":"x.y.z","client_proto":N,"apphost_proto":N}`.

## [0.2.17] - 2026-12-10

### Added
- **Client handshake**: `ClientMsg::ClientCaps` gains `proto`, `client` and `touch`, and every daemon frame reports `Flags.proto`, so a native phone client can tell which daemon protocol it talks to.
- **Daemon remembers the attached client**: the terminal client now announces itself (`client=terminal`, current protocol), and the daemon keeps the attached client's name, protocol and touch support (name sanitised, at most 64 characters), logs one `client: <name> proto=<n> touch=<b> kitty=<b>` line, and forgets them on detach or takeover.
- **`tuiui open`**: start the daemon if needed, then attach, taking over from
  any client attached elsewhere (desk-to-phone hand-off).
  The terminal it took over from restores its screen and prints `tuiui moved
  to another terminal; run tuiui open to bring it back` (a new
  `Flags.detach_reason`, sent only on a takeover).
- **docs/protocol.md**: written spec of the client<->daemon wire protocol
  (sockets, framing, handshake, FrameMsg/Flags, the ClientMsg variants, takeover,
  version-skew rules, transport and authentication) for third-party clients such as PocketCommander,
  plus sections 9-12: resize (`ClientMsg::Resize`, the frame re-baseline, whose size wins),
  reconnect (full frame on re-attach, no resume token, apps keep running),
  input encoding (`Key` bytes, modifiers, paste, mouse, IME), and backpressure
  (blocking write, each frame a diff against the last one sent, client dropped on write error).

### Fixed
- **The Shell app opens your login shell** (read from passwd) when `$SHELL` is
  unset, instead of falling back to `sh` (dash on Debian: no history, no tab
  completion). Also applies to the launcher's Shell entry and the `terminal`
  open-with handler.

## [0.2.16] - 2026-12-07

### Fixed
- **macOS release binaries are back.** GitHub retired the pinned `macos-14`
  runner image, so the 0.2.15 release shipped Linux binaries only and the
  macOS updater fell back to a source build. Release builds now use
  `macos-latest`. No code changes from 0.2.15.

## [0.2.15] - 2026-12-07

### Added
- **Places hook (off by default)**: optional `places_command` and
  `remote_launch` config keys, plus `tuiui places [--json]` and
  `tuiui launch --place <id> <command>`, let an external tool list places and
  run apps in them. tuiui does no discovery, transport or auth itself.
- **Antigravity CLI (`agy`) in the catalog** (AI category), so the
  launcher lists it when installed. App detection and launching now also
  look in `~/.local/bin` when `$PATH` lacks it, where per-user installers
  (Antigravity, Claude Code, pipx) put their binaries; before this, tuiui
  started from a non-login shell or a container missed them.
- **Read an app's scrollback as plain text over the apphost socket** (apphost
  protocol v4): new `HostReq::ReadText` / `HostEvt::Text`, lines numbered from
  the oldest retained line, capped at 5000 per request, plus
  `tuiui text <id> [--from N] [--count N]`. Callers must check the roster
  `proto >= 4` first; an older apphost ignores the request.
- **The app server serves several clients at once** (apphost protocol v3).
  The desktop daemon stays connected to the apphost for its whole life, so
  before this every other connection — `tuiui ps`, `tuiui kill-app` — queued
  behind it and hung forever, attached client or not. Each frontend now gets
  its own thread and change state; bells and clipboard stores are tracked
  per connection so a second client can't steal the desktop's notifications.
  `ps`/`kill-app` also time out (3s) with an explanation instead of hanging
  against an older apphost. Additive wire change (`MIN_COMPAT` unchanged), but
  the running apphost must be restarted to get it — which closes its apps.
- **`tuiui ps --json`**: `{"proto":3,"apps":[…]}` with `id`, `pid`, `cmd`,
  `args`, `alive`, `age_secs`, `cols`, `rows`, `group` (dock group), `label`
  (window label), `app_title` (the app's raw terminal title),
  `user_renamed`, `on_desktop`, `minimized` and `claude` (the Claude Code
  session in that app's process tree). See `src/pslist.rs`.
- **`tuiui view <app-id>`** shows one hosted app full-screen in the current
  terminal (keyboard + mouse forwarded) without disturbing the desktop: its
  window isn't moved, closed or renamed and its PTY keeps the desktop's size
  (centred / cropped) unless `--resize` (only when no visible desktop window
  shows it) or `--force-resize`; the original size is restored on exit.
  Leave with `Ctrl+Space` then `q`, or it exits with the app.
- **`tuiui attach --takeover`** (`-d`) detaches an already-attached client and
  attaches here, like `tmux attach -d`. Plain `attach` (and bare `tuiui`)
  now says another client is attached and exits instead of hanging.
- **Claude Code windows are labelled by their session name.** The label
  follows Claude's terminal title (its session name, status glyph stripped)
  until you rename the window yourself; renaming a Claude Code window renames
  the Claude session too, by typing `/rename <name>` into it — but only once
  Claude is idle with an empty prompt (no draft, no dialog, no vim NORMAL
  mode) and nobody has typed for a moment; until then it waits. The rename
  shows in the conversation like a manual `/rename`. New `follow_app_titles`
  config key lets every app's label follow its terminal title (off by
  default).

### Security
- **Sockets refuse connections from any other uid**: the apphost, daemon and
  control sockets now check the peer's uid with the kernel (`SO_PEERCRED` /
  `getpeereid`) before reading or writing anything, on top of the 0600 socket
  and 0700 directory modes. A refused connection is dropped and logged.
- **One JSON line can no longer exhaust memory.** Every socket reader (the
  daemon's client and control sockets, the client's frame stream, the apphost
  protocol in both directions, `tuiui` attach-status) now reads with a length
  cap: 1 MiB per client message, 16 MiB per apphost request, 256 MiB for
  the events and frames we send ourselves (images). A peer that exceeds it has its own connection closed and
  the event logged; other connections keep running. No message format changed.

### Fixed
- **Socket directory is private and ours (security)**: `XDG_RUNTIME_DIR` is
  used only when it is a real directory we own, else tuiui falls back to the
  temp dir (a fresh `incus exec` container often names `/run/user/<uid>` that
  does not exist). The daemon and apphost now refuse to start when the socket
  directory is a symlink or belongs to another user, and only chmod it to 0700
  after those checks.
- **Socket directory when `$USER` is unset** (shells from `incus exec`,
  services): named `tuiui-<uid>` instead of the shared `tuiui-user`, so two
  accounts no longer collide. An existing `tuiui-user` owned by this uid is
  kept, so an upgrade still finds the running daemon and apphost.
- **The text cursor is visible in app windows again.** The terminal cursor is
  hidden and nothing painted the focused app's cursor cell, so typing showed no
  caret (#52). The focused window now draws its cursor as an inverse cell, and
  the remote app host client keeps the cursor from each frame.
- **Desktop and file-manager icons look intentional without Kitty graphics**
  (Termux / the Prism Android terminal, GNOME Terminal, Windows Terminal, …).
  The icon area used to show one small emoji floating above its label with
  empty rows in between; the client now reports its graphics support and,
  where images can't show, each icon is drawn as a rounded, tinted cell tile
  (role colour, glyph + type tag; pinned apps get their dock badge letter and
  colour) with the label right under it. Kitty-graphics terminals are
  unchanged.
- `tuiui launch/tile/theme/msg` while a client is attached no longer leaves a
  wake-up connection queued on the daemon socket, which used to be served as
  a client (re-applying the message) after the attached client detached.

## [0.2.14] — 2026-07-20

### Fixed
- **File-manager icons are now real desktop-style tiles.** 0.2.13's FM icons
  rendered as a squashed one-row smear: the Icon view's tiles were still the
  old 3-row (glyph + label) cells, so images were crushed into a single row.
  Tiles are now the desktop's proportions (icon area + centered label), role
  icons and thumbnails fill the tile without stretching, and render /
  hit-test / image placement all share the same geometry helpers so they
  can't drift. Glyph fallback matches the new layout.
- **The FM context menu is now a real right-click menu.** It used to open as
  a centered "Actions" dialog with one horizontal text line. It's now a
  compact vertical menu (Open / Rename / Copy / Cut / Delete / Get Info)
  anchored at the click (or the focused tile via keyboard), with clickable
  rows, hover/arrow-key highlight, click-outside-to-dismiss — and Esc now
  closes the menu instead of the whole Files window.

## [0.2.13] — 2026-07-20

### Added
- **File-manager icons now match the desktop.** The FM's Icon view renders
  the same role-icon image tiles as desktop icons (folders, text, code,
  archives, …) on Kitty-graphics terminals, instead of text glyphs; image
  files keep their real thumbnails. Glyph fallback elsewhere is unchanged.
- **Right-click in the file manager.** Right-clicking an entry raises the
  window, selects the entry, and opens the context menu (open / rename /
  delete / copy / …) — previously the menu was keyboard-only.
- **App variants in the catalog.** A catalog entry can declare launcher
  variants (extra entries emitted when the app is installed). First user:
  Claude Code ships a **⚠️ variant** running `--dangerously-skip-permissions`.
- **Launch-warning dialog.** Launcher entries can carry a `warn` message
  (the Claude ⚠️ variant does; your own `[[launcher]]` config entries can
  too): launching one opens a confirm dialog before anything spawns —
  Enter/`y` launches, Esc/`n` cancels.

### Fixed
- **The desktop now notices external changes to `~/Desktop`.** A folder or
  file created in a terminal or the file manager appears on the desktop
  within ~2 seconds (throttled mtime poll), instead of only after a reload.

## [0.2.12] — 2026-07-19

### Fixed
- **`tuiui launch <cli-tool>` no longer opens a window that instantly dies.**
  The v0.2.11 help-then-shell wrapper for catalog-tagged CLI tools only
  applied to the launcher menu / Spotlight / Store paths; the `tuiui launch`
  escape hatch (used by the AI assistant and scripts) still spawned the bare
  binary, which printed usage and exited. A bare `tuiui launch gum` now gets
  the same wrapper; passing args (`tuiui launch gum choose a b`) runs the
  command exactly as given.

## [0.2.11] — 2026-07-04

### Added
- **CLI tools get a proper launch path.** Some catalog apps are CLI tools, not
  persistent TUIs (himalaya, gum, freeze, khal, dust, …) — launching one used
  to open a window that printed an error or usage text and immediately died.
  A one-time audit flagged **52** such entries with a new `"cli": true` catalog
  field; they now show a **`CLI` tag** in the launcher (menu + Spotlight) and
  the Store, and launching one opens a shell that prints the tool's `--help`
  first, then drops to your interactive shell with the tool on `$PATH` — see
  the commands, then use them. `requires_cwd` still applies (the shell starts
  in the picked directory), and user config can set `cli = true` on custom
  entries too.

### Fixed
- **Activity monitor now shows the command/args of local app sessions.** An
  `Any`-downcast through `Box<dyn AppHost>` could never match the concrete
  host type, so the cmd column was always blank; it now uses the `AppHost`
  trait's own `launch_cmd`.

## [0.2.10] — 2026-07-04

### Fixed
- **Installing and self-updating no longer break when GitHub rate-limits the
  API.** `install.sh` resolved the latest release through the unauthenticated
  `api.github.com` REST endpoint, which is capped at 60 requests/hour per IP.
  Once that budget is spent GitHub answers **403**, and the script reported it
  as `no published release yet` before falling back to a slow `cargo install`
  source build — so `curl | sh` appeared to say the project had no releases,
  and the in-app **Update & Reload** silently dropped into a multi-minute build
  that looked hung (the long-standing "update from Settings gets stuck"
  report). Both now resolve the tag from the web redirect
  `github.com/OWNER/REPO/releases/latest` → `.../releases/tag/vX.Y.Z`, which
  isn't subject to the API rate limit, and only fall back to the REST API if
  that redirect can't be parsed. Settings' "check for updates" uses the same
  path, so a spent API budget no longer shows a false "Couldn't check
  (offline?)".

## [0.2.9] — 2026-06-13

### Changed
- **The debug log now survives a reload, and records the version + binary** of
  every daemon start. `dbg_init` previously *truncated* `~/tuiui-debug.log` on
  each daemon startup — so an in-app update that reloaded the daemon wiped its
  own trace, leaving the log useless for diagnosing update failures. It now
  appends a richer banner (`v<version>, git <sha>, exe <path>`) and the reload
  → respawn seam is logged on both sides (`daemon: reload — exiting…`,
  `client: daemon reload — …respawning`, `daemon: spawning <exe> --daemon`).
  An update attempt now leaves a complete, persistent trace: the install
  steps, the reload, and the **post-update version** in the next banner — so a
  "version never changed" failure is finally visible in one log.

## [0.2.8] — 2026-06-13

### Added
- **Switchable assistant agent**: Settings → Assistant now has an **Agent** row
  that flips the ✦ panel between the two supported CLIs — **opencode** (default)
  and **hermes**. The choice is stored in `assistant_command`, so an existing
  config that points at one of them is reflected in the switch (and a
  hand-edited `assistant_command` can still name any binary).

## [0.2.7] — 2026-06-13

### Fixed
- **In-app update could "succeed" without changing the running version**: the
  updater reloads by running a bare `tuiui reload`, but it runs in a
  non-interactive `sh -lc` whose PATH may not include the install dir
  (`~/.local/bin` is added by interactive shell config, not a login `sh`). When
  `tuiui` wasn't found, `install.sh` still wrote the new binary but the daemon
  never restarted onto it — so the version never moved and the update appeared
  to fail every time. The updater now reloads via the **absolute path** of the
  freshly-installed binary (`{install_dir}/tuiui reload`), removing the PATH
  dependency.

### Changed
- **The updater now logs to `~/tuiui-debug.log`**: the in-app update runs in a
  window whose output was otherwise lost. Update checks, the install request,
  and each install step (install.sh / cargo fallback / reload / failure) now
  leave breadcrumbs in the debug log, so a failed update is visible in the log
  users paste.

## [0.2.6] — 2026-06-13

### Added
- **Dock right-click context menu**: right-click a dock pill for Minimise /
  Maximise / Close / Reset size. Grouped pills target the group's focused
  window (else the first); Close routes through the usual confirm dialog;
  Reset re-centres the window at half the work area — the rescue hatch for a
  stranded or mis-sized window. Render and hit-testing share the same geometry
  fns, and the menu y-clamps so it stays on-screen (and clickable) on very
  short terminals. Ported from the `dev` branch (#11, hardened in #20).

### Changed
- **Activity-monitor / apphost follow-ups**: `tuiui ps` and `tuiui kill-app`
  now drain the on-connect roster (and any queued events) before matching the
  `AppList` reply, via a shared `fetch_app_list()` helper; `kill-app all` is
  safe-by-default (only reaps already-dead apps — live apps need an explicit
  id). The apphost protocol gains an optional `pid` field on
  `HostEvt::Spawned` (PROTO_VERSION → 2, additive, `MIN_COMPAT` unchanged) so
  the daemon's `RemoteAppHost` can fill the activity panel's `pid` column, and
  it now stashes each spawn's command + args so the panel shows real data in
  normal daemon mode. Re-landed from the stale `#16` branch onto current
  `main` (keeping main's newer visibility-gated `refresh_activity`).

## [0.2.5] — 2026-06-13

### Fixed
- **Update loop on the `main` channel**: the v0.2.4 release binaries were built
  from the pre-bump commit and reported their version as `0.2.3`, so the in-app
  updater saw a perpetual "update available" (`0.2.3 → 0.2.4`) that installing
  could never settle. Re-released as 0.2.5 (identical code) built from the
  correct commit. The release workflow now fails if the release tag and the
  `Cargo.toml` version disagree, so a version-skewed release can't ship again.

### Changed
- **Releases cut themselves on a version bump**: merging a `Cargo.toml` version
  change to `main` now auto-tags and publishes the release (no tag push
  required), alongside the existing tag-push and manual `workflow_dispatch`
  paths.

## [0.2.4] — 2026-06-13

### Fixed
Robustness fixes from a code review of the networked seams — these had landed
on the `dev` branch but never reached `main`, so they were absent from the
0.2.x releases. Ported to `main`:
- **Log-copy could crash the daemon**: copying a large (>200 KB) log whose
  non-ASCII bytes straddled the tail cut sliced a string mid-UTF-8 and panicked.
  The cut now advances to a char boundary first.
- **Apphost reader resilience**: a single corrupted/blank protocol line used to
  tear down the whole apphost connection (dropping every window's frame stream);
  `recv` now logs-and-skips a bad line while still propagating genuine IO errors.
- **Updater branch validation**: a hand-edited/typo'd `update_branch` flowed
  into a shell command and a URL; it's now sanitized to a git-safe charset and
  falls back to `main`.
- **Control-socket lock resilience**: `apply_ctl` no longer holds the queue lock
  across `core.apply` (which could block the control thread), and both lock
  sites recover a poisoned lock so one panic can't wedge `tuiui launch/tile/
  theme/msg`.
- **Remote file-manager freeze bounded**: tightened SSH `ConnectTimeout` (4→3s)
  and the frequent navigation ops (list/home → 5s) so an unreachable saved
  system is a brief hitch, not a multi-second freeze.

## [0.2.3] — 2026-06-13

### Fixed
- **In-app update could land in a shadowed binary**: when the fast path
  (`install.sh`) failed — e.g. a brief network blip or racing a release's
  asset upload — the updater fell back to `cargo install --git`, which writes to
  cargo's default `~/.cargo/bin`. If that differs from the dir of the running
  binary (e.g. a release install in `~/.local/bin`), the rebuilt binary landed
  in a `$PATH`-shadowed location and the update silently appeared to do nothing.
  The cargo fallback now targets the running binary's own `bin/` dir via
  `--root`, so both update paths replace the binary the user actually runs.

## [0.2.2] — 2026-06-13

### Changed
- **Assistant standardised on opencode**: the ✦ assistant now runs a single
  agent CLI — **opencode** (model-agnostic, MCP-extensible) — instead of a
  six-framework menu. The per-framework machinery is gone (Claude Code / Kilo /
  Hermes / OpenClaw / smallcode plumbing, the `CLAUDE.md` / `HERMES.md` /
  `knowledge/*.md` stamping, the smallcode `.env` and OpenClaw workspace pointer,
  and the Settings framework picker); the briefing is stamped once as `AGENTS.md`.
  `assistant_command` in config.toml still overrides the binary, and broader
  OS/computer-use control is added via MCP servers in opencode's own config.
  Migration: if you had `assistant_command` pinned to `hermes` or `openclaw`,
  add their TUI launch arg to `assistant_args` (`["--tui"]` / `["tui"]`) — the
  per-framework default arguments are no longer applied.

### Added
- **Revoke SSH key when forgetting a system**: the ✕ in the Systems menu now
  opens a confirm with an opt-in *"Also revoke this PC's key on &lt;host&gt;"*
  toggle. When checked, removing the system also strips this machine's public
  key from that remote's `~/.ssh/authorized_keys` (the inverse of the key copy
  that adding it performed). Exact full-line match only (never touches other
  keys), across all your local identities; it rewrites the file in place inside
  `~/.ssh` (preserving its `0600` perms and SELinux context) and keeps a
  `.tuiui.bak`. Best-effort on a background thread — an offline host never blocks
  the removal or the UI, the local forget always succeeds, and any remote-side
  failure is logged rather than silently assumed done.

### Fixed
- **Activity Monitor refresh while hidden**: the per-frame app snapshot was
  still running when the Activity panel was open but **minimized** (or hidden in
  simple mode), so the window-drag stutter could persist in those states. The
  refresh now also requires the panel to be visible.
- **Update check no longer offers downgrades**: the main-channel version
  comparison was a plain string compare, so a local build *newer* than the
  latest release (mid-release-cut, or a dev/source build) showed a bogus
  "update available → older version". It now compares release version numbers
  (`major.minor.patch`) and only offers a strictly-newer release; an
  unparseable release tag reports "couldn't check" instead of guessing.

## [0.2.1] — 2026-06-13

### Added
- **Activity Monitor** (Ctrl+Space → A, or `@activity` in the launcher): a
  live, auto-refreshing table of every app the apphost is hosting (id, pid,
  command, age, dimensions, state) with kill-app controls and an Enter/y vs
  Esc/n confirm for live apps. Also `tuiui ps` and `tuiui kill-app <id|all>`
  CLI subcommands that work from any terminal or SSH session.

### Fixed
- **Window dragging stutter**: moving (or resizing) a floating window felt
  sticky and jerky once a few apps were open. The activity monitor's row
  refresh was running every frame even while its panel was closed, and each
  pass cloned every hosted app's full terminal grid just to read its size —
  stalling the render loop mid-drag. The refresh now does nothing unless the
  Activity Monitor window is actually open.
- **Update loop on the main channel**: "Check for updates" compared the
  installed build against the tip of the `main` branch, but the main channel
  installs the latest prebuilt *release*. Any commit landed on `main` after the
  last release showed a permanent "update available" that re-installing the
  same release could never clear. The check now compares the installed version
  against the latest release tag — matching what `install.sh` installs — and
  reports it as versions (`v0.2.0 → v0.2.1`) instead of commit hashes. The dev
  channel still tracks the branch tip and shows short commit hashes.

## [0.2.0] — 2026-06-10

The "desktop, networked" release: switch between machines, an AI copilot, and
a lot of polish.

### Added
- **Systems switcher** (power menu → Systems): saved machines with live ●/○
  reachability dots; **Add Remote** transfers an SSH key, installs tuiui + gpm
  + your terminal's terminfo on the remote, syncs your systems list, and
  connects; per-system themes; drop back to the local desktop when the remote
  session ends.
- **AI assistant** (✦ menubar button): a persistent chat panel — or a floating
  window (**Settings → Assistant**) — running any of six agent frameworks
  (Claude Code, opencode, smallcode, Kilo, Hermes, OpenClaw). Instructions live
  in the repo `agent/` pack, stamped into the agent's forced working directory
  in every convention the CLIs read. The agent can drive the desktop
  (`tuiui launch/tile/theme/msg`), read the logs, fix tuiui and open PRs, and
  operate across your saved machines over ssh/scp.
- **Menubar clock + calendar**: date+time, click for a month calendar with
  month navigation and `khal` events.
- **Notifications**: a background app's bell rings a dock attention dot + a 🔔
  tray popover (click to focus); apps' OSC-52 copies are forwarded to the host
  clipboard.
- **Remote files**: browse saved systems over ssh in the file manager; copy
  between machines with Ctrl+C/Ctrl+V (background `scp`, `-3` for remote↔remote).
- **Logs viewer** (launcher → tuiui → Logs): tails `~/tuiui-debug.log`; `c`
  copies it to the host clipboard via OSC 52.
- **Scrollback in app windows**: the mouse wheel scrolls a PTY window's history;
  any keystroke snaps back to the live bottom.
- **Battery** tray segment (Linux sysfs / macOS `pmset`).
- **Control CLI**: `tuiui launch`, `tile`, `theme`, `msg` drive a running
  desktop from any shell (also the assistant's control surface).
- **Updates channel switcher** (Settings → Updates): track `main` (fast
  prebuilt releases) or a `dev` branch (built from source).
- **Update safety net**: updates never kill running apps today (the app server
  is a separate process the reload doesn't touch, and the wire protocol is
  skew-tolerant by construction) — but if a future update ever *must* break
  that protocol, a safety dialog now appears after the reload: it warns that
  restarting the app server will close the user's N apps, and offers
  **Keep apps** (save your work first; restart later from a row in
  Settings → Updates) or **Restart app server**. Armed by bumping
  `MIN_COMPAT` in `apphost/proto.rs`; dormant otherwise.

### Changed
- The in-app updater now installs the **prebuilt latest release** by default
  (a download, not a source compile), falling back to `cargo install`; it
  reopens Settings on the Updates screen after the reload instead of vanishing.
- Add Remote / reconnect copies the local terminal's terminfo to the remote and
  always falls back to `xterm-256color`, fixing "cannot find terminfo entry for
  'xterm-ghostty'" (and the same for Kitty and other modern terminals).
- Dependencies refreshed to current: crossterm 0.29, portable-pty 0.9,
  sysinfo 0.39, toml 1.1, infer 0.19. Minimum supported Rust is now **1.95**
  (declared via `rust-version` in Cargo.toml).

### Fixed
- Settings' "Check for updates" / "Update & Reload" now respond to **mouse**
  clicks, not only the keyboard.
- The updater window auto-closes after a successful reload.
- Clippy is clean across all targets.

## [0.1.0]

Initial development series: floating windows, persistent daemon/thin client,
app store, settings, theming, menubar tray, grid tiling, native image layer,
file manager, desktop icons, cascading launcher, apphost/frontend split with
live reloads, mouse passthrough, simple view mode, dock grouping, bare-console
(gpm) mouse, apphost service, terminal office suite.
