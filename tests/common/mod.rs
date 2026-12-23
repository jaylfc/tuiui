//! Shared by the tests that end apps or app servers.
#![allow(dead_code)]

use std::process::Output;

/// What a command that ends apps exits with when nobody confirmed it.
pub const EXIT_ASK: i32 = 6;

/// The code in a refusal (its text, or its JSON).
pub fn code(o: &Output) -> Option<String> {
    let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let code: String = text.rsplit_once(" --confirm ")?.1.chars().take_while(char::is_ascii_hexdigit).collect();
    (code.len() == 8).then_some(code)
}

/// `args` with `--confirm code` right behind the command it belongs to.
pub fn confirmed(args: &[&str], code: &str) -> Vec<String> {
    let at = args.iter().position(|a| ["kill", "kill-app", "restart", "stop", "install", "uninstall"].contains(a));
    let at = at.expect("a command that stops apps") + 1;
    let mut all: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    all.splice(at..at, ["--confirm".to_string(), code.to_string()]);
    all
}

/// Run `args`, and once more with the code when it asks. The list may change
/// between the two, during a start for example, so that it asks again.
pub fn stop(args: &[&str], run: impl Fn(&[&str]) -> Output) -> Output {
    let mut o = run(args);
    for _ in 0..20 {
        if o.status.code() != Some(EXIT_ASK) {
            break;
        }
        let code = code(&o).unwrap_or_else(|| panic!("a refusal without a code: {o:?}"));
        let all = confirmed(args, &code);
        o = run(&all.iter().map(String::as_str).collect::<Vec<_>>());
    }
    o
}
