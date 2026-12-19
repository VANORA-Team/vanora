//! The Teahouse markdown adapter for the views that render a short answer.
//!
//! Teahouse owns the general typesetting (headings, paragraphs, emphasis,
//! lists, quotes and tables) and Vanora supplies what belongs to this
//! application: the theme tokens, the configured code indent, and the fence
//! renderer that draws the code rails and highlights the language. Keeping
//! those as explicit inputs is what lets the same rows serve a short side
//! answer and a long transcript.

use ratatui::{
    style::Modifier,
    text::{Line, Span},
};
use vanora_tui_sdk::markdown::{self, FenceRenderer, MarkdownOptions, MarkdownStyle, TableStyle};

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
        quote: theme::fg("mdQuote"),
        marker: theme::fg("mdListBullet"),
    }
}

/// Fences keep Vanora's rails and highlighting while Teahouse lays out the rest.
struct Fences {
    indent: String,
}

impl FenceRenderer for Fences {
    fn render(&self, language: &str, source: &[&str], _: usize) -> Option<Vec<Line<'static>>> {
        let mut rows = Vec::with_capacity(source.len() + 2);
        let mut row = vec![Span::styled(
            code_block_opening(language),
            theme::fg("mdCodeBlockBorder"),
        )];
        row.push(Span::raw(""));
        rows.push(Line::from(row));
        let mut in_block_comment = false;
        let rail = format!("{CODE_BLOCK_RAIL}{}", super::code_rail_indent(&self.indent));
        for line in source {
            let mut spans = vec![Span::styled(rail.clone(), theme::fg("mdCodeBlockBorder"))];
            spans.extend(highlight_code_line(line, language, &mut in_block_comment).spans);
            rows.push(Line::from(spans));
        }
        rows.push(Line::from(Span::styled(
            CODE_BLOCK_CLOSE,
            theme::fg("mdCodeBlockBorder"),
        )));
        Some(rows)
    }
}

/// Rows for `text` at `width`, typeset by Teahouse with Vanora's inputs.
pub(crate) fn lines(text: &str, width: usize) -> Vec<Line<'static>> {
    let fences = Fences {
        indent: preferences::markdown_code_block_indent(),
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
        },
    )
    .lines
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
