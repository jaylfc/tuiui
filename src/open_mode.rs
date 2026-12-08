//! Parsing of attach-style command modes (`tuiui`, `tuiui open`, `tuiui
//! attach [--takeover|-d]`).
//!
//! Returns `(spawn_if_missing, takeover)` when the args form a known
//! attach-style invocation, `None` otherwise. Pure: no sockets, no daemon.

/// Parse the mode for an attach-style invocation.
///
/// - `tuiui` (no args)        → `(true, false)`   spawn if missing, no takeover
/// - `tuiui open`             → `(true, true)`    spawn if missing, take over
/// - `tuiui attach`           → `(false, false)`  no spawn, no takeover
/// - `tuiui attach --takeover`/`-d` → `(false, true)` no spawn, take over
pub fn parse_mode(args: &[String]) -> Option<(bool, bool)> {
    if args.is_empty() {
        return Some((true, false));
    }
    match args[0].as_str() {
        "open" if args.len() == 1 => Some((true, true)),
        "attach" => match args.len() {
            1 => Some((false, false)),
            2 if args[1] == "--takeover" || args[1] == "-d" => Some((false, true)),
            _ => None,
        },
        _ => None,
    }
}
