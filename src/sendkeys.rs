//! Byte encoding for `tuiui send`: plain text, bracketed paste and tmux-style
//! key names. Pure (no sockets, no terminal) so it can be tested without an
//! apphost.

use crate::paste::{paste_bytes, MAX_PASTE_BYTES};

/// Text longer than this many payload bytes (the text itself, not counting
/// paste markers) is a candidate for bracketed paste, like any multi-line text.
pub const LONG_TEXT_BYTES: usize = 256;

/// Whether `text` is worth framing as a bracketed paste: it spans lines or its
/// payload exceeds [`LONG_TEXT_BYTES`]. Whether it is ACTUALLY framed also
/// depends on the app having enabled DECSET 2004 (see [`encode_text`]).
pub fn wants_paste(text: &str) -> bool {
    text.contains('\n') || text.len() > LONG_TEXT_BYTES
}

/// Encode literal text. With `bracketed` (the app enabled DECSET 2004) the
/// text goes out as one bracketed paste; otherwise it is sent raw. Text over
/// `MAX_PASTE_BYTES` is an error rather than a silent cut.
pub fn encode_text(text: &str, bracketed: bool) -> Result<Vec<u8>, String> {
    if text.len() > MAX_PASTE_BYTES {
        return Err(format!("text is {} bytes; the limit is {MAX_PASTE_BYTES}", text.len()));
    }
    Ok(if bracketed { paste_bytes(text) } else { text.as_bytes().to_vec() })
}

/// Encode whitespace-separated key names (`Enter`, `C-c`, `M-x`, `Up`, ...).
/// An unknown name is an error and produces no bytes at all.
/// Like `encode_text`, input or output over `MAX_PASTE_BYTES` is an error.
pub fn encode_keys(text: &str) -> Result<Vec<u8>, String> {
    if text.len() > MAX_PASTE_BYTES {
        return Err(format!("key list is {} bytes; the limit is {MAX_PASTE_BYTES}", text.len()));
    }
    let mut out = Vec::new();
    for word in text.split_whitespace() {
        out.extend(encode_key(word)?);
        if out.len() > MAX_PASTE_BYTES {
            return Err(format!("keys encode to over {MAX_PASTE_BYTES} bytes"));
        }
    }
    Ok(out)
}

fn encode_key(word: &str) -> Result<Vec<u8>, String> {
    Ok(match word {
        "Enter" => vec![b'\r'],
        "Tab" => vec![b'\t'],
        "Esc" | "Escape" => vec![0x1b],
        "Space" => vec![b' '],
        "BSpace" => vec![0x7f],
        "Up" => b"\x1b[A".to_vec(),
        "Down" => b"\x1b[B".to_vec(),
        "Right" => b"\x1b[C".to_vec(),
        "Left" => b"\x1b[D".to_vec(),
        "Home" => b"\x1b[H".to_vec(),
        "End" => b"\x1b[F".to_vec(),
        "PageUp" => b"\x1b[5~".to_vec(),
        "PageDown" => b"\x1b[6~".to_vec(),
        rest => match (rest.strip_prefix("C-"), rest.strip_prefix("M-")) {
            (Some(l), _) => control_byte(l)?,
            (_, Some(c)) => meta_char(c)?,
            _ => return Err(format!("unknown key: {word}")),
        },
    })
}

/// `C-<letter>` -> the control byte, e.g. `C-c` = 0x03. Letters only.
fn control_byte(letter: &str) -> Result<Vec<u8>, String> {
    let mut chars = letter.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphabetic() => Ok(vec![c.to_ascii_uppercase() as u8 - 0x40]),
        _ => Err(format!("unknown key: C-{letter}")),
    }
}

/// `M-<char>` -> ESC then the char, e.g. `M-x` = ESC x.
fn meta_char(ch: &str) -> Result<Vec<u8>, String> {
    let mut chars = ch.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => {
            let mut out = vec![0x1b];
            out.extend_from_slice(c.to_string().as_bytes());
            Ok(out)
        }
        _ => Err(format!("unknown key: M-{ch}")),
    }
}
