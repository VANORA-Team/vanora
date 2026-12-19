//! Terminal text helpers: escape sequences, OSC 8 links, display width, truncation,
//! and sanitising.

use super::*;

pub(crate) use vanora_tui_sdk::text::{
    grapheme_width, is_cjk_break_grapheme, parse_osc8_sequence, terminal_escape_sequence_len,
    terminal_hyperlink_target, visible_width,
};

#[cfg(test)]
pub(crate) use vanora_tui_sdk::text::Osc8Link;

#[cfg(test)]
pub(crate) fn osc8_open(link: &Osc8Link) -> String {
    format!("\x1b]8;{};{}{}", link.params, link.url, link.terminator)
}

#[cfg(test)]
pub(crate) fn osc8_close(link: &Osc8Link) -> String {
    format!("\x1b]8;;{}", link.terminator)
}

pub(crate) fn display_width(text: &str) -> usize {
    visible_width(text)
}

pub(crate) fn truncate_fragment_to_width(text: &str, max_width: usize) -> (String, usize) {
    let mut result = String::new();
    let mut pending = String::new();
    let mut kept_width = 0;
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            pending.push_str(&rest[..sequence_len]);
            cursor += sequence_len;
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty text suffix");
        let grapheme_width = grapheme_width(grapheme);
        if kept_width + grapheme_width > max_width {
            break;
        }
        result.push_str(&pending);
        pending.clear();
        result.push_str(grapheme);
        kept_width += grapheme_width;
        cursor += grapheme.len();
    }
    (result, kept_width)
}

pub(crate) use vanora_core::sanitize_terminal_text;

pub(crate) fn sanitize_single_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}
