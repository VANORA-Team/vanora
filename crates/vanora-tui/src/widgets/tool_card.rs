//! The collapsed and expanded tool card rows.
//!
//! A collapsed card summarises the call and previews its output per tool, an
//! expanded card adds the JSON arguments and the full result. Both are rows of
//! spans, so the transcript wraps and paints them without re-parsing ANSI.

use std::path::Path;

use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use serde_json::Value;

use crate::{
    ToolCallDetails, sanitize_single_line, sanitize_terminal_text, theme, tool_call_summary,
    widgets::text,
};

/// The status label, its color and the background of one call state.
struct CardStyle {
    status: &'static str,
    status_color: &'static str,
    background: &'static str,
}

impl CardStyle {
    fn of(detail: &ToolCallDetails) -> Self {
        match (detail.finished, detail.is_error) {
            (false, _) => Self {
                status: "running",
                status_color: "warning",
                background: "toolPendingBg",
            },
            (true, true) => Self {
                status: "failed",
                status_color: "error",
                background: "toolErrorBg",
            },
            (true, false) => Self {
                status: "completed",
                status_color: "success",
                background: "toolSuccessBg",
            },
        }
    }

    /// The card background paired with `foreground`.
    fn row(&self, foreground: &str) -> Style {
        theme::style(Some(foreground), Some(self.background))
    }
}

/// The rows one tool call paints: the summary card, or the expanded detail card.
pub(crate) fn render(
    detail: &ToolCallDetails,
    show_details: bool,
    focused: bool,
    width: usize,
    workspace_root: Option<&Path>,
    tool_details_key: &str,
) -> Vec<Line<'static>> {
    let card = CardStyle::of(detail);
    let duration = detail
        .duration_ms
        .map(|duration| format!(" · {duration} ms"))
        .unwrap_or_default();
    if show_details {
        expanded(detail, focused, &card, &duration, width)
    } else {
        collapsed(
            detail,
            focused,
            width,
            workspace_root,
            tool_details_key,
            &card,
        )
    }
}

fn collapsed(
    detail: &ToolCallDetails,
    focused: bool,
    width: usize,
    workspace_root: Option<&Path>,
    tool_details_key: &str,
    card: &CardStyle,
) -> Vec<Line<'static>> {
    let output_style = card.row(if detail.is_error {
        "error"
    } else {
        "toolOutput"
    });
    let output_preview = detail.output.as_deref().unwrap_or_default();
    let output_lines = output_preview.lines().collect::<Vec<_>>();
    let remaining_lines = output_lines.len().saturating_sub(3);
    let generic_preview = || {
        output_lines
            .iter()
            .take(3)
            .map(|line| styled_row(output_style, sanitize_terminal_text(line)))
            .collect::<Vec<_>>()
    };
    let is_todo_list =
        detail.name == "todo" && detail.input.get("action").and_then(Value::as_str) == Some("list");
    let (preview_start_notice, preview_lines, more_notice) = if is_todo_list {
        collapsed_todo_list_preview(output_preview, output_style).map_or_else(
            || {
                (
                    None,
                    generic_preview(),
                    (remaining_lines > 0)
                        .then(|| more_lines_hint(remaining_lines, tool_details_key)),
                )
            },
            |(preview, omitted_items)| {
                (
                    None,
                    preview,
                    (omitted_items > 0).then(|| format!("… {omitted_items} more TODO item(s)")),
                )
            },
        )
    } else if detail.name == "bash" {
        let (preview, notice) =
            collapsed_bash_preview(output_preview, width, tool_details_key, output_style);
        (notice, preview, None)
    } else if detail.name == "read" {
        let (preview, notice) = collapsed_read_preview(
            output_preview,
            detail.is_error,
            tool_details_key,
            output_style,
        );
        (None, preview, notice)
    } else if detail.name == "find" {
        let (preview, notice) =
            collapsed_search_preview(output_preview, 20, tool_details_key, output_style);
        (None, preview, notice)
    } else if detail.name == "grep" {
        let (preview, notice) =
            collapsed_search_preview(output_preview, 15, tool_details_key, output_style);
        (None, preview, notice)
    } else if detail.name == "ls" {
        let (preview, notice) =
            collapsed_search_preview(output_preview, 20, tool_details_key, output_style);
        (None, preview, notice)
    } else if detail.name == "write" {
        let (preview, notice) = collapsed_write_preview(detail, tool_details_key, output_style);
        (None, preview, notice)
    } else {
        (
            None,
            generic_preview(),
            (remaining_lines > 0).then(|| more_lines_hint(remaining_lines, tool_details_key)),
        )
    };

    let title = format!(
        "{}{}",
        if focused { "› " } else { "  " },
        tool_call_summary(detail, workspace_root)
    );
    let mut lines = vec![styled_row(card.row("toolTitle"), title)];
    if let Some(preview_start_notice) = preview_start_notice {
        lines.push(muted_row(preview_start_notice));
    }
    if !preview_lines.is_empty() {
        lines.extend(preview_lines);
        if let Some(more_notice) = more_notice {
            lines.push(muted_row(more_notice));
        }
    }
    if detail.name == "write"
        && detail.is_error
        && let Some(output) = detail.output.as_deref().filter(|output| !output.is_empty())
    {
        let (preview, notice) =
            collapsed_search_preview(output, 10, tool_details_key, theme::fg("error"));
        if !preview.is_empty() {
            lines.extend(preview);
        }
        if let Some(notice) = notice {
            lines.push(muted_row(notice));
        }
    }
    if detail.output_truncated {
        lines.push(muted_row("… earlier live output omitted"));
    }
    if let Some(preview_details) = detail.preview_details.as_ref() {
        lines.extend(render_tool_result_details(
            preview_details,
            output_shown_lines(detail),
        ));
    }
    let mut card_lines = Vec::with_capacity(lines.len() + 2);
    card_lines.push(text::line(Vec::new()));
    card_lines.extend(lines);
    card_lines.push(text::line(Vec::new()));
    card_lines
        .into_iter()
        .map(|line| card_row(line, card.background, width))
        .collect()
}

fn expanded(
    detail: &ToolCallDetails,
    focused: bool,
    card: &CardStyle,
    duration: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let input = serde_json::to_string_pretty(&detail.input).unwrap_or_else(|_| "{}".to_owned());
    let title = format!(
        "{}{}",
        if focused { "› " } else { "  " },
        sanitize_single_line(&detail.name)
    );
    let mut rows = Rows::new();
    rows.push_styled(card.row("toolTitle"), &title);
    rows.push_styled(
        card.row(card.status_color),
        &format!(" · {}{duration} · − Hide details", card.status),
    );
    rows.newline();
    rows.push_styled(card.row("muted"), "Input:");
    rows.newline();
    rows.push_styled(card.row("toolOutput"), &sanitize_terminal_text(&input));
    rows.newline();
    if let Some(output) = detail.output.as_deref() {
        let (label, label_color) = if detail.is_error {
            ("tool error", "error")
        } else {
            ("tool result", "success")
        };
        let output_color = if detail.is_error {
            "error"
        } else {
            "toolOutput"
        };
        rows.push_styled(
            card.row(label_color),
            &format!(
                "[{label}: {}{duration}]",
                sanitize_single_line(&detail.name)
            ),
        );
        rows.newline();
        rows.push_styled(card.row(output_color), &sanitize_terminal_text(output));
        rows.newline();
    }
    let shown_lines = output_shown_lines(detail);
    if let Some(result_details) = detail.result_details.as_ref() {
        for line in render_tool_result_details(result_details, shown_lines) {
            rows.push_spans(line.spans);
            rows.newline();
        }
    }
    if let Some(preview_details) = detail.preview_details.as_ref() {
        for line in render_tool_result_details(preview_details, shown_lines) {
            rows.push_spans(line.spans);
            rows.newline();
        }
    }
    if detail.output_truncated {
        rows.push_styled(
            theme::fg("muted"),
            "[Earlier live output omitted from this preview.]",
        );
        rows.newline();
    }
    for image_preview in &detail.image_previews {
        rows.push_lines(image_preview.clone());
        if image_preview
            .last()
            .is_none_or(|row| text::line_width(row) > 0)
        {
            rows.newline();
        }
    }
    rows.finish()
        .into_iter()
        .map(|line| card_row(line, card.background, width))
        .collect()
}

