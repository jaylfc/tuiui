//! Byte encoding for `tuiui send`: plain text, bracketed paste, and key names.
//! Pure (no sockets, no terminal) so it can be unit-tested without an apphost.

/// How to encode the `send` text argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeysMode {
    /// The whole text is sent as UTF-8, wrapped in bracketed paste when it
    /// contains a newline or is longer than 256 bytes.
    Plain,
    /// Each whitespace-separated word is a key name (Enter, C-c, M-x, …).
    Keys,
}

/// Encode `text` (already joined with spaces by the CLI) into wire bytes.
///
/// Returns an error (without producing bytes) for an unknown key name in
/// [`KeysMode::Keys`]. `enter` appends `\r` after the encoded text.
pub fn encode(text: &str, keys_mode: KeysMode, enter: bool) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::new();
    match keys_mode {
        KeysMode::Plain => {
            let bytes = text.as_bytes();
            let bracketed = text.contains('\n') || bytes.len() > 256;
            if bracketed {
                out.extend_from_slice(b"\x1b[200~");
                out.extend_from_slice(bytes);
                out.extend_from_slice(b"\x1b[201~");
            } else {
                out.extend_from_slice(bytes);
            }
        }
        KeysMode::Keys => {
            for word in text.split_whitespace() {
                out.extend(encode_key(word)?);
            }
        }
    }
    if enter {
        out.push(b'\r');
    }
    Ok(out)
}

fn encode_key(word: &str) -> Result<Vec<u8>, String> {
    match word {
        "Enter" => Ok(vec![b'\r']),
        "Tab" => Ok(vec![b'\t']),
        "Esc" => Ok(vec![0x1b]),
        "Space" => Ok(vec![b' ']),
        "BSpace" => Ok(vec![0x7f]),
        "Up" => Ok(vec![0x1b, b'[', b'A']),
        "Down" => Ok(vec![0x1b, b'[', b'B']),
        "Right" => Ok(vec![0x1b, b'[', b'C']),
        "Left" => Ok(vec![0x1b, b'[', b'D']),
        "Home" => Ok(vec![0x1b, b'[', b'H']),
        "End" => Ok(vec![0x1b, b'[', b'F']),
        "PageUp" => Ok(vec![0x1b, b'[', b'5', b'~']),
        "PageDown" => Ok(vec![0x1b, b'[', b'6', b'~']),
        rest => {
            if let Some(letter) = rest.strip_prefix("C-") {
                control_byte(letter)
            } else if let Some(ch) = rest.strip_prefix("M-") {
                meta_char(ch)
            } else {
                Err(format!("unknown key: {word}"))
            }
        }
    }
}

/// `C-<letter>` -> the control byte, e.g. `C-c` = 0x03. Letters only.
fn control_byte(letter: &str) -> Result<Vec<u8>, String> {
    let mut chars = letter.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphabetic() => Ok(vec![(c.to_ascii_uppercase() as u8) - 0x40]),
        _ => Err(format!("unknown key: C-{letter}")),
    }
}

/// `M-<char>` -> ESC prefix plus the char's UTF-8 bytes, e.g. `M-x` = ESC x.
fn meta_char(ch: &str) -> Result<Vec<u8>, String> {
    let mut chars = ch.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => {
            let mut out = Vec::new();
            out.push(0x1b);
            out.extend_from_slice(c.to_string().as_bytes());
            Ok(out)
        }
        _ => Err(format!("unknown key: M-{ch}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_sent_verbatim() {
        let bytes = encode("hello world", KeysMode::Plain, false).unwrap();
        assert_eq!(bytes, b"hello world");
    }

    #[test]
    fn enter_appends_cr() {
        let bytes = encode("hello", KeysMode::Plain, true).unwrap();
        assert_eq!(bytes, b"hello\r");
    }

    #[test]
    fn multi_line_text_is_bracketed_paste() {
        let bytes = encode("line1\nline2", KeysMode::Plain, false).unwrap();
        assert_eq!(bytes, b"\x1b[200~line1\nline2\x1b[201~");
    }

    #[test]
    fn long_text_is_bracketed_paste() {
        let long = "a".repeat(300);
        let bytes = encode(&long, KeysMode::Plain, false).unwrap();
        assert_eq!(bytes, format!("\x1b[200~{long}\x1b[201~").into_bytes());
    }

    #[test]
    fn text_at_exactly_256_bytes_is_plain() {
        let exactly = "a".repeat(256);
        let bytes = encode(&exactly, KeysMode::Plain, false).unwrap();
        assert_eq!(bytes, exactly.as_bytes());
    }

    #[test]
    fn c_letter_is_a_control_byte() {
        let bytes = encode("C-c", KeysMode::Keys, false).unwrap();
        assert_eq!(bytes, vec![0x03]);
        let bytes = encode("C-d", KeysMode::Keys, false).unwrap();
        assert_eq!(bytes, vec![0x04]);
    }

    #[test]
    fn m_char_is_esc_prefix() {
        let bytes = encode("M-x", KeysMode::Keys, false).unwrap();
        assert_eq!(bytes, vec![0x1b, b'x']);
    }

    #[test]
    fn named_keys_encode() {
        assert_eq!(encode("Enter", KeysMode::Keys, false).unwrap(), b"\r");
        assert_eq!(encode("Tab", KeysMode::Keys, false).unwrap(), b"\t");
        assert_eq!(encode("Esc", KeysMode::Keys, false).unwrap(), vec![0x1b]);
        assert_eq!(encode("Space", KeysMode::Keys, false).unwrap(), b" ");
        assert_eq!(encode("BSpace", KeysMode::Keys, false).unwrap(), vec![0x7f]);
        assert_eq!(encode("Up", KeysMode::Keys, false).unwrap(), b"\x1b[A");
        assert_eq!(encode("Down", KeysMode::Keys, false).unwrap(), b"\x1b[B");
        assert_eq!(encode("Right", KeysMode::Keys, false).unwrap(), b"\x1b[C");
        assert_eq!(encode("Left", KeysMode::Keys, false).unwrap(), b"\x1b[D");
        assert_eq!(encode("Home", KeysMode::Keys, false).unwrap(), b"\x1b[H");
        assert_eq!(encode("End", KeysMode::Keys, false).unwrap(), b"\x1b[F");
        assert_eq!(encode("PageUp", KeysMode::Keys, false).unwrap(), b"\x1b[5~");
        assert_eq!(encode("PageDown", KeysMode::Keys, false).unwrap(), b"\x1b[6~");
    }

    #[test]
    fn keys_are_split_on_whitespace() {
        let bytes = encode("Enter Tab", KeysMode::Keys, false).unwrap();
        assert_eq!(bytes, b"\r\t");
    }

    #[test]
    fn enter_with_keys_appends_cr() {
        let bytes = encode("Enter", KeysMode::Keys, true).unwrap();
        assert_eq!(bytes, b"\r\r");
    }

    #[test]
    fn unknown_key_errors_without_bytes() {
        match encode("NotAKey", KeysMode::Keys, false) {
            Err(e) => assert!(e.contains("NotAKey")),
            Ok(bytes) => panic!("expected an error, got {bytes:?}"),
        }
    }

    #[test]
    fn unknown_control_errors() {
        assert!(encode("C-9", KeysMode::Keys, false).is_err());
        assert!(encode("C-", KeysMode::Keys, false).is_err());
    }

    #[test]
    fn unknown_meta_errors() {
        assert!(encode("M-", KeysMode::Keys, false).is_err());
    }
}
