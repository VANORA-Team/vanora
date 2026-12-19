//! Code highlighting and mermaid rendering with Vanora's palette and preferences.

use super::super::code::code_style;
use super::*;
use crate::preferences::MarkdownMermaidMode;

pub(super) use vanora_tui_sdk::markdown::code::{
    is_closing_fence, is_partial_closing_fence_prefix, parse_markdown_fence,
};

pub(super) fn highlight_code_line(
    line: &str,
    language: &str,
    in_block_comment: &mut bool,
) -> Styled {
    Styled {
        spans: vanora_tui_sdk::markdown::code::highlight_code_line(
            line,
            language,
            in_block_comment,
            &code_style(),
        ),
        ..Styled::default()
    }
}

fn fence_closer_index(
    lines: &[&str],
    start: usize,
    fence_char: char,
    minimum_len: usize,
) -> Option<usize> {
    (start..lines.len()).find(|&index| is_closing_fence(lines[index], fence_char, minimum_len))
}

/// Renders a complete fenced mermaid block to rows with the code-block indent.
///
/// Returns the index past the closing fence and the rows, or `None` when the fence is not a
/// mermaid block or its closer is not in this segment.
pub(super) fn render_mermaid_fence(
    lines: &[&str],
    index: usize,
    fence_char: char,
    fence_len: usize,
    language_name: &str,
    width: usize,
) -> Option<(usize, Vec<Row>)> {
    if language_name != "mermaid"
        || crate::preferences::markdown_mermaid() == MarkdownMermaidMode::Off
    {
        return None;
    }
    let close_index = fence_closer_index(lines, index + 1, fence_char, fence_len)?;
    let indent = crate::preferences::markdown_code_block_indent();
    let source = lines[index + 1..close_index].join("\n");
    let diagram_width = width.saturating_sub(display_width(&indent));
    // pi's embedded renderer covers every grammar the transcript knows; the small Rust renderer
    // stays as the fallback for a JS refusal, a load failure, or art wider than the row.
    let rendered = super::lovely_mermaid::render(&source, diagram_width)
        .or_else(|| mermaid::render(&source, diagram_width))?;
    let rows = rendered
        .into_iter()
        .map(|line| {
            let mut row = Styled::default();
            row.plain(&indent);
            row.extend_spans(line.spans);
            row.spans
        })
        .collect();
    Some((close_index + 1, rows))
}
