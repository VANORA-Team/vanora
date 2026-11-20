//! The transcript search bar, painted over the transcript rule while a search owns the keys.

use ratatui::{style::Modifier, text::Line};

use crate::{TranscriptSearch, theme, widgets::text};

/// The search bar that opens above the editor while a transcript search owns the keys.
///
/// The query carries a reverse-video block cursor at its end, and the match counter and the keys
/// that walk the matches follow it. The row is clipped to `width` and padded, so a long query
/// never spills into the neighbouring rows.
pub(crate) fn search_line(search: &TranscriptSearch, width: usize) -> Line<'static> {
    let width = u16::try_from(width).unwrap_or(u16::MAX);
    let suffix = if search.matches.is_empty() {
        " no matches · Esc close".to_owned()
    } else {
        format!(
            " {}/{} · Enter next · Shift+Enter prev · Esc close",
            search.current + 1,
            search.matches.len()
        )
    };
    let style = theme::fg("text");
    let line = text::line(vec![
        text::span(style, " Search: "),
        text::span(style, crate::sanitize_single_line(&search.query)),
        text::span(style.add_modifier(Modifier::REVERSED), "▏"),
        text::span(style, suffix),
    ]);
    text::pad(text::clip(line, width), width)
}
