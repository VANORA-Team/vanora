//! Tool result metadata, truncation notices, and edit diffs.

use ratatui::text::Line;
use serde_json::Value;

use crate::{ToolCallDetails, sanitize_single_line, sanitize_terminal_text, theme, widgets::text};

use super::{muted_row, styled_row};

/// A notice row in pi's warning colour: the full-output and truncation notices.
fn warning_row(text: impl Into<std::borrow::Cow<'static, str>>) -> Line<'static> {
    styled_row(theme::fg("warning"), text)
}

/// The output rows the card paints. A bash or read result records only how much output it dropped,
/// so the truncation notice counts the shown rows from the output itself.
pub(super) fn output_shown_lines(detail: &ToolCallDetails) -> usize {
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

/// The warning lines below a tool result: pi merges the full-output path and the truncation into
/// one `[Full output: path. Truncated: …]` line instead of stacking two notices.
fn tool_output_notices(details: &Value, shown_lines: usize) -> Vec<String> {
    let truncation = details.get("truncation").filter(|truncation| {
        truncation
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
    let truncation_text = truncation.map(|truncation| {
        truncation_notice(truncation, shown_lines)
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned()
    });
    let explicit_path = details.get("fullOutputPath").and_then(Value::as_str);
    let truncation_path = truncation
        .and_then(|truncation| truncation.get("fullOutput"))
        .filter(|full_output| {
            full_output
                .get("available")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .and_then(|full_output| full_output.get("path"))
        .and_then(Value::as_str);
    let mut notices = Vec::new();
    if let Some(path) = explicit_path.or(truncation_path) {
        let path = sanitize_single_line(path);
        notices.push(match truncation_text.as_deref() {
            Some(notice) => format!("[Full output: {path}. {notice}]"),
            None => format!("[Full output: {path}]"),
        });
    } else if let Some(notice) = truncation_text {
        notices.push(format!("[{notice}]"));
    }
    let explicit_error = details.get("fullOutputError").and_then(Value::as_str);
    if explicit_path.is_none()
        && truncation_path.is_none()
        && let Some(reason) = explicit_error.or_else(|| {
            truncation
                .and_then(|truncation| truncation.get("fullOutput"))
                .filter(|full_output| {
                    !full_output
                        .get("available")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
                .and_then(|full_output| full_output.get("reason"))
                .and_then(Value::as_str)
        })
    {
        notices.push(format!(
            "[Full output unavailable: {}]",
            sanitize_single_line(reason)
        ));
    }
    notices
}

/// The rows of an `apply_patch` result: one header, then each file's marker and diff.
///
/// One card shows every file the patch changed, so the header states the totals
/// and each file keeps its own marker (`A`, `M`, `D`) and moved-to note.
fn patch_detail_rows(files: &[Value]) -> Vec<Line<'static>> {
    let sum = |field: &str| -> u64 {
        files
            .iter()
            .filter_map(|file| file.get(field).and_then(Value::as_u64))
            .sum()
    };
    let added = sum("addedLines");
    let removed = sum("removedLines");
    let mut lines = vec![text::line(vec![
        text::span(
            theme::fg("muted"),
            format!("[Patch: {} file(s) · ", files.len()),
        ),
        text::span(theme::fg("toolDiffAdded"), format!("+{added}")),
        text::span(theme::fg("muted"), "/"),
        text::span(theme::fg("toolDiffRemoved"), format!("−{removed}")),
        text::span(theme::fg("muted"), " lines]"),
    ])];
    for file in files {
        let path = file.get("path").and_then(Value::as_str).unwrap_or("?");
        let (marker, token) = match file.get("action").and_then(Value::as_str) {
            Some("added") => ("A", "toolDiffAdded"),
            Some("deleted") => ("D", "toolDiffRemoved"),
            _ => ("M", "accent"),
        };
        let mut label = format!("{marker} {}", sanitize_single_line(path));
        if let Some(target) = file.get("movedTo").and_then(Value::as_str) {
            label.push_str(&format!(" → {}", sanitize_single_line(target)));
        }
        lines.push(text::line(vec![text::span(theme::fg(token), label)]));
        if let Some(diff) = file.get("diff").and_then(Value::as_str) {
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
    lines
}

/// pi's size format: `512B`, `50.0KB`, `1.5MB`.
pub(crate) fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(super) fn render_tool_result_details(
    details: &Value,
    shown_lines: usize,
) -> Vec<Line<'static>> {
    tool_result_detail_rows(details, shown_lines, true)
}

/// The rows a details value paints. `raw_fallback` lets a value without a known shape print as
/// pretty JSON; a collapsed card passes `false`, so it never shows the raw dump.
pub(super) fn tool_result_detail_rows(
    details: &Value,
    shown_lines: usize,
    raw_fallback: bool,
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
    for notice in tool_output_notices(details, shown_lines) {
        lines.push(warning_row(notice));
    }

    if let Some(files) = details
        .get("files")
        .and_then(Value::as_array)
        .filter(|files| !files.is_empty())
    {
        lines.extend(patch_detail_rows(files));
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

    if raw_fallback && lines.is_empty() {
        const INTERNAL_DETAIL_KEYS: [&str; 11] = [
            "sessionId",
            "status",
            "exitCode",
            "timedOut",
            "completionNotification",
            "taskId",
            "run_id",
            "steps",
            "truncation",
            "fullOutputPath",
            "fullOutputError",
        ];
        let fallback_value = match details.as_object() {
            Some(map) => {
                let filtered = map
                    .iter()
                    .filter(|(key, _)| !INTERNAL_DETAIL_KEYS.contains(&key.as_str()))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<serde_json::Map<_, _>>();
                (!filtered.is_empty()).then_some(Value::Object(filtered))
            }
            None => Some(details.clone()),
        };
        if let Some(fallback_value) = fallback_value {
            let details =
                serde_json::to_string_pretty(&fallback_value).unwrap_or_else(|_| "{}".to_owned());
            // The pretty JSON spans rows; the brackets stay around the whole blob.
            for row in format!("[Tool details: {}]", sanitize_terminal_text(&details)).split('\n') {
                lines.push(text::line(vec![text::plain(row.to_owned())]));
            }
        }
    }
    lines
}
