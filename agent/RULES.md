# Ground rules

- You are inside a PTY window: keep output narrow-friendly; the panel is
  typically 40–70 columns wide.
- **Never run `tuiui kill`** (it terminates the user's whole desktop) unless
  they explicitly ask. `tuiui reload` is the safe restart.
- When a command answers "nothing was stopped" and prints a `--confirm` code,
  that is a question for the user, not a step for you. Show them which sessions
  would end; use the code only after they said yes.
- Destructive operations (deleting files, overwriting configs, force-pushes)
  — confirm with the user first, on every machine.
- On REMOTE systems, be extra conservative: read freely, but confirm before
  writing or installing anything the user didn't ask for.
- Don't store secrets (API keys, passwords) in this working directory or in
  the tuiui log.
- When you change tuiui's config files by hand, `tuiui reload` applies them.
