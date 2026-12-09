//! The floating transcript-search box, painted over the document while a search owns the keys.

use std::ops::Range;

use ratatui::{style::Modifier, text::Line};
use unicode_segmentation::UnicodeSegmentation;

use crate::tui::{TranscriptSearch, display_width, sanitize_single_line, theme, widgets::text};

/// The keys that walk the matches and close the search, on the box's bottom rule.
const SEARCH_KEYS: &str = " Enter next · Shift+Enter prev · Esc close ";

/// The blank columns the bottom rule keeps on each side of the navigation buttons.
const BUTTON_GAP: usize = 1;

/// One of the two navigation buttons on the search box's bottom rule.
///
/// Pi puts them on the same rule, so the box's bottom row is both a hint and a pair of click
/// targets that step the matches the way the search keys do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SearchButton {
    /// The `↑` button, which steps to the previous match.
    Previous,
    /// The `↓` button, which steps to the next match.
    Next,
}

/// The key each navigation button names, and the button the pointer rests on.
#[derive(Clone, Copy)]
pub(crate) struct SearchButtons<'a> {
    /// The key that steps to the previous match.
    pub(crate) previous: &'a str,
    /// The key that steps to the next match.
    pub(crate) next: &'a str,
    /// The button under the pointer, painted on `selectedBg`.
    pub(crate) hovered: Option<SearchButton>,
}

/// The three rows of the search box, with the columns its navigation buttons cover.
///
/// The columns are relative to the box, which the caller places: a press maps a screen cell onto
/// them by subtracting the box's left column.
pub(crate) struct SearchBox {
    /// The frame, the query and counter row, and the bottom rule, top to bottom.
    pub(crate) rows: Vec<Line<'static>>,
    /// The columns the `↑` button covers, `None` when the box has no room for the buttons.
    pub(crate) previous: Option<Range<usize>>,
    /// The columns the `↓` button covers, `None` when the box has no room for the buttons.
    pub(crate) next: Option<Range<usize>>,
}

impl SearchBox {
    /// The button the bottom rule paints at box-relative `column`.
    pub(crate) fn button_at(&self, column: usize) -> Option<SearchButton> {
        if self
            .previous
            .as_ref()
            .is_some_and(|span| span.contains(&column))
        {
            Some(SearchButton::Previous)
        } else if self
            .next
            .as_ref()
            .is_some_and(|span| span.contains(&column))
        {
            Some(SearchButton::Next)
        } else {
            None
        }
    }
}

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
/// that walk the matches and the buttons that step them on the bottom rule.
///
/// Pi floats the same three rows in the top-right corner of the screen. The caller repaints the box
/// over the transcript each frame instead of reserving rows for it, so opening the search moves
/// neither the document nor the editor.
pub(crate) fn search_box(
    search: &TranscriptSearch,
    width: usize,
    buttons: &SearchButtons<'_>,
) -> SearchBox {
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

    let (bottom, previous, next) = bottom_rule(inner, buttons);

    SearchBox {
        rows: vec![top, content, bottom],
        previous,
        next,
    }
}

/// The bottom rule of the search box, with the columns its two navigation buttons cover.
///
/// Pi keeps one blank column on each side of the buttons and the closing border column after them,
/// and drops the labels to bare arrows when the box cannot hold `↑ key · ↓ key`; a box too narrow
/// for even the arrows carries the plain rule. The keys hint keeps the columns the buttons leave,
/// and steps aside before the buttons do.
fn bottom_rule(
    inner: usize,
    buttons: &SearchButtons<'_>,
) -> (Line<'static>, Option<Range<usize>>, Option<Range<usize>>) {
    let border = theme::fg("border");
    let dim = theme::fg("dim");
    let available = inner.saturating_sub(BUTTON_GAP * 2 + 1);
    let named_previous = format!("↑ {}", buttons.previous);
    let named_next = format!("↓ {}", buttons.next);
    let (previous, next, separator) =
        if display_width(&named_previous) + display_width(" · ") + display_width(&named_next)
            <= available
        {
            (named_previous, named_next, " · ")
        } else {
            ("↑".to_owned(), "↓".to_owned(), " ")
        };
    let controls = display_width(&previous) + display_width(separator) + display_width(&next);
    let show = controls <= available;
    let block = if show { controls + BUTTON_GAP * 2 } else { 0 };
    let trailing = usize::from(show && inner > block);
    let left = inner.saturating_sub(block + trailing);

    let mut spans = vec![text::span(border, "└")];
    let keys_width = display_width(SEARCH_KEYS);
    if keys_width + 2 <= left {
        let fill = left - keys_width;
        let start = fill / 2;
        spans.push(text::span(border, "─".repeat(start)));
        spans.push(text::span(dim, SEARCH_KEYS));
        spans.push(text::span(border, "─".repeat(fill - start)));
    } else {
        spans.push(text::span(border, "─".repeat(left)));
    }

    let mut previous_span = None;
    let mut next_span = None;
    if show {
        // The button under the pointer takes the highlight the transcript's selection uses, so the
        // press target reads the way the other clickable rows do.
        let button = |label: &str, button: SearchButton| {
            let style = if buttons.hovered == Some(button) {
                theme::style(Some("text"), Some("selectedBg"))
            } else {
                theme::fg("text")
            };
            text::span(style, label.to_owned())
        };
        spans.push(text::span(border, " ".repeat(BUTTON_GAP)));
        let previous_start = 1 + left + BUTTON_GAP;
        spans.push(button(&previous, SearchButton::Previous));
        let previous_end = previous_start + display_width(&previous);
        previous_span = Some(previous_start..previous_end);
        spans.push(text::span(dim, separator));
        let next_start = previous_end + display_width(separator);
        spans.push(button(&next, SearchButton::Next));
        next_span = Some(next_start..next_start + display_width(&next));
        spans.push(text::span(border, " ".repeat(BUTTON_GAP)));
        spans.push(text::span(border, "─".repeat(trailing)));
    }
    spans.push(text::span(border, "┘"));

    (text::line(spans), previous_span, next_span)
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
