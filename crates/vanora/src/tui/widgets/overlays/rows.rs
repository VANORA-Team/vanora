//! Styled picker rows and the horizontal viewport for editable text.

use crate::tui::widgets::text;
use crate::tui::{LineEditor, display_width, sanitize_single_line, theme};
use ratatui::{style::Modifier, text::Line};
use unicode_segmentation::UnicodeSegmentation;

/// One painted run of a picker row: the text and the theme tokens and weight it prints with.
#[derive(Clone)]
pub(super) struct RowRun {
    pub(super) text: String,
    pub(super) foreground: Option<&'static str>,
    pub(super) background: Option<&'static str>,
    pub(super) bold: bool,
    /// The reverse-video block that marks a query row's cursor.
    pub(super) reversed: bool,
}

/// One run in `foreground`, with no band behind it and no bold text.
pub(super) fn row_run(foreground: Option<&'static str>, text: impl Into<String>) -> RowRun {
    RowRun {
        text: text.into(),
        foreground,
        background: None,
        bold: false,
        reversed: false,
    }
}

/// A dialog title in bold accent text, aligned with the dialog's body.
pub(super) fn dialog_title_runs(title: &str) -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), format!("  {title}"));
    title.bold = true;
    vec![title]
}

/// The columns `runs` paint.
pub(super) fn runs_width(runs: &[RowRun]) -> usize {
    runs.iter().map(|run| display_width(&run.text)).sum()
}

/// `runs` cut to `width` columns, so one row never wraps into the row below it.
pub(super) fn clip_runs(runs: impl IntoIterator<Item = RowRun>, width: usize) -> Vec<RowRun> {
    let mut remaining = width;
    let mut clipped = Vec::new();
    for mut run in runs {
        if remaining == 0 {
            break;
        }
        let text = text::clip_text(&run.text, remaining);
        remaining -= display_width(&text);
        run.text = text;
        if !run.text.is_empty() {
            clipped.push(run);
        }
    }
    clipped
}

/// The prompt pi's `Input` puts in front of an editable query line.
const QUERY_PROMPT: &str = "> ";

/// The visible window of a query line: the text before the cursor, the grapheme under it (or the
/// space past the end), and the text after it, panned so the cursor stays inside `width`.
pub(crate) fn query_line_window(line: &LineEditor, width: usize) -> (String, String, String) {
    // Sanitise grapheme by grapheme so the query's grapheme cursor still indexes the painted text.
    let graphemes = line
        .query
        .graphemes(true)
        .map(sanitize_single_line)
        .collect::<Vec<_>>();
    let cursor = line.cursor.min(graphemes.len());
    let total = graphemes
        .iter()
        .map(|grapheme| display_width(grapheme))
        .sum::<usize>();
    let (start, visible_width) = if total < width {
        (0, width)
    } else {
        // Past the end the cursor needs a column of its own, so the text takes one less.
        let scroll_width = if cursor == graphemes.len() {
            width.saturating_sub(1)
        } else {
            width
        };
        let cursor_col = graphemes[..cursor]
            .iter()
            .map(|grapheme| display_width(grapheme))
            .sum::<usize>();
        let cursor_width = graphemes
            .get(cursor)
            .map_or(1, |grapheme| display_width(grapheme).max(1));
        let half = scroll_width / 2;
        let mut start = if scroll_width == 0 || cursor_col < half {
            0
        } else if cursor_col > total.saturating_sub(half) {
            total.saturating_sub(scroll_width)
        } else {
            cursor_col - half
        };
        if cursor < graphemes.len() {
            let cursor_end = cursor_col + cursor_width;
            if cursor_end > start + scroll_width {
                start = cursor_end.saturating_sub(scroll_width);
            }
            if cursor_col < start {
                start = cursor_col;
            }
        }
        (start, scroll_width)
    };
    let end_col = start + visible_width;
    let mut before = String::new();
    let mut at = String::new();
    let mut after = String::new();
    let mut column = 0;
    for (index, grapheme) in graphemes.iter().enumerate() {
        let grapheme_width = display_width(grapheme);
        let next = column + grapheme_width;
        if column < start {
            column = next;
            continue;
        }
        if next > end_col {
            if index == cursor && before.is_empty() && at.is_empty() {
                at.push_str(grapheme);
            }
            break;
        }
        if index == cursor {
            at.push_str(grapheme);
        } else if index < cursor {
            before.push_str(grapheme);
        } else {
            after.push_str(grapheme);
        }
        column = next;
    }
    if at.is_empty() {
        at = " ".to_owned();
    }
    (before, at, after)
}

/// One editable query row: pi's `> ` prompt, the query at its real cursor, and the
/// reverse-video cursor block, panned and clipped to one row.
pub(super) fn query_row_runs(line: &LineEditor, width: u16, cursor_visible: bool) -> Vec<RowRun> {
    let width = usize::from(width.max(1));
    let prompt = text::clip_text(QUERY_PROMPT, width);
    let available = width.saturating_sub(display_width(&prompt));
    let (before, at, after) = query_line_window(line, available);
    let mut cursor = row_run(None, at);
    cursor.reversed = cursor_visible;
    clip_runs(
        [
            row_run(Some("muted"), prompt),
            row_run(None, before),
            cursor,
            row_run(None, after),
        ],
        width,
    )
}

/// The `selectedBg` band pi paints behind the selected row: every run of the row takes it.
pub(super) fn band_runs(runs: &mut [RowRun]) {
    for run in runs {
        run.background = Some("selectedBg");
    }
}

/// One session picker row from its runs.
pub(super) fn runs_row(runs: Vec<RowRun>) -> Line<'static> {
    text::line(
        runs.into_iter()
            .map(|run| {
                let style = theme::style(run.foreground, run.background);
                let style = if run.bold {
                    style.add_modifier(Modifier::BOLD)
                } else {
                    style
                };
                let style = if run.reversed {
                    style.add_modifier(Modifier::REVERSED)
                } else {
                    style
                };
                text::span(style, run.text)
            })
            .collect(),
    )
}

/// `runs` with the columns before `start` dropped and at most `width` columns kept, each run
/// keeping its style.
pub(super) fn slice_runs(runs: &[RowRun], start: usize, width: usize) -> Vec<RowRun> {
    let mut sliced = Vec::new();
    let mut column = 0;
    let mut remaining = width;
    for run in runs {
        if remaining == 0 {
            break;
        }
        let mut text = String::new();
        for grapheme in run.text.graphemes(true) {
            let grapheme_width = crate::tui::grapheme_width(grapheme);
            if column < start {
                column += grapheme_width;
                continue;
            }
            if grapheme_width > remaining {
                remaining = 0;
                break;
            }
            text.push_str(grapheme);
            remaining -= grapheme_width;
        }
        if !text.is_empty() {
            let mut sliced_run = run.clone();
            sliced_run.text = text;
            sliced.push(sliced_run);
        }
    }
    sliced
}

/// `runs` on pi's `selectedBg` band across the whole row when `selected`, the way the session and
/// tree pickers mark theirs, so the selected entry stands apart from the others by its colour and
/// not only by its cursor and weight.
pub(super) fn selected_entry_band(
    mut runs: Vec<RowRun>,
    selected: bool,
    width: u16,
) -> Vec<RowRun> {
    if selected {
        let fill = usize::from(width.max(1)).saturating_sub(runs_width(&runs));
        if fill > 0 {
            runs.push(row_run(None, " ".repeat(fill)));
        }
        band_runs(&mut runs);
    }
    runs
}
