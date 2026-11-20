//! The floating transcript-search box, painted over the document while a search owns the keys.

use ratatui::{style::Modifier, text::Line};

use crate::{TranscriptSearch, display_width, theme, widgets::text};

/// The keys that walk the matches and close the search, on the box's bottom rule.
const SEARCH_KEYS: &str = " Enter next · Shift+Enter prev · Esc close ";

/// The three rows of the search box: a frame around the query and the match counter, and the keys
/// that walk the matches on the bottom rule.
///
/// Pi floats the same three rows in the top-right corner of the screen. The caller repaints the box
/// over the transcript each frame instead of reserving rows for it, so opening the search moves
/// neither the document nor the editor.
pub(crate) fn search_box(search: &TranscriptSearch, width: usize) -> Vec<Line<'static>> {
    // The frame takes a column on each side; a box narrower than that carries only the borders.
    let width = width.max(3);
    let inner = width - 2;
    let border = theme::fg("border");
    let style = theme::fg("text");
    let dim = theme::fg("dim");
    let top = text::line(vec![text::span(border, format!("┌{}┐", "─".repeat(inner)))]);

    let result = if search.query.is_empty() {
        String::new()
    } else if search.matches.is_empty() {
        " no matches ".to_owned()
    } else {
        format!(" {}/{} ", search.current + 1, search.matches.len())
    };
    let result_width = display_width(&result);
    let show_result = !result.is_empty() && result_width + 4 <= inner;
    // The query keeps the columns the counter does not need, less the block cursor it ends in.
    let query = text::clip_text(
        &format!(" {}", crate::sanitize_single_line(&search.query)),
        inner
            .saturating_sub(if show_result { result_width } else { 0 })
            .saturating_sub(1),
    );
    let gap = inner
        .saturating_sub(display_width(&query) + 1)
        .saturating_sub(if show_result { result_width } else { 0 });
    let mut content = vec![
        text::span(border, "│"),
        text::span(style, query),
        text::span(style.add_modifier(Modifier::REVERSED), "▏"),
        text::span(style, " ".repeat(gap)),
    ];
    if show_result {
        content.push(text::span(dim, result));
    }
    content.push(text::span(border, "│"));
    let content = text::line(content);

    let keys_width = display_width(SEARCH_KEYS);
    let bottom = if keys_width + 2 <= inner {
        let fill = inner - keys_width;
        let left = fill / 2;
        text::line(vec![
            text::span(border, format!("└{}", "─".repeat(left))),
            text::span(dim, SEARCH_KEYS),
            text::span(border, format!("{}┘", "─".repeat(fill - left))),
        ])
    } else {
        text::line(vec![text::span(border, format!("└{}┘", "─".repeat(inner)))])
    };

    vec![top, content, bottom]
}
