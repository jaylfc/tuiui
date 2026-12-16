use tuiui::sendkeys::{encode_keys, encode_text, wants_paste};

#[test]
fn plain_text_is_verbatim_when_not_bracketed() {
    assert_eq!(encode_text("hello world", false).unwrap(), b"hello world");
    assert_eq!(encode_text("a\nb", false).unwrap(), b"a\nb");
}

#[test]
fn bracketed_text_is_wrapped_in_paste_markers() {
    assert_eq!(encode_text("a\nb", true).unwrap(), b"\x1b[200~a\nb\x1b[201~");
}

#[test]
fn wants_paste_for_multiline_or_over_256_bytes() {
    assert!(!wants_paste("hello"));
    assert!(wants_paste("a\nb"));
    assert!(!wants_paste(&"a".repeat(256)), "exactly 256 payload bytes is not long");
    assert!(wants_paste(&"a".repeat(257)));
}

#[test]
fn oversized_text_is_an_error_not_a_silent_cut() {
    assert!(encode_text(&"a".repeat(tuiui::paste::MAX_PASTE_BYTES + 1), false).is_err());
}

#[test]
fn c_letter_is_a_control_byte() {
    assert_eq!(encode_keys("C-c").unwrap(), vec![0x03]);
    assert_eq!(encode_keys("C-d").unwrap(), vec![0x04]);
    assert_eq!(encode_keys("C-A").unwrap(), vec![0x01]);
}

#[test]
fn m_char_is_esc_prefix() {
    assert_eq!(encode_keys("M-x").unwrap(), vec![0x1b, b'x']);
}

#[test]
fn named_keys_encode() {
    assert_eq!(encode_keys("Enter").unwrap(), b"\r");
    assert_eq!(encode_keys("Tab").unwrap(), b"\t");
    assert_eq!(encode_keys("Escape").unwrap(), vec![0x1b]);
    assert_eq!(encode_keys("Esc").unwrap(), vec![0x1b]);
    assert_eq!(encode_keys("Space").unwrap(), b" ");
    assert_eq!(encode_keys("BSpace").unwrap(), vec![0x7f]);
    assert_eq!(encode_keys("Up").unwrap(), b"\x1b[A");
    assert_eq!(encode_keys("Down").unwrap(), b"\x1b[B");
    assert_eq!(encode_keys("Right").unwrap(), b"\x1b[C");
    assert_eq!(encode_keys("Left").unwrap(), b"\x1b[D");
    assert_eq!(encode_keys("Home").unwrap(), b"\x1b[H");
    assert_eq!(encode_keys("End").unwrap(), b"\x1b[F");
    assert_eq!(encode_keys("PageUp").unwrap(), b"\x1b[5~");
    assert_eq!(encode_keys("PageDown").unwrap(), b"\x1b[6~");
}

#[test]
fn keys_are_split_on_whitespace() {
    assert_eq!(encode_keys("Enter Tab  C-c").unwrap(), b"\r\t\x03");
}

#[test]
fn unknown_keys_error_without_bytes() {
    assert!(encode_keys("NotAKey").unwrap_err().contains("NotAKey"));
    assert!(encode_keys("Enter NotAKey").is_err());
    assert!(encode_keys("C-9").is_err());
    assert!(encode_keys("C-").is_err());
    assert!(encode_keys("M-").is_err());
}

#[test]
fn oversized_key_list_is_refused() {
    let big = "Up ".repeat(tuiui::paste::MAX_PASTE_BYTES / 3 + 10);
    assert!(tuiui::sendkeys::encode_keys(&big).is_err());
    // Just under the input cap still works if the output fits.
    assert!(tuiui::sendkeys::encode_keys("Up Down C-c").is_ok());
}
