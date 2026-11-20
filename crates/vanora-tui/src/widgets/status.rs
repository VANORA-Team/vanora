//! The floating transcript-search box, painted over the document while a search owns the keys.

use ratatui::{style::Modifier, text::Line};
use unicode_segmentation::UnicodeSegmentation;

use crate::{TranscriptSearch, display_width, sanitize_single_line, theme, widgets::text};

/// The keys that walk the matches and close the search, on the box's bottom rule.
const SEARCH_KEYS: &str = " Enter next · Shift+Enter prev · Esc close ";

/// The query columns the box shows: the text before the cursor, the cursor cell itself, and the
/// text after it, panned so the cursor stays inside the columns the box has for the query.
struct QueryWindow {
    /// The one-column inset between the frame and the query, dropped when the box is too narrow.
    leading: bool,
    before: String,
    /// The grapheme under the cursor, or the bar that stands in for it past the query's end.
    at: String,
    after: String,
}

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
    // The query and its cursor take the columns the counter does not need. The cursor cell sits
    // after the query text, so the window itself gets one column less.
    let query_slot = inner.saturating_sub(if show_result { result_width } else { 0 });
    // Sanitise grapheme by grapheme so the query's grapheme cursor still indexes the painted text.
    let graphemes = search
        .query
        .graphemes(true)
        .map(sanitize_single_line)
        .collect::<Vec<_>>();
    let window = query_window(&graphemes, search.cursor, query_slot);
    let used = usize::from(window.leading)
        + display_width(&window.before)
        + display_width(&window.at)
        + display_width(&window.after);
    let gap = query_slot.saturating_sub(used);

    let mut content = vec![text::span(border, "│")];
    if window.leading {
        content.push(text::span(style, " "));
    }
    content.push(text::span(style, window.before));
    content.push(text::span(
        style.add_modifier(Modifier::REVERSED),
        window.at,
    ));
    content.push(text::span(style, window.after));
    content.push(text::span(style, " ".repeat(gap)));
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

/// The visible columns of the query around its cursor, panned so the cursor stays visible: the
/// window starts just after the first grapheme that would push the cursor out on the right and
/// then fills the remaining columns with the text after it.
fn query_window(graphemes: &[String], cursor: usize, slot: usize) -> QueryWindow {
    let cursor = cursor.min(graphemes.len());
    let mut at = graphemes
        .get(cursor)
        .map_or_else(|| "▏".to_owned(), String::clone);
    // A box too narrow for the grapheme under the cursor still paints a cursor.
    if display_width(&at) > slot {
        at = "▏".to_owned();
    }
    let cursor_width = display_width(&at);
    let leading = slot > cursor_width;
    let budget = slot.saturating_sub(usize::from(leading));

    let mut before = String::new();
    let mut before_width = 0;
    let mut start = cursor;
    while start > 0 {
        let width = display_width(&graphemes[start - 1]);
        if before_width + width + cursor_width > budget {
            break;
        }
        before_width += width;
        start -= 1;
    }
    for grapheme in &graphemes[start..cursor] {
        before.push_str(grapheme);
    }

    let mut after = String::new();
    let mut used = before_width + cursor_width;
    let mut end = cursor + usize::from(cursor < graphemes.len());
    while end < graphemes.len() {
        let width = display_width(&graphemes[end]);
        if used + width > budget {
            break;
        }
        used += width;
        after.push_str(&graphemes[end]);
        end += 1;
    }

    QueryWindow {
        leading,
        before,
        at,
        after,
    }
}