/// Collects card rows the way the ANSI builder concatenated strings: appended
/// text continues the open row, and a newline opens the next one. The row count
/// therefore matches splitting the builder's `\n`-joined string.
struct Rows {
    lines: Vec<Line<'static>>,
}

impl Rows {
    fn new() -> Self {
        Self {
            lines: vec![text::line(Vec::new())],
        }
    }

    /// Appends `text` in `style`, opening a row at every newline.
    fn push_styled(&mut self, style: Style, text: &str) {
        for (index, row) in text.split('\n').enumerate() {
            if index > 0 {
                self.newline();
            }
            if !row.is_empty() {
                self.spans_mut().push(text::span(style, row.to_owned()));
            }
        }
    }

    /// Appends the spans of `lines`, each of which opens a row of its own.
    fn push_lines(&mut self, lines: Vec<Line<'static>>) {
        for (index, line) in lines.into_iter().enumerate() {
            if index > 0 {
                self.newline();
            }
            self.spans_mut().extend(line.spans);
        }
    }

    fn push_spans(&mut self, spans: Vec<Span<'static>>) {
        self.spans_mut().extend(spans);
    }

    fn newline(&mut self) {
        self.lines.push(text::line(Vec::new()));
    }

    fn spans_mut(&mut self) -> &mut Vec<Span<'static>> {
        &mut self.lines.last_mut().expect("a row is always open").spans
    }

    fn finish(self) -> Vec<Line<'static>> {
        self.lines
    }
}

/// One row of `text` in `style`, with no newlines kept.
fn styled_row(style: Style, text: impl Into<std::borrow::Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(style, text)])
}

/// The one column of padding the card box puts on either side of its content.
const CARD_INSET: usize = 1;

