//! Tool-card rendering tests and their shared fixtures.

mod cards;
mod previews;

use ratatui::text::Line;
use serde_json::Value;

use crate::ToolCallDetails;

fn text_of(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn texts(lines: &[Line<'_>]) -> Vec<String> {
    lines.iter().map(text_of).collect()
}

/// The card rows read through the frame: the title the top border carries (after the status
/// icon), each body row without its `│ ` rails and trailing fill, and the meta text the bottom
/// border carries (empty without one). The blank row under the frame is dropped.
fn card_texts(lines: &[Line<'_>]) -> Vec<String> {
    let rows = texts(lines);
    let mut out = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if index + 1 == rows.len() && row.trim().is_empty() {
            continue;
        }
        if let Some(rest) = row.strip_prefix("╭─ ").or_else(|| row.strip_prefix("╭❯ ")) {
            let rest = rest.trim_end_matches('╮').trim_end_matches('─').trim_end();
            let title = rest.split_once(' ').map_or("", |(_, title)| title);
            out.push(title.to_owned());
        } else if let Some(rest) = row.strip_prefix("╰") {
            out.push(
                rest.trim_end_matches('╯')
                    .trim_matches('─')
                    .trim()
                    .to_owned(),
            );
        } else if let Some(rest) = row.strip_prefix("│ ") {
            out.push(rest.trim_end_matches('│').trim_end().to_owned());
        } else {
            out.push(row.trim_end().to_owned());
        }
    }
    out
}
fn tool_detail(name: &str, input: Value) -> ToolCallDetails {
    ToolCallDetails {
        name: name.to_owned(),
        input,
        session_command: None,
        output: None,
        output_newlines: 0,
        preview_details: None,
        result_details: None,
        finished: true,
        streaming: false,
        arguments_pending: false,
        output_truncated: false,
        image_previews: Vec::new(),
        is_error: false,
        duration_ms: None,
        awaiting_call_header: false,
        cold_payload: None,
    }
}

fn with_output(mut detail: ToolCallDetails, output: &str) -> ToolCallDetails {
    detail.output = Some(output.to_owned());
    detail
}

fn failed(mut detail: ToolCallDetails) -> ToolCallDetails {
    detail.is_error = true;
    detail
}

fn running(mut detail: ToolCallDetails) -> ToolCallDetails {
    detail.finished = false;
    detail
}
