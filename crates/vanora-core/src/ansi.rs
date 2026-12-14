//! ANSI escape framing for the display paths.
//!
//! Text that reaches a terminal grid carries no control byte and no half a sequence: an escape
//! sequence is skipped whole, and only its text remains. The framing table mirrors
//! `teahouse::text::terminal_escape_sequence_len`, which the paint path measures sequences with;
//! the two crates do not depend on each other, so each keeps its own copy of this grammar.

use std::borrow::Cow;

/// The length of the terminal escape sequence `text` starts with, or `None` when `text` starts
/// with either no sequence or an unterminated one.
///
/// The grammar is ECMA-35's: CSI and the control strings, then the general `ESC` form whose
/// intermediate bytes run to one final byte, so a charset designer such as `ESC ( B` measures
/// three bytes instead of leaving its `B` behind.
pub fn sequence_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&0x1b) {
        return None;
    }
    match *bytes.get(1)? {
        // CSI: parameter bytes, then intermediate bytes, then one final byte.
        b'[' => {
            let mut index = 2;
            while let Some(byte) = bytes.get(index).copied() {
                if (0x40..=0x7e).contains(&byte) {
                    return Some(index + 1);
                }
                if !(0x20..=0x3f).contains(&byte) {
                    return None;
                }
                index += 1;
            }
            None
        }
        // OSC also ends at BEL; the other control strings end at ST only.
        b']' => string_sequence_len(bytes, true),
        b'P' | b'X' | b'^' | b'_' => string_sequence_len(bytes, false),
        // Any other escape: intermediates, then one final byte.
        _ => {
            let mut index = 1;
            while let Some(byte) = bytes.get(index).copied() {
                if (0x20..=0x2f).contains(&byte) {
                    index += 1;
                    continue;
                }
                return (0x30..=0x7e).contains(&byte).then_some(index + 1);
            }
            None
        }
    }
}

/// The length of a control string (OSC, DCS, SOS, PM or APC) that ends with ST.
fn string_sequence_len(bytes: &[u8], bel_terminates: bool) -> Option<usize> {
    let mut index = 2;
    while index < bytes.len() {
        if bel_terminates && bytes[index] == 0x07 {
            return Some(index + 1);
        }
        if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'\\') {
            return Some(index + 2);
        }
        index += 1;
    }
    None
}

/// The bytes to drop when `text` starts with an `ESC` that opens no complete sequence.
///
/// A truncated sequence costs the payload the streamed chunk left behind: `ESC` followed by any
/// byte a sequence could have begun with means the rest of this chunk belongs to it. An `ESC` that
/// no sequence could have started — it runs into text or a control byte — costs only itself, so the
/// text after it survives.
pub fn unterminated_len(text: &str) -> usize {
    match text.as_bytes().get(1) {
        Some(&byte) if (0x20..=0x7e).contains(&byte) => text.len(),
        _ => 1,
    }
}

/// `text` with every escape sequence and control character removed for display.
///
/// Sequences are dropped whole, tabs become the three columns the layout math gives them, a CRLF
/// pair is one line feed, and any other control character becomes [`char::REPLACEMENT_CHARACTER`]
/// so a caller can see that something was there.
pub fn strip(text: &str) -> Cow<'_, str> {
    if text
        .bytes()
        .all(|byte| (byte >= b' ' && byte != 0x7f) || byte == b'\n' || byte >= 0x80)
    {
        return Cow::Borrowed(text);
    }
    let mut clean = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(sequence_len) = sequence_len(rest) {
            rest = &rest[sequence_len..];
            continue;
        }
        if rest.starts_with('\x1b') {
            rest = &rest[unterminated_len(rest)..];
            continue;
        }
        let ch = rest.chars().next().expect("a non-empty string has a char");
        match ch {
            '\t' => clean.push_str("   "),
            '\r' if rest[1..].starts_with('\n') => {}
            '\n' => clean.push('\n'),
            ch if ch.is_control() => clean.push(char::REPLACEMENT_CHARACTER),
            ch => clean.push(ch),
        }
        rest = &rest[ch.len_utf8()..];
    }
    Cow::Owned(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sequence_the_grammar_covers_is_measured_to_its_final_byte() {
        for sequence in [
            "\x1b[31m",
            "\x1b[?25l",
            "\x1b(B",
            "\x1b)0",
            "\x1b#8",
            "\x1b7",
            "\x1b]0;title\x07",
            "\x1b]8;;https://example.com\x1b\\",
            "\x1bPq#0;2;0;0;0\x1b\\",
            "\x1b_sos\x1b\\",
        ] {
            assert_eq!(sequence_len(sequence), Some(sequence.len()), "{sequence:?}");
        }
        for truncated in ["\x1b", "\x1b[31", "\x1b(", "\x1b]0;title", "\x1bPa"] {
            assert_eq!(sequence_len(truncated), None, "{truncated:?}");
        }
        assert_eq!(sequence_len("text"), None);
        assert_eq!(sequence_len(""), None);
    }

    #[test]
    fn a_truncated_sequence_takes_its_payload_and_a_stray_escape_takes_only_itself() {
        for (text, expected) in [
            ("\x1b[31", 4),
            ("\x1b(", 2),
            ("\x1b]0;title", 9),
            ("\x1bPa", 3),
            ("\x1b", 1),
            ("\x1b中", 1),
            ("\x1b\x07", 1),
        ] {
            assert_eq!(unterminated_len(text), expected, "{text:?}");
        }
        assert_eq!(strip("\x1b中text"), "中text");
        assert_eq!(strip("left\x1b[31"), "left");
    }

    #[test]
    fn stripping_leaves_only_the_text_and_marks_the_other_control_bytes() {
        assert!(matches!(strip("plain text"), Cow::Borrowed("plain text")));
        for (text, expected) in [
            ("\x1b[31m-\x1b(B\x1b[m", "-"),
            ("\x1b]0;title\x07text", "text"),
            (
                "\x1b]8;;https://example.com\x1b\\label\x1b]8;;\x1b\\",
                "label",
            ),
            ("\x1bPq#0\x1b\\after dcs", "after dcs"),
            ("\x1b[31", ""),
            ("a\tb", "a   b"),
            ("a\r\nb", "a\nb"),
            ("a\rb", "a\u{fffd}b"),
            ("a\x07b\x7f", "a\u{fffd}b\u{fffd}"),
        ] {
            assert_eq!(strip(text), expected, "{text:?}");
        }
    }
}