/// One card row laid out the way pi's `Box(1, 1, bg)` paints it: the card background behind every
/// cell of the row, an inset column in front of the text and the gap to `width` behind it. A span
/// keeps the foreground it sets and only takes the card background when it has none of its own, so
/// the card's plain notices sit on the same band as the rest of it. A row without text is a
/// full-width band.
fn card_row(mut line: Line<'static>, background: &str, width: usize) -> Line<'static> {
    let band = theme::bg(background);
    let used = text::line_width(&line);
    if used == 0 {
        return styled_row(band, " ".repeat(width));
    }
    for span in &mut line.spans {
        if span.style.bg.is_none_or(|color| color == Color::Reset) {
            span.style = span.style.patch(band);
        }
    }
    let fill = width.saturating_sub(used + CARD_INSET);
    if fill > 0 {
        line.spans.push(text::span(band, " ".repeat(fill)));
    }
    line.spans.insert(0, text::span(band, " "));
    line
}

fn muted_row(text: impl Into<std::borrow::Cow<'static, str>>) -> Line<'static> {
    styled_row(theme::fg("muted"), text)
}

/// A notice row in pi's warning colour: the full-output and truncation notices.
fn warning_row(text: impl Into<std::borrow::Cow<'static, str>>) -> Line<'static> {
    styled_row(theme::fg("warning"), text)
}

/// The output rows the card paints. A bash or read result records only how much output it dropped,
/// so the truncation notice counts the shown rows from the output itself.
fn output_shown_lines(detail: &ToolCallDetails) -> usize {
    detail
        .output
        .as_deref()
        .map_or(0, |output| output.lines().count())
}

/// pi's truncation line: `[Truncated: showing X of Y lines]`, or, when the byte limit produced the
/// cut, `[Truncated: X lines shown (<limit> limit)]`.
fn truncation_notice(truncation: &Value, shown_lines: usize) -> String {
    let field = |key: &str| truncation.get(key).and_then(Value::as_u64);
    let shown = field("outputLines").unwrap_or(shown_lines as u64);
    if truncation.get("truncatedBy").and_then(Value::as_str) == Some("bytes")
        && let Some(max_bytes) = field("maxBytes")
    {
        return format!(
            "[Truncated: {shown} lines shown ({} limit)]",
            format_size(max_bytes)
        );
    }
    field("totalLines")
        .or_else(|| field("originalLines"))
        .or_else(|| field("omittedLines").map(|omitted| shown + omitted))
        .map_or_else(
            || format!("[Truncated: {shown} lines shown]"),
            |total| format!("[Truncated: showing {shown} of {total} lines]"),
        )
}

/// pi's size format: `512B`, `50.0KB`, `1.5MB`.
fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(crate) fn collapsed_todo_list_preview(
    output: &str,
    style: Style,
) -> Option<(Vec<Line<'static>>, usize)> {
    const MAX_VISIBLE_ITEMS: usize = 5;

    let mut output_lines = output.lines();
    let heading = output_lines.next()?;
    if heading == "No TODO items." {
        return Some((vec![styled_row(style, sanitize_terminal_text(heading))], 0));
    }
    if !heading.starts_with("TODOs (") || !heading.ends_with(" completed):") {
        return None;
    }

    let mut preview = vec![styled_row(style, sanitize_terminal_text(heading))];
    let mut visible_items = 0;
    let mut omitted_items = 0;
    let mut include_details = false;
    for line in output_lines {
        if line.starts_with("- [") {
            if visible_items < MAX_VISIBLE_ITEMS {
                visible_items += 1;
                preview.push(styled_row(style, sanitize_terminal_text(line)));
                include_details = true;
            } else {
                omitted_items += 1;
                include_details = false;
            }
        } else if include_details {
            preview.push(styled_row(style, sanitize_terminal_text(line)));
        }
    }
    Some((preview, omitted_items))
}

pub(crate) fn collapsed_bash_preview(
    output: &str,
    width: usize,
    tool_details_key: &str,
    style: Style,
) -> (Vec<Line<'static>>, Option<String>) {
    const MAX_VISUAL_LINES: usize = 5;

    if output.is_empty() {
        return (Vec::new(), None);
    }
    let sanitized = output
        .lines()
        .map(sanitize_terminal_text)
        .collect::<Vec<_>>()
        .join("\n");
    let logical_rows = sanitized
        .split('\n')
        .map(|row| text::line(vec![text::span(Style::new(), row.to_owned())]))
        .collect::<Vec<_>>();
    let visual_lines = text::wrap_lines(&logical_rows, width);
    let omitted_lines = visual_lines.len().saturating_sub(MAX_VISUAL_LINES);
    let preview = visual_lines
        .into_iter()
        .skip(omitted_lines)
        .map(|line| {
            let text = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>();
            styled_row(style, text)
        })
        .collect::<Vec<_>>();
    let notice = (omitted_lines > 0)
        .then(|| format!("... ({omitted_lines} earlier lines, {tool_details_key} to expand)"));
    (preview, notice)
}

/// pi's preview hint: only the rows the collapsed card hides produce one.
fn more_lines_hint(hidden_lines: usize, tool_details_key: &str) -> String {
    format!("... ({hidden_lines} more lines, {tool_details_key} to expand)")
}

pub(crate) fn collapsed_search_preview(
    output: &str,
    max_lines: usize,
    tool_details_key: &str,
    style: Style,
) -> (Vec<Line<'static>>, Option<String>) {
    if output.is_empty() {
        return (Vec::new(), None);
    }
    let output_lines = output.lines().collect::<Vec<_>>();
    let preview = output_lines
        .iter()
        .take(max_lines)
        .map(|line| styled_row(style, sanitize_terminal_text(line)))
        .collect::<Vec<_>>();
    let omitted_lines = output_lines.len().saturating_sub(max_lines);
    let notice = (omitted_lines > 0).then(|| more_lines_hint(omitted_lines, tool_details_key));
    (preview, notice)
}

pub(crate) fn collapsed_write_preview(
    detail: &ToolCallDetails,
    tool_details_key: &str,
    style: Style,
) -> (Vec<Line<'static>>, Option<String>) {
    let Some(content) = detail.input.get("content").and_then(Value::as_str) else {
        return (Vec::new(), None);
    };
    if content.is_empty() {
        return (Vec::new(), None);
    }
    let mut lines = content.lines().collect::<Vec<_>>();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let total_lines = lines.len();
    let preview = lines
        .iter()
        .take(10)
        .map(|line| styled_row(style, sanitize_terminal_text(line)))
        .collect::<Vec<_>>();
    let remaining = total_lines.saturating_sub(preview.len());
    let notice = (remaining > 0).then(|| {
        format!("... ({remaining} more lines, {total_lines} total, {tool_details_key} to expand)")
    });
    (preview, notice)
}

pub(crate) fn collapsed_read_preview(
    output: &str,
    is_error: bool,
    tool_details_key: &str,
    style: Style,
) -> (Vec<Line<'static>>, Option<String>) {
    const MAX_ERROR_LINES: usize = 10;

    if !is_error || output.is_empty() {
        return (Vec::new(), None);
    }
    let output_lines = output.lines().collect::<Vec<_>>();
    let preview = output_lines
        .iter()
        .take(MAX_ERROR_LINES)
        .map(|line| styled_row(style, sanitize_terminal_text(line)))
        .collect::<Vec<_>>();
    let omitted_lines = output_lines.len().saturating_sub(MAX_ERROR_LINES);
    let notice = (omitted_lines > 0).then(|| more_lines_hint(omitted_lines, tool_details_key));
    (preview, notice)
}

pub(crate) fn render_tool_result_details(
    details: &Value,
    shown_lines: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(calls) = details.get("calls").and_then(Value::as_array) {
        let start = calls.len().saturating_sub(8);
        if start > 0 {
            lines.push(muted_row(format!("… {start} earlier call(s)")));
        }
        let mut total_cost = 0.0;
        let mut priced_calls = 0usize;
        for call in calls.iter().skip(start) {
            let status = call
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running");
            let (icon, color) = match status {
                "ok" => ("✓", "success"),
                "error" => ("✗", "error"),
                "cancelled" => ("⊘", "muted"),
                _ => ("…", "warning"),
            };
            let name = call.get("name").and_then(Value::as_str).unwrap_or("?");
            let args = call.get("args").and_then(Value::as_str).unwrap_or("");
            let duration = call
                .get("durationMs")
                .and_then(Value::as_u64)
                .map(|ms| format!(" · {ms} ms"))
                .unwrap_or_default();
            let cost = call.get("cost").and_then(Value::as_f64);
            if let Some(cost) = cost {
                total_cost += cost;
                priced_calls += 1;
            }
            let mut spans = vec![
                text::span(theme::fg(color), icon),
                text::plain(" "),
                text::span(theme::fg("toolTitle"), name.to_owned()),
            ];
            if !args.is_empty() {
                spans.push(text::plain(" "));
                spans.push(text::span(theme::fg("muted"), sanitize_single_line(args)));
            }
            if !duration.is_empty() {
                spans.push(text::plain(duration));
            }
            if let Some(cost) = cost {
                spans.push(text::span(theme::fg("dim"), format!(" · ${cost:.4}")));
            }
            lines.push(text::line(spans));
            if let Some(error) = call.get("error").and_then(Value::as_str) {
                for line in error.lines() {
                    lines.push(text::line(vec![
                        text::plain("    "),
                        text::span(theme::fg("error"), sanitize_terminal_text(line)),
                    ]));
                }
            }
        }
        if priced_calls > 1 {
            lines.push(muted_row(format!("Model calls: ${total_cost:.4}")));
        }
    }
    if let Some(path) = details.get("fullOutputPath").and_then(Value::as_str) {
        lines.push(warning_row(format!(
            "[Full output: {}]",
            sanitize_single_line(path)
        )));
    }
    if let Some(truncation) = details.get("truncation")
        && truncation
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        lines.push(warning_row(truncation_notice(truncation, shown_lines)));
        if let Some(full_output) = truncation.get("fullOutput") {
            if full_output
                .get("available")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                if let Some(path) = full_output.get("path").and_then(Value::as_str) {
                    lines.push(warning_row(format!(
                        "[Full output: {}]",
                        sanitize_single_line(path)
                    )));
                }
            } else if let Some(reason) = full_output.get("reason").and_then(Value::as_str) {
                lines.push(warning_row(format!(
                    "[Full output unavailable: {}]",
                    sanitize_single_line(reason)
                )));
            }
        }
    }

    if let Some(edit_diff) = details.get("editDiff") {
        let path = edit_diff.get("path").and_then(Value::as_str).unwrap_or("?");
        let replacements = edit_diff
            .get("replacementCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let added = edit_diff
            .get("addedLines")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let removed = edit_diff
            .get("removedLines")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        lines.push(text::line(vec![
            text::span(
                theme::fg("muted"),
                format!(
                    "[Edit: {} · {replacements} replacement(s) · ",
                    sanitize_single_line(path)
                ),
            ),
            text::span(theme::fg("toolDiffAdded"), format!("+{added}")),
            text::span(theme::fg("muted"), "/"),
            text::span(theme::fg("toolDiffRemoved"), format!("−{removed}")),
            text::span(theme::fg("muted"), " lines]"),
        ]));
        if let Some(diff) = edit_diff
            .get("diff")
            .or_else(|| details.get("diff"))
            .and_then(Value::as_str)
        {
            for line in diff.lines() {
                let sanitized = sanitize_terminal_text(line);
                let color = match line.as_bytes().first() {
                    Some(b'+') => "toolDiffAdded",
                    Some(b'-') => "toolDiffRemoved",
                    Some(b' ') => "toolDiffContext",
                    _ => "muted",
                };
                lines.push(text::line(vec![text::span(theme::fg(color), sanitized)]));
            }
        }
    }

    if lines.is_empty() && !details.as_object().is_some_and(serde_json::Map::is_empty) {
        let details = serde_json::to_string_pretty(details).unwrap_or_else(|_| "{}".to_owned());
        // The pretty JSON spans rows; the brackets stay around the whole blob.
        for row in format!("[Tool details: {}]", sanitize_terminal_text(&details)).split('\n') {
            lines.push(text::line(vec![text::plain(row.to_owned())]));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        AnsiStyleTracker, display_width, update_style_tracker_from_text,
        widgets::{equivalence::assert_same_rows, init_test_theme},
        wrap_text,
    };

    fn text_of(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn texts(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(text_of).collect()
    }

    /// The card rows with the box's trailing fill trimmed: the leading inset stays, so a row keeps
    /// the column the box adds in front of the text.
    fn card_texts(lines: &[Line<'_>]) -> Vec<String> {
        texts(lines)
            .into_iter()
            .map(|text| text.trim_end().to_owned())
            .collect()
    }

    #[test]
    fn tool_cards_paint_the_same_cells_as_the_ansi_builders() {
        init_test_theme();
        let mut cases = 0;
        for (label, detail) in fixtures() {
            for show_details in [false, true] {
                for focused in [false, true] {
                    for width in [40u16, 120] {
                        let lines = render(
                            &detail,
                            show_details,
                            focused,
                            usize::from(width),
                            None,
                            "Ctrl+O",
                        );
                        let legacy = legacy_rows(
                            &detail,
                            show_details,
                            focused,
                            usize::from(width),
                            None,
                            "Ctrl+O",
                        );
                        assert_same_rows(
                            &format!(
                                "{label} details {show_details} focused {focused} width {width}"
                            ),
                            &lines,
                            &legacy,
                            width,
                        );
                        cases += 1;
                    }
                }
            }
        }
        assert_eq!(cases, 184);
    }

    #[test]
    fn collapsed_bash_preview_keeps_last_five_logical_lines() {
        init_test_theme();
        let (preview, notice) =
            collapsed_bash_preview("1\n2\n3\n4\n5\n6\n7", 80, "Ctrl+O", theme::fg("toolOutput"));

        assert_eq!(texts(&preview), ["3", "4", "5", "6", "7"]);
        assert_eq!(
            notice.as_deref(),
            Some("... (2 earlier lines, Ctrl+O to expand)")
        );
    }

    #[test]
    fn collapsed_bash_preview_counts_wrapped_visual_lines() {
        init_test_theme();
        let (preview, notice) = collapsed_bash_preview(
            "abcdefghi\n2\n3\n4\n5\n6",
            4,
            "Ctrl+O",
            theme::fg("toolOutput"),
        );

        assert_eq!(texts(&preview), ["2", "3", "4", "5", "6"]);
        assert_eq!(
            notice.as_deref(),
            Some("... (3 earlier lines, Ctrl+O to expand)")
        );
    }

    #[test]
    fn collapsed_read_preview_hides_success_output() {
        init_test_theme();
        let (preview, notice) =
            collapsed_read_preview("line 1\nline 2", false, "Ctrl+O", theme::fg("toolOutput"));

        assert!(preview.is_empty());
        assert!(notice.is_none());
    }

    #[test]
    fn collapsed_read_preview_limits_errors_to_ten_lines() {
        init_test_theme();
        let output = (1..=12)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let (preview, notice) = collapsed_read_preview(&output, true, "Ctrl+O", theme::fg("error"));

        assert_eq!(
            texts(&preview),
            ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"]
        );
        assert_eq!(
            notice.as_deref(),
            Some("... (2 more lines, Ctrl+O to expand)")
        );
    }

    #[test]
    fn collapsed_search_preview_respects_pi_line_limits() {
        init_test_theme();
        let output = (1..=25)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let (preview, notice) =
            collapsed_search_preview(&output, 20, "Ctrl+O", theme::fg("toolOutput"));
        assert_eq!(preview.len(), 20);
        assert_eq!(text_of(&preview[0]), "1");
        assert_eq!(text_of(&preview[19]), "20");
        assert_eq!(
            notice.as_deref(),
            Some("... (5 more lines, Ctrl+O to expand)")
        );

        let (preview, notice) =
            collapsed_search_preview(&output, 15, "Ctrl+O", theme::fg("toolOutput"));
        assert_eq!(preview.len(), 15);
        assert_eq!(
            notice.as_deref(),
            Some("... (10 more lines, Ctrl+O to expand)")
        );
    }

    #[test]
    fn collapsed_write_preview_shows_first_ten_content_lines() {
        init_test_theme();
        let content = (1..=13)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n\n";
        let detail = tool_detail("write", json!({"path": "out.txt", "content": content}));
        let (preview, notice) = collapsed_write_preview(&detail, "Ctrl+O", theme::fg("toolOutput"));

        assert_eq!(preview.len(), 10);
        assert_eq!(text_of(&preview[0]), "1");
        assert_eq!(text_of(&preview[9]), "10");
        assert_eq!(
            notice.as_deref(),
            Some("... (3 more lines, 13 total, Ctrl+O to expand)")
        );
    }

    #[test]
    fn collapsed_bash_card_hints_only_the_lines_it_hides() {
        init_test_theme();
        let bash = |output: &str| {
            with_output(
                tool_detail("bash", json!({"command": "cargo test"})),
                output,
            )
        };

        let hidden = render(
            &bash("1\n2\n3\n4\n5\n6\n7\n8"),
            false,
            false,
            80,
            None,
            "Ctrl+O",
        );
        assert_eq!(
            card_texts(&hidden),
            [
                "",
                "   $ cargo test",
                " ... (3 earlier lines, Ctrl+O to expand)",
                " 4",
                " 5",
                " 6",
                " 7",
                " 8",
                "",
            ]
        );

        assert_eq!(
            display_width(&texts(&hidden)[2]),
            80,
            "the notice row is filled with the card background"
        );
        assert_eq!(hidden[2].spans[1].style.bg, theme::bg("toolSuccessBg").bg);

        let complete = render(&bash("1\n2\n3"), false, false, 80, None, "Ctrl+O");
        assert_eq!(
            card_texts(&complete),
            ["", "   $ cargo test", " 1", " 2", " 3", ""]
        );
    }

    #[test]
    fn collapsed_card_boxes_its_content_in_the_state_background() {
        init_test_theme();
        let bash = |output: &str| {
            with_output(
                tool_detail("bash", json!({"command": "cargo test"})),
                output,
            )
        };

        let mut finished = bash("ok");
        finished.duration_ms = Some(1234);
        let finished = render(&finished, false, false, 80, None, "Ctrl+O");
        assert_eq!(card_texts(&finished), ["", "   $ cargo test", " ok", ""]);
        assert_eq!(
            texts(&finished)
                .iter()
                .map(|row| display_width(row))
                .collect::<Vec<_>>(),
            [80, 80, 80, 80],
            "the blank rows and the content rows all fill the width"
        );
        assert_eq!(finished[0].spans[0].style.bg, theme::bg("toolSuccessBg").bg);
        assert_eq!(finished[3].spans[0].style.bg, theme::bg("toolSuccessBg").bg);
        assert_eq!(finished[1].spans[0].style.bg, theme::bg("toolSuccessBg").bg);

        let running_card = render(
            &running(bash("compiling")),
            false,
            false,
            80,
            None,
            "Ctrl+O",
        );
        let failed_card = render(&failed(bash("boom")), false, false, 80, None, "Ctrl+O");
        assert_eq!(
            running_card[0].spans[0].style.bg,
            theme::bg("toolPendingBg").bg
        );
        assert_eq!(
            failed_card[0].spans[0].style.bg,
            theme::bg("toolErrorBg").bg
        );
        for card in [&finished, &running_card, &failed_card] {
            let rows = card_texts(card);
            let status_word = |word: &str| rows.iter().any(|row| row.contains(word));
            assert!(
                !status_word("completed")
                    && !status_word("running")
                    && !status_word("failed")
                    && !status_word(" ms"),
                "the collapsed card carries no status word: {rows:?}"
            );
        }
    }

    #[test]
    fn expanded_card_fills_every_row_with_the_state_background() {
        init_test_theme();
        let mut expandable =
            with_output(tool_detail("bash", json!({"command": "cargo test"})), "ok");
        expandable.output_truncated = true;
        let lines = render(&expandable, true, false, 60, None, "Ctrl+O");

        let rows = card_texts(&lines);
        assert_eq!(rows[0], "   bash · completed · − Hide details");
        assert_eq!(display_width(&texts(&lines)[0]), 60);
        assert_eq!(rows[1], " Input:");
        assert_eq!(rows[5], " [tool result: bash]");
        assert_eq!(rows[7], " [Earlier live output omitted from this preview.]");
        assert_eq!(
            display_width(&texts(&lines)[7]),
            60,
            "a row without a background of its own is still filled with the card's"
        );
        assert_eq!(lines[7].spans[0].style.bg, theme::bg("toolSuccessBg").bg);
        assert_eq!(
            lines[7].spans[1].style.fg,
            theme::fg("muted").fg,
            "the notice keeps its muted foreground"
        );
        assert_eq!(
            lines[7].spans[1].style.bg,
            theme::bg("toolSuccessBg").bg,
            "the notice text sits on the card background"
        );
        assert_eq!(
            display_width(&texts(&lines)[8]),
            60,
            "the blank row that closes the card is a band too"
        );
    }

    #[test]
    fn tool_result_details_render_pis_truncation_and_full_output_notices() {
        init_test_theme();
        let line_limited = render_tool_result_details(
            &json!({"truncation": {"truncated": true, "omittedLines": 12}}),
            7,
        );
        assert_eq!(texts(&line_limited), ["[Truncated: showing 7 of 19 lines]"]);

        let byte_limited = render_tool_result_details(
            &json!({"truncation": {
                "truncated": true,
                "truncatedBy": "bytes",
                "outputLines": 100,
                "totalLines": 900,
                "maxBytes": 51200,
            }}),
            100,
        );
        assert_eq!(
            texts(&byte_limited),
            ["[Truncated: 100 lines shown (50.0KB limit)]"]
        );

        let full_output = render_tool_result_details(&json!({"fullOutputPath": "/tmp/out.log"}), 0);
        assert_eq!(texts(&full_output), ["[Full output: /tmp/out.log]"]);

        assert_eq!(line_limited[0].spans[0].style, theme::fg("warning"));
        assert_eq!(byte_limited[0].spans[0].style, theme::fg("warning"));
        assert_eq!(full_output[0].spans[0].style, theme::fg("warning"));
    }

    fn tool_detail(name: &str, input: Value) -> ToolCallDetails {
        ToolCallDetails {
            name: name.to_owned(),
            input,
            output: None,
            preview_details: None,
            result_details: None,
            finished: true,
            output_truncated: false,
            image_previews: Vec::new(),
            is_error: false,
            duration_ms: None,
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

    fn fixtures() -> Vec<(&'static str, ToolCallDetails)> {
        let numbered = |count: usize| {
            (1..=count)
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let mut duration = tool_detail("bash", json!({"command": "cargo test"}));
        duration.duration_ms = Some(1234);
        let mut truncated = tool_detail("bash", json!({"command": "cargo test"}));
        truncated.output_truncated = true;
        let mut truncated = with_output(truncated, "tail one\ntail two");
        truncated.preview_details =
            Some(json!({"truncation": {"truncated": true, "omittedBytes": 4096}}));
        let mut todo = tool_detail("todo", json!({"action": "list"}));
        todo.output = Some(
            "TODOs (2/7 completed):\n- [x] 1. Done item\n  details for one\n- [ ] 2. Second item\n- [ ] 3. Third item\n- [ ] 4. Fourth item\n- [ ] 5. Fifth item\n- [ ] 6. Sixth item\n- [ ] 7. Seventh item"
                .to_owned(),
        );
        let mut todo_empty = tool_detail("todo", json!({"action": "list"}));
        todo_empty.output = Some("No TODO items.".to_owned());
        let edit_diff = json!({
            "editDiff": {
                "path": "src/lib.rs",
                "replacementCount": 1,
                "addedLines": 2,
                "removedLines": 1,
                "diff": " context row\n-removed row\n+added row\n+another added row"
            }
        });
        let mut edit = tool_detail(
            "edit",
            json!({"path": "src/lib.rs", "oldText": "a", "newText": "b"}),
        );
        edit.preview_details = Some(edit_diff.clone());
        let mut edit_expanded = tool_detail(
            "edit",
            json!({
                "path": "src/lib.rs",
                "edits": [{"oldText": "a", "newText": "b"}, {"oldText": "c", "newText": "d"}]
            }),
        );
        edit_expanded.preview_details = Some(edit_diff);
        let mut calls = tool_detail("mcp", json!({"tool": "search"}));
        calls.result_details = Some(json!({
            "calls": [
                {"status": "ok", "name": "search", "args": "{\"query\":\"x\"}", "durationMs": 12, "cost": 0.0012},
                {"status": "error", "name": "fetch", "error": "boom\nsecond error row"},
                {"status": "cancelled", "name": "plan"},
                {"status": "running", "name": "summarise", "args": "{}"}
            ],
            "fullOutputPath": "/tmp/tool-output.log",
            "truncation": {
                "truncated": true,
                "omittedBytes": 2048,
                "omittedLines": 12,
                "fullOutput": {"available": true, "path": "/tmp/full.log"}
            }
        }));
        let mut unavailable = tool_detail("mcp", json!({"tool": "search"}));
        unavailable.result_details = Some(json!({
            "truncation": {
                "truncated": true,
                "fullOutput": {"available": false, "reason": "too large"}
            }
        }));
        let mut unknown_details = tool_detail("custom", json!({"query": "hello"}));
        unknown_details.preview_details = Some(json!({"unknown": {"nested": [1, 2, 3]}}));
        let mut images = tool_detail("read", json!({"path": "chart.png"}));
        images.image_previews = vec![
            text::from_ansi(
                "\x1b[38;2;255;0;0;48;2;0;0;255m▀\x1b[38;2;10;20;30;48;2;40;50;60m▀\x1b[0m\n\x1b[38;2;1;2;3;49m▀\x1b[0m\n",
            ),
            text::raw_rows("[Additional image previews omitted (limit: 4 per tool result).]"),
        ];
        let mut expandable = tool_detail(
            "bash",
            json!({"command": "cargo test", "env": {"RUST_LOG": "debug"}, "timeout": 60}),
        );
        expandable.output = Some("running 3 tests\nok\nok\nok\ntest result: ok".to_owned());
        expandable.duration_ms = Some(987);

        vec![
            (
                "bash collapsed",
                with_output(
                    tool_detail("bash", json!({"command": "cargo test"})),
                    "1\n2\n3\n4",
                ),
            ),
            (
                "bash running",
                running(with_output(
                    tool_detail("bash", json!({"command": "cargo test"})),
                    "compiling\nlinking",
                )),
            ),
            (
                "bash failed",
                failed(with_output(
                    tool_detail("bash", json!({"command": "cargo test"})),
                    "error: something failed\n  --> src/main.rs:1:1",
                )),
            ),
            ("bash duration", with_output(duration, "1\n2\n3")),
            (
                "bash earlier lines notice",
                with_output(
                    tool_detail("bash", json!({"command": "make"})),
                    &numbered(9),
                ),
            ),
            ("bash truncated output", truncated),
            (
                "read collapsed",
                with_output(
                    tool_detail(
                        "read",
                        json!({"path": "src/lib.rs", "offset": 10, "limit": 5}),
                    ),
                    "line 1\nline 2",
                ),
            ),
            (
                "read failed",
                failed(with_output(
                    tool_detail("read", json!({"path": "missing.rs"})),
                    &numbered(12),
                )),
            ),
            (
                "grep collapsed",
                with_output(
                    tool_detail(
                        "grep",
                        json!({"pattern": "fn main", "path": "crates", "glob": "*.rs", "limit": 10}),
                    ),
                    &numbered(25),
                ),
            ),
            (
                "find collapsed",
                with_output(
                    tool_detail(
                        "find",
                        json!({"pattern": "*.rs", "path": "src", "limit": 20}),
                    ),
                    &numbered(22),
                ),
            ),
            (
                "ls collapsed",
                with_output(
                    tool_detail("ls", json!({"path": "docs"})),
                    "a.md\nb.md\nc.md",
                ),
            ),
            (
                "write collapsed",
                with_output(
                    tool_detail("write", json!({"path": "out.txt", "content": numbered(13)})),
                    "wrote out.txt",
                ),
            ),
            (
                "write failed",
                failed(with_output(
                    tool_detail("write", json!({"path": "out.txt", "content": numbered(3)})),
                    "permission denied\nsecond row",
                )),
            ),
            ("edit diff preview", with_output(edit, "")),
            ("edit expanded args", edit_expanded),
            ("todo list preview", todo),
            ("todo list empty", todo_empty),
            (
                "generic tool preview",
                with_output(tool_detail("custom", json!({"query": "x"})), &numbered(5)),
            ),
            ("expanded json args", expandable),
            ("model call details", calls),
            ("full output unavailable", unavailable),
            ("unknown details fallback", unknown_details),
            ("image preview lines", images),
        ]
    }

    /// The ANSI collapsed previews these rows replaced, frozen as the oracle reference.
    fn legacy_collapsed_todo_list_preview(output: &str) -> Option<(Vec<&str>, usize)> {
        const MAX_VISIBLE_ITEMS: usize = 5;

        let mut output_lines = output.lines();
        let heading = output_lines.next()?;
        if heading == "No TODO items." {
            return Some((vec![heading], 0));
        }
        if !heading.starts_with("TODOs (") || !heading.ends_with(" completed):") {
            return None;
        }

        let mut preview = vec![heading];
        let mut visible_items = 0;
        let mut omitted_items = 0;
        let mut include_details = false;
        for line in output_lines {
            if line.starts_with("- [") {
                if visible_items < MAX_VISIBLE_ITEMS {
                    visible_items += 1;
                    preview.push(line);
                    include_details = true;
                } else {
                    omitted_items += 1;
                    include_details = false;
                }
            } else if include_details {
                preview.push(line);
            }
        }
        Some((preview, omitted_items))
    }

    fn legacy_collapsed_bash_preview(
        output: &str,
        width: usize,
        tool_details_key: &str,
    ) -> (Vec<String>, Option<String>) {
        const MAX_VISUAL_LINES: usize = 5;

        if output.is_empty() {
            return (Vec::new(), None);
        }
        let sanitized = output
            .lines()
            .map(sanitize_terminal_text)
            .collect::<Vec<_>>()
            .join("\n");
        let visual_lines = wrap_text(&sanitized, width);
        let omitted_lines = visual_lines.len().saturating_sub(MAX_VISUAL_LINES);
        let preview = visual_lines
            .into_iter()
            .skip(omitted_lines)
            .collect::<Vec<_>>();
        let notice = (omitted_lines > 0)
            .then(|| format!("... ({omitted_lines} earlier lines, {tool_details_key} to expand)"));
        (preview, notice)
    }

    fn legacy_more_lines_hint(hidden_lines: usize, tool_details_key: &str) -> String {
        format!("... ({hidden_lines} more lines, {tool_details_key} to expand)")
    }

    fn legacy_collapsed_search_preview(
        output: &str,
        max_lines: usize,
        tool_details_key: &str,
    ) -> (Vec<String>, Option<String>) {
        if output.is_empty() {
            return (Vec::new(), None);
        }
        let output_lines = output.lines().collect::<Vec<_>>();
        let preview = output_lines
            .iter()
            .take(max_lines)
            .map(|line| sanitize_terminal_text(line))
            .collect::<Vec<_>>();
        let omitted_lines = output_lines.len().saturating_sub(max_lines);
        let notice =
            (omitted_lines > 0).then(|| legacy_more_lines_hint(omitted_lines, tool_details_key));
        (preview, notice)
    }

    fn legacy_collapsed_write_preview(
        detail: &ToolCallDetails,
        tool_details_key: &str,
    ) -> (Vec<String>, Option<String>) {
        let Some(content) = detail.input.get("content").and_then(Value::as_str) else {
            return (Vec::new(), None);
        };
        if content.is_empty() {
            return (Vec::new(), None);
        }
        let mut lines = content.lines().collect::<Vec<_>>();
        while lines.last().is_some_and(|line| line.is_empty()) {
            lines.pop();
        }
        let total_lines = lines.len();
        let preview = lines
            .iter()
            .take(10)
            .map(|line| sanitize_terminal_text(line))
            .collect::<Vec<_>>();
        let remaining = total_lines.saturating_sub(preview.len());
        let notice = (remaining > 0).then(|| {
            format!(
                "... ({remaining} more lines, {total_lines} total, {tool_details_key} to expand)"
            )
        });
        (preview, notice)
    }

    fn legacy_collapsed_read_preview(
        output: &str,
        is_error: bool,
        tool_details_key: &str,
    ) -> (Vec<String>, Option<String>) {
        const MAX_ERROR_LINES: usize = 10;

        if !is_error || output.is_empty() {
            return (Vec::new(), None);
        }
        let output_lines = output.lines().collect::<Vec<_>>();
        let preview = output_lines
            .iter()
            .take(MAX_ERROR_LINES)
            .map(|line| sanitize_terminal_text(line))
            .collect::<Vec<_>>();
        let omitted_lines = output_lines.len().saturating_sub(MAX_ERROR_LINES);
        let notice =
            (omitted_lines > 0).then(|| legacy_more_lines_hint(omitted_lines, tool_details_key));
        (preview, notice)
    }

    /// The rows the ANSI path paints: the frozen builder's rows, each carrying the SGR state in
    /// force where it starts, the way the transcript pipeline prefixes a continued row.
    fn legacy_rows(
        detail: &ToolCallDetails,
        show_details: bool,
        focused: bool,
        width: usize,
        workspace_root: Option<&Path>,
        tool_details_key: &str,
    ) -> Vec<String> {
        let rendered = legacy_render_tool_call_details(
            detail,
            show_details,
            focused,
            width,
            workspace_root,
            tool_details_key,
        );
        let mut tracker = AnsiStyleTracker::default();
        let mut rows = Vec::new();
        for row in rendered.split('\n') {
            rows.push(format!("{}{row}", tracker.active_codes()));
            update_style_tracker_from_text(row, &mut tracker);
        }
        rows
    }

    fn legacy_render_tool_call_details(
        detail: &ToolCallDetails,
        show_details: bool,
        focused: bool,
        width: usize,
        workspace_root: Option<&Path>,
        tool_details_key: &str,
    ) -> String {
        let (status, status_color, background) = match (detail.finished, detail.is_error) {
            (false, _) => ("running", "warning", "toolPendingBg"),
            (true, true) => ("failed", "error", "toolErrorBg"),
            (true, false) => ("completed", "success", "toolSuccessBg"),
        };
        let duration = detail
            .duration_ms
            .map(|duration| format!(" · {duration} ms"))
            .unwrap_or_default();
        if !show_details {
            let output_preview = detail.output.as_deref().unwrap_or_default();
            let output_lines = output_preview.lines().collect::<Vec<_>>();
            let remaining_lines = output_lines.len().saturating_sub(3);
            let generic_preview_lines = output_lines
                .iter()
                .take(3)
                .map(|line| (*line).to_owned())
                .collect::<Vec<_>>();
            let is_todo_list = detail.name == "todo"
                && detail.input.get("action").and_then(Value::as_str) == Some("list");
            let (preview_start_notice, preview_lines, more_notice) = if is_todo_list {
                if let Some((preview, omitted_items)) =
                    legacy_collapsed_todo_list_preview(output_preview)
                {
                    let more_notice =
                        (omitted_items > 0).then(|| format!("… {omitted_items} more TODO item(s)"));
                    (
                        None,
                        preview.into_iter().map(str::to_owned).collect(),
                        more_notice,
                    )
                } else {
                    let more_notice = (remaining_lines > 0)
                        .then(|| legacy_more_lines_hint(remaining_lines, tool_details_key));
                    (None, generic_preview_lines, more_notice)
                }
            } else if detail.name == "bash" {
                let (preview, omitted_notice) =
                    legacy_collapsed_bash_preview(output_preview, width, tool_details_key);
                (omitted_notice, preview, None)
            } else if detail.name == "read" {
                let (preview, omitted_notice) = legacy_collapsed_read_preview(
                    output_preview,
                    detail.is_error,
                    tool_details_key,
                );
                (None, preview, omitted_notice)
            } else if detail.name == "find" {
                let (preview, omitted_notice) =
                    legacy_collapsed_search_preview(output_preview, 20, tool_details_key);
                (None, preview, omitted_notice)
            } else if detail.name == "grep" {
                let (preview, omitted_notice) =
                    legacy_collapsed_search_preview(output_preview, 15, tool_details_key);
                (None, preview, omitted_notice)
            } else if detail.name == "ls" {
                let (preview, omitted_notice) =
                    legacy_collapsed_search_preview(output_preview, 20, tool_details_key);
                (None, preview, omitted_notice)
            } else if detail.name == "write" {
                let (preview, omitted_notice) =
                    legacy_collapsed_write_preview(detail, tool_details_key);
                (None, preview, omitted_notice)
            } else {
                let more_notice = (remaining_lines > 0)
                    .then(|| legacy_more_lines_hint(remaining_lines, tool_details_key));
                (None, generic_preview_lines, more_notice)
            };
            let title = format!(
                "{}{}",
                if focused { "› " } else { "  " },
                tool_call_summary(detail, workspace_root)
            );
            // The collapsed card is pi's `Box(1, 1, bg)`: a full-width blank row on either side
            // and every content row inset and filled to the width.
            let mut rows = vec![legacy_blank_row(background, width)];
            rows.push(legacy_band_row(
                &theme::styled(Some("toolTitle"), Some(background), &title),
                background,
                width,
            ));
            if let Some(preview_start_notice) = preview_start_notice {
                rows.push(legacy_band_row(
                    &theme::styled(Some("muted"), Some(background), &preview_start_notice),
                    background,
                    width,
                ));
            }
            if !preview_lines.is_empty() {
                let output_color = if detail.is_error {
                    "error"
                } else {
                    "toolOutput"
                };
                rows.extend(preview_lines.iter().map(|line| {
                    legacy_band_row(
                        &theme::styled(
                            Some(output_color),
                            Some(background),
                            &sanitize_terminal_text(line),
                        ),
                        background,
                        width,
                    )
                }));
                if let Some(more_notice) = more_notice {
                    rows.push(legacy_band_row(
                        &theme::styled(Some("muted"), Some(background), &more_notice),
                        background,
                        width,
                    ));
                }
            }
            if detail.name == "write"
                && detail.is_error
                && let Some(output) = detail.output.as_deref().filter(|output| !output.is_empty())
            {
                let (preview, notice) =
                    legacy_collapsed_search_preview(output, 10, tool_details_key);
                rows.extend(preview.iter().map(|line| {
                    legacy_band_row(
                        &theme::styled(Some("error"), Some(background), line),
                        background,
                        width,
                    )
                }));
                if let Some(notice) = notice {
                    rows.push(legacy_band_row(
                        &theme::styled(Some("muted"), Some(background), &notice),
                        background,
                        width,
                    ));
                }
            }
            if detail.output_truncated {
                rows.push(legacy_band_row(
                    &theme::styled(
                        Some("muted"),
                        Some(background),
                        "… earlier live output omitted",
                    ),
                    background,
                    width,
                ));
            }
            if let Some(preview_details) = detail.preview_details.as_ref() {
                rows.extend(legacy_render_tool_result_details(
                    preview_details,
                    legacy_shown_lines(detail),
                    background,
                    width,
                ));
            }
            rows.push(legacy_blank_row(background, width));
            return rows.join("\n");
        }

        let input = serde_json::to_string_pretty(&detail.input).unwrap_or_else(|_| "{}".to_owned());
        let title = format!(
            "{}{}",
            if focused { "› " } else { "  " },
            sanitize_single_line(&detail.name)
        );
        let mut expanded = format!(
            "{}\n{}\n{}\n",
            legacy_band_row(
                &format!(
                    "{}{}",
                    theme::styled(Some("toolTitle"), Some(background), &title),
                    theme::styled(
                        Some(status_color),
                        Some(background),
                        &format!(" · {status}{duration} · − Hide details")
                    )
                ),
                background,
                width,
            ),
            legacy_band_row(
                &theme::styled(Some("muted"), Some(background), "Input:"),
                background,
                width,
            ),
            legacy_band_rows(
                &sanitize_terminal_text(&input),
                "toolOutput",
                background,
                width,
            ),
        );
        if let Some(output) = detail.output.as_deref() {
            let label = if detail.is_error {
                "tool error"
            } else {
                "tool result"
            };
            let label_color = if detail.is_error { "error" } else { "success" };
            expanded.push_str(&format!(
                "{}\n{}\n",
                legacy_band_row(
                    &theme::styled(
                        Some(label_color),
                        Some(background),
                        &format!(
                            "[{label}: {}{duration}]",
                            sanitize_single_line(&detail.name)
                        )
                    ),
                    background,
                    width,
                ),
                legacy_band_rows(
                    &sanitize_terminal_text(output),
                    if detail.is_error {
                        "error"
                    } else {
                        "toolOutput"
                    },
                    background,
                    width,
                )
            ));
        }
        if let Some(result_details) = detail.result_details.as_ref() {
            for line in legacy_render_tool_result_details(
                result_details,
                legacy_shown_lines(detail),
                background,
                width,
            ) {
                expanded.push_str(&line);
                expanded.push('\n');
            }
        }
        if let Some(preview_details) = detail.preview_details.as_ref() {
            for line in legacy_render_tool_result_details(
                preview_details,
                legacy_shown_lines(detail),
                background,
                width,
            ) {
                expanded.push_str(&line);
                expanded.push('\n');
            }
        }
        if detail.output_truncated {
            expanded.push_str(&legacy_band_row(
                &theme::styled(
                    Some("muted"),
                    Some(background),
                    "[Earlier live output omitted from this preview.]",
                ),
                background,
                width,
            ));
            expanded.push('\n');
        }
        for image_preview in &detail.image_previews {
            for (index, row) in image_preview.iter().enumerate() {
                if index > 0 {
                    expanded.push('\n');
                }
                expanded.push_str(&text::to_ansi(&[card_row(row.clone(), background, width)]));
            }
            if !image_preview.last().is_some_and(text::is_blank_row) {
                expanded.push('\n');
            }
        }
        expanded
    }

    /// The full-width blank row the card box paints on either side of a collapsed card.
    fn legacy_blank_row(background: &str, width: usize) -> String {
        theme::background(background, &" ".repeat(width))
    }

    /// One backgrounded card row: the inset column, the styled `row`, and the fill to `width` in
    /// the card background. A row without text is a full-width band.
    fn legacy_band_row(row: &str, background: &str, width: usize) -> String {
        let used = display_width(row);
        if used == 0 {
            return legacy_blank_row(background, width);
        }
        let fill = width.saturating_sub(used + 1);
        format!(
            "{}{row}{}",
            theme::background(background, " "),
            if fill > 0 {
                theme::background(background, &" ".repeat(fill))
            } else {
                String::new()
            }
        )
    }

    /// The rows of `text`, each styled in `foreground`/`background` and boxed as a card row.
    fn legacy_band_rows(text: &str, foreground: &str, background: &str, width: usize) -> String {
        text.split('\n')
            .map(|row| {
                legacy_band_row(
                    &theme::styled(Some(foreground), Some(background), row),
                    background,
                    width,
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn legacy_shown_lines(detail: &ToolCallDetails) -> usize {
        detail
            .output
            .as_deref()
            .map_or(0, |output| output.lines().count())
    }

    fn legacy_truncation_notice(truncation: &Value, shown_lines: usize) -> String {
        let field = |key: &str| truncation.get(key).and_then(Value::as_u64);
        let shown = field("outputLines").unwrap_or(shown_lines as u64);
        if truncation.get("truncatedBy").and_then(Value::as_str) == Some("bytes")
            && let Some(max_bytes) = field("maxBytes")
        {
            return format!(
                "[Truncated: {shown} lines shown ({} limit)]",
                format_size(max_bytes)
            );
        }
        field("totalLines")
            .or_else(|| field("originalLines"))
            .or_else(|| field("omittedLines").map(|omitted| shown + omitted))
            .map_or_else(
                || format!("[Truncated: {shown} lines shown]"),
                |total| format!("[Truncated: showing {shown} of {total} lines]"),
            )
    }

    fn legacy_render_tool_result_details(
        details: &Value,
        shown_lines: usize,
        background: &str,
        width: usize,
    ) -> Vec<String> {
        // Every run of a details row sits on the card background, and every row is boxed as a card
        // row, the way pi's `Box(1, 1, bg)` paints them.
        let run = |foreground: Option<&str>, text: &str| {
            theme::styled(foreground, Some(background), text)
        };
        let mut rows = Vec::new();
        if let Some(calls) = details.get("calls").and_then(Value::as_array) {
            let start = calls.len().saturating_sub(8);
            if start > 0 {
                rows.push(run(Some("muted"), &format!("… {start} earlier call(s)")));
            }
            let mut total_cost = 0.0;
            let mut priced_calls = 0usize;
            for call in calls.iter().skip(start) {
                let status = call
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("running");
                let (icon, color) = match status {
                    "ok" => ("✓", "success"),
                    "error" => ("✗", "error"),
                    "cancelled" => ("⊘", "muted"),
                    _ => ("…", "warning"),
                };
                let name = call.get("name").and_then(Value::as_str).unwrap_or("?");
                let args = call.get("args").and_then(Value::as_str).unwrap_or("");
                let duration = call
                    .get("durationMs")
                    .and_then(Value::as_u64)
                    .map(|ms| format!(" · {ms} ms"))
                    .unwrap_or_default();
                let cost = call.get("cost").and_then(Value::as_f64);
                if let Some(cost) = cost {
                    total_cost += cost;
                    priced_calls += 1;
                }
                let mut line = format!(
                    "{}{}{}{}{}",
                    run(Some(color), icon),
                    run(None, " "),
                    run(Some("toolTitle"), name),
                    if args.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "{}{}",
                            run(None, " "),
                            run(Some("muted"), &sanitize_single_line(args))
                        )
                    },
                    run(None, &duration),
                );
                if let Some(cost) = cost {
                    line.push_str(&run(Some("dim"), &format!(" · ${cost:.4}")));
                }
                rows.push(line);
                if let Some(error) = call.get("error").and_then(Value::as_str) {
                    for line in error.lines() {
                        rows.push(format!(
                            "{}{}",
                            run(None, "    "),
                            run(Some("error"), &sanitize_terminal_text(line))
                        ));
                    }
                }
            }
            if priced_calls > 1 {
                rows.push(run(
                    Some("muted"),
                    &format!("Model calls: ${total_cost:.4}"),
                ));
            }
        }
        if let Some(path) = details.get("fullOutputPath").and_then(Value::as_str) {
            rows.push(run(
                Some("warning"),
                &format!("[Full output: {}]", sanitize_single_line(path)),
            ));
        }
        if let Some(truncation) = details.get("truncation")
            && truncation
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            rows.push(run(
                Some("warning"),
                &legacy_truncation_notice(truncation, shown_lines),
            ));
            if let Some(full_output) = truncation.get("fullOutput") {
                if full_output
                    .get("available")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    if let Some(path) = full_output.get("path").and_then(Value::as_str) {
                        rows.push(run(
                            Some("warning"),
                            &format!("[Full output: {}]", sanitize_single_line(path)),
                        ));
                    }
                } else if let Some(reason) = full_output.get("reason").and_then(Value::as_str) {
                    rows.push(run(
                        Some("warning"),
                        &format!(
                            "[Full output unavailable: {}]",
                            sanitize_single_line(reason)
                        ),
                    ));
                }
            }
        }

        if let Some(edit_diff) = details.get("editDiff") {
            let path = edit_diff.get("path").and_then(Value::as_str).unwrap_or("?");
            let replacements = edit_diff
                .get("replacementCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let added = edit_diff
                .get("addedLines")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let removed = edit_diff
                .get("removedLines")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            rows.push(format!(
                "{}{}{}{}{}",
                run(
                    Some("muted"),
                    &format!(
                        "[Edit: {} · {replacements} replacement(s) · ",
                        sanitize_single_line(path)
                    )
                ),
                run(Some("toolDiffAdded"), &format!("+{added}")),
                run(Some("muted"), "/"),
                run(Some("toolDiffRemoved"), &format!("−{removed}")),
                run(Some("muted"), " lines]")
            ));
            if let Some(diff) = edit_diff
                .get("diff")
                .or_else(|| details.get("diff"))
                .and_then(Value::as_str)
            {
                for line in diff.lines() {
                    let sanitized = sanitize_terminal_text(line);
                    let color = match line.as_bytes().first() {
                        Some(b'+') => "toolDiffAdded",
                        Some(b'-') => "toolDiffRemoved",
                        Some(b' ') => "toolDiffContext",
                        _ => "muted",
                    };
                    rows.push(run(Some(color), &sanitized));
                }
            }
        }

        if rows.is_empty() && !details.as_object().is_some_and(serde_json::Map::is_empty) {
            let details = serde_json::to_string_pretty(details).unwrap_or_else(|_| "{}".to_owned());
            // The pretty JSON spans rows; the brackets stay around the whole blob.
            for row in format!("[Tool details: {}]", sanitize_terminal_text(&details)).split('\n') {
                rows.push(run(None, row));
            }
        }
        rows.into_iter()
            .map(|row| legacy_band_row(&row, background, width))
            .collect()
    }
}
