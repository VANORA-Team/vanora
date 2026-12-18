//! Live command and tool output appended to the scrolling transcript.

use super::block::{blank_row, block, push_block};
use super::picker::primary_display_keys;
use crate::widgets::text;
use crate::{
    App, StreamingToolCall, ToolCallDetails, keymap, sanitize_single_line, sanitize_terminal_text,
    streaming_arguments_preview, theme,
};
use ratatui::{style::Modifier, text::Line};

/// Appends shell output, streamed tool calls, and the notices that arrived between turns after
/// the history.
pub(crate) fn transcript_document(app: &App, width: u16) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    push_document_blocks(&mut rows, app, width);
    rows
}

/// Appends the rows that stay in the scrolling document.
fn push_document_blocks(lines: &mut Vec<Line<'static>>, app: &App, width: u16) {
    // The access and durable panels replace the scrolling transcript.
    if app.access_panel.is_none() && app.durable_panel.is_none() {
        push_block(lines, live_bash(app, width));
        push_block(lines, streaming_tool_calls(app, width));
        // A notice that arrived mid-response stays in the transcript at the point of the
        // response it interrupted; the ones that arrived between turns follow the history.
        for (foreground, message) in &app.pending_transcript_notices {
            push_block(
                lines,
                crate::transcript::notice_rows(foreground, message, usize::from(width.max(1))),
            );
        }
    }
}

/// The `!` command still running: the command in the frame's top border, the live output tail
/// inside it, and the spinner with the cancel key in its bottom border, the frame a finished
/// command keeps.
fn live_bash(app: &App, width: u16) -> Vec<Line<'static>> {
    let Some(bash) = &app.live_bash else {
        return Vec::new();
    };
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let color = if bash.exclude_from_context {
        "dim"
    } else {
        "bashMode"
    };
    let inner = usize::from(width.max(1)).max(12) - text::FRAME_COLUMNS;
    let header = text::span(
        theme::fg(color).add_modifier(Modifier::BOLD),
        format!("$ {}", sanitize_single_line(&bash.command)),
    );
    let output = sanitize_terminal_text(&bash.output);
    let rows = output
        .lines()
        .rev()
        .take(20)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|line| text::line(vec![text::span(theme::fg("muted"), line.to_owned())]))
        .collect::<Vec<_>>();
    let cancel = primary_display_keys(&app.keymap.current(), keymap::SELECT_CANCEL);
    let spinner = SPINNER[app.spinner_frame % SPINNER.len()];
    let mut framed = text::framed_box(
        vec![header],
        &rows,
        Some(text::span(
            theme::fg("muted"),
            format!("{spinner} Running... ({cancel} to cancel)"),
        )),
        theme::fg(color),
        None,
        inner,
    );
    // The dock adds its own blank row after the block.
    framed.pop();
    framed
}

fn streaming_tool_calls(app: &App, width: u16) -> Vec<Line<'static>> {
    let details_key = app.keymap.current().display_keys(keymap::TOOLS_EXPAND);
    let mut rows = Vec::new();
    for call in app.streaming_tool_calls.values() {
        if !rows.is_empty() {
            rows.push(blank_row());
        }
        if !call.complete {
            rows.push(tool_call_being_written(call, width));
            continue;
        }
        // The model has written the whole call; the card paints it as it will run, until the
        // runtime starts it and the transcript takes the card over.
        let input = crate::partial_tool_input(&call.arguments);
        let session_command = (call.name == "write_stdin")
            .then(|| input.get("sessionId").and_then(serde_json::Value::as_str))
            .flatten()
            .and_then(|id| app.transcript.process_commands.get(id).cloned());
        let detail = ToolCallDetails {
            name: call.name.clone(),
            input,
            session_command,
            output: None,
            output_newlines: 0,
            preview_details: app.show_streaming_tool_details.then(|| {
                serde_json::json!({
                    "arguments": streaming_arguments_preview(&call.arguments)
                })
            }),
            result_details: None,
            finished: false,
            output_truncated: false,
            image_previews: Vec::new(),
            is_error: false,
            duration_ms: None,
        };
        rows.extend(crate::widgets::tool_card::render(
            &detail,
            app.show_streaming_tool_details,
            false,
            usize::from(width.max(1)),
            app.workspace_root.as_deref(),
            &details_key,
        ));
    }
    block(rows)
}

/// A call the model is still writing: one row with the tool's name and how much of the call has
/// arrived. Its card waits for the whole call, so a half-written command or file never shows and
/// the card does not grow and redraw with every delta.
fn tool_call_being_written(call: &StreamingToolCall, width: u16) -> Line<'static> {
    let mut spans = vec![
        text::span(theme::fg("accent"), "◌"),
        text::plain(" "),
        text::span(
            theme::fg("toolTitle").add_modifier(Modifier::BOLD),
            sanitize_single_line(&call.name),
        ),
        text::span(theme::fg("muted"), " · writing the call…"),
    ];
    if !call.arguments.is_empty() {
        spans.push(text::span(
            theme::fg("dim"),
            format!(
                " {}",
                crate::widgets::tool_card::format_size(call.arguments.len() as u64)
            ),
        ));
    }
    text::clip(text::line(spans), width.max(1))
}
