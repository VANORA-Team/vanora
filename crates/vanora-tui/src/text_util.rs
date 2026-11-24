//! Terminal text helpers: escape sequences, OSC 8 links, display width, truncation,
//! and sanitising.

use super::*;

pub(crate) use vanora_tui_sdk::text::{
    grapheme_width, parse_osc8_sequence, terminal_escape_sequence_len, visible_width,
};

pub(crate) fn terminal_hyperlink_target(href: &str) -> Option<&str> {
    if href.len() > 4096 || href.chars().any(char::is_control) {
        return None;
    }
    let (scheme, target) = href.split_once(':')?;
    if target.is_empty() {
        return None;
    }
    if scheme.eq_ignore_ascii_case("mailto") {
        return Some(href);
    }
    if (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && target.starts_with("//")
    {
        return Some(href);
    }
    None
}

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

pub(crate) fn is_cjk_break_grapheme(grapheme: &str) -> bool {
    let Some(character) = grapheme.chars().next() else {
        return false;
    };
    let code = character as u32;
    matches!(code,
        0x2e80..=0x2fff
            | 0x3000..=0x303f
            | 0x3040..=0x30ff
            | 0x3100..=0x312f
            | 0x3130..=0x318f
            | 0x31a0..=0x31bf
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xa960..=0xa97f
            | 0xac00..=0xd7af
            | 0xf900..=0xfaff
            | 0xff00..=0xffef
            | 0x20000..=0x2fa1f
    )
}

#[cfg(test)]
fn active_osc8_close(prefix: &str) -> String {
    if !prefix.contains("\x1b]8;") {
        return String::new();
    }
    let mut active = None;
    let mut cursor = 0;
    while cursor < prefix.len() {
        let rest = &prefix[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            if let Some(link) = parse_osc8_sequence(&rest[..sequence_len]) {
                active = link;
            }
            cursor += sequence_len;
        } else {
            cursor += rest.graphemes(true).next().map_or(1, str::len);
        }
    }
    active.map_or_else(String::new, |link| osc8_close(&link))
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

#[cfg(test)]
fn finalize_truncated_result(
    prefix: &str,
    prefix_width: usize,
    ellipsis: &str,
    ellipsis_width: usize,
    max_width: usize,
    pad: bool,
) -> String {
    let reset = "\x1b[0m";
    let hyperlink_close = active_osc8_close(prefix);
    let mut result = format!("{prefix}{hyperlink_close}{reset}");
    if !ellipsis.is_empty() {
        result.push_str(ellipsis);
        result.push_str(reset);
    }
    if pad {
        result.push_str(&" ".repeat(max_width.saturating_sub(prefix_width + ellipsis_width)));
    }
    result
}

#[cfg(test)]
pub(crate) fn truncate_to_width(text: &str, max_width: usize, ellipsis: &str, pad: bool) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.is_empty() {
        return if pad {
            " ".repeat(max_width)
        } else {
            String::new()
        };
    }
    let text_width = visible_width(text);
    if text_width <= max_width {
        return if pad {
            format!("{text}{}", " ".repeat(max_width - text_width))
        } else {
            text.to_owned()
        };
    }
    let ellipsis_width = visible_width(ellipsis);
    if ellipsis_width >= max_width {
        let (fragment, fragment_width) = truncate_fragment_to_width(text, max_width);
        if fragment_width == 0 {
            return if pad {
                " ".repeat(max_width)
            } else {
                String::new()
            };
        }
        return finalize_truncated_result("", 0, &fragment, fragment_width, max_width, pad);
    }
    let target_width = max_width - ellipsis_width;
    let (fragment, fragment_width) = truncate_fragment_to_width(text, target_width);
    finalize_truncated_result(
        &fragment,
        fragment_width,
        ellipsis,
        ellipsis_width,
        max_width,
        pad,
    )
}

pub(crate) fn sanitize_terminal_text(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch == '\n' || !ch.is_control() {
                ch
            } else {
                '�'
            }
        })
        .collect()
}

pub(crate) fn sanitize_single_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}
