//! The Teahouse markdown adapter for the views that render a short answer.
//!
//! Teahouse owns the general typesetting (headings, paragraphs, emphasis,
//! lists, quotes and tables) and Vanora supplies what belongs to this
//! application: the theme tokens, the configured code indent, and the fence
//! renderer that draws the code rails and highlights the language. Keeping
//! those as explicit inputs is what lets the same rows serve a short side
//! answer and a long transcript.

use std::cell::RefCell;

use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use vanora_tui_sdk::markdown::{
    self, FenceRenderer, MarkdownOptions, MarkdownState, MarkdownStyle, TableStyle,
};

use super::{CODE_BLOCK_CLOSE, CODE_BLOCK_RAIL, code::highlight_code_line, code_block_opening};
use crate::{preferences, theme};

/// The palette Teahouse typesets with, resolved from the active theme.
pub(crate) fn style() -> MarkdownStyle {
    MarkdownStyle {
        text: theme::fg("text"),
        heading: theme::fg("mdHeading").add_modifier(Modifier::BOLD),
        emphasis: theme::fg("text").add_modifier(Modifier::ITALIC),
        strong: theme::fg("text").add_modifier(Modifier::BOLD),
        strike: theme::fg("mdQuote").add_modifier(Modifier::CROSSED_OUT),
        code: theme::fg("mdCode"),
        quote: theme::fg("mdQuote").add_modifier(Modifier::ITALIC),
        marker: theme::fg("mdListBullet"),
        quote_marker: theme::fg("mdQuoteBorder"),
        table_border: theme::fg("mdCodeBlockBorder"),
        table_header: theme::fg("text").add_modifier(Modifier::BOLD),
    }
}

/// Fences keep Vanora's rails and highlighting while Teahouse lays out the rest.
struct Fences {
    indent: String,
    /// Whether the fence being highlighted is inside a block comment. The trait
    /// methods take `&self`, so the state a streaming fence carries lives here.
    comment: RefCell<bool>,
}

impl FenceRenderer for Fences {
    fn render(&self, language: &str, source: &[&str], _: usize) -> Option<Vec<Line<'static>>> {
        let mut rows = Vec::with_capacity(source.len() + 2);
        if let Some(row) = self.open(language) {
            rows.push(row);
        }
        for line in source {
            if let Some(row) = self.code(language, line) {
                rows.push(row);
            }
        }
        if let Some(row) = self.close() {
            rows.push(row);
        }
        Some(rows)
    }

    fn open(&self, language: &str) -> Option<Line<'static>> {
        *self.comment.borrow_mut() = false;
        Some(Line::from(Span::styled(
            code_block_opening(language),
            theme::fg("mdCodeBlockBorder"),
        )))
    }

    fn close(&self) -> Option<Line<'static>> {
        Some(Line::from(Span::styled(
            CODE_BLOCK_CLOSE,
            theme::fg("mdCodeBlockBorder"),
        )))
    }

    fn code(&self, language: &str, line: &str) -> Option<Line<'static>> {
        let rail = format!("{CODE_BLOCK_RAIL}{}", super::code_rail_indent(&self.indent));
        let mut spans = vec![Span::styled(rail, theme::fg("mdCodeBlockBorder"))];
        let mut in_block_comment = self.comment.borrow_mut();
        spans.extend(highlight_code_line(line, language, &mut in_block_comment).spans);
        Some(Line::from(spans))
    }
}

/// Rows for `text` at `width`, typeset by Teahouse with Vanora's inputs.
pub(crate) fn lines(text: &str, width: usize) -> Vec<Line<'static>> {
    let fences = Fences {
        indent: preferences::markdown_code_block_indent(),
        comment: RefCell::new(false),
    };
    markdown::render_with_options(
        text,
        u16::try_from(width.max(1)).unwrap_or(u16::MAX),
        &style(),
        &fences,
        MarkdownOptions {
            bullet: '-',
            hyperlinks: crate::terminal_supports_hyperlinks(),
            table: TableStyle::Box,
            ..MarkdownOptions::default()
        },
    )
    .lines
}

/// One streamed segment: rows, the lines it consumed, and whether a late
/// reference definition means the earlier rows have to render again.
/// The choices the transcript will make: it wraps the rows itself, keeps the
/// heading markers the author wrote, and repeats a quote's bar.
#[allow(dead_code)] // Waits for the transcript rows to match the old path.
pub(crate) fn transcript_options() -> MarkdownOptions {
    MarkdownOptions {
        bullet: '-',
        hyperlinks: crate::terminal_supports_hyperlinks(),
        table: TableStyle::Box,
        wrap: false,
        heading_markers: true,
        quote_rail: true,
        quote_wrap: true,
        list_wrap: true,
    }
}

/// One streamed transcript segment typeset by Teahouse.
#[allow(dead_code)] // Kept for the transcript parity work.
pub(crate) fn stateful(
    text: &str,
    width: usize,
    state: &mut MarkdownState,
    stop_at_cut: bool,
) -> markdown::StatefulRows {
    let fences = Fences {
        indent: preferences::markdown_code_block_indent(),
        comment: RefCell::new(false),
    };
    markdown::render_stateful(
        text,
        u16::try_from(width.max(1)).unwrap_or(u16::MAX),
        &style(),
        &fences,
        transcript_options(),
        state,
        stop_at_cut,
    )
}

/// The row that closes the fence a stream still has open.
#[allow(dead_code)] // The transcript adopts it once the rows match the old path.
pub(crate) fn close_open_fence(state: &MarkdownState) -> Option<Line<'static>> {
    let fences = Fences {
        indent: preferences::markdown_code_block_indent(),
        comment: RefCell::new(false),
    };
    state.close_open_fence(&fences)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::{init_test_theme, markdown::MarkdownLayout, markdown::markdown_lines};

    /// The row with its OSC 8 wrappers removed, which paint no cells.
    fn without_hyperlinks(row: String) -> String {
        let mut plain = String::new();
        let mut rest = row.as_str();
        while let Some(start) = rest.find("\x1b]8;;") {
            plain.push_str(&rest[..start]);
            let after = &rest[start + 5..];
            let end = after
                .find("\x1b\\")
                .map(|end| end + 2)
                .or_else(|| after.find('\x07').map(|end| end + 1))
                .unwrap_or(after.len());
            rest = &after[end..];
        }
        plain.push_str(rest);
        plain
    }

    // The two paths have to paint the same cells before the pages can trust the
    // adapter: same headings, emphasis, lists, quotes, tables and fences.
    #[test]
    fn the_adapter_paints_what_the_old_renderer_painted() {
        init_test_theme();
        let sample = "# Title\n\nA paragraph with **strong**, *emphasis* and `code`.\n\n- first item\n- second item with more words so it wraps at a narrow width\n\n> a quote\n\n| a | b |\n| --- | --- |\n| 1 | 2 |\n\n```rust\nfn main() {\n    let x = 1;\n}\n```\n";
        let mut layout = MarkdownLayout::default();
        let old: Vec<String> = markdown_lines(sample, &mut layout, 80)
            .lines
            .iter()
            .map(|line| without_hyperlinks(line.to_string()))
            .collect();
        let adapter: Vec<String> = lines(sample, 80)
            .iter()
            .map(|line| without_hyperlinks(line.to_string()))
            .collect();
        assert_eq!(adapter, old);
    }
}
