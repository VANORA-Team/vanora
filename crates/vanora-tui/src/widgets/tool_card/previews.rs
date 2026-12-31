//! Tool-card previews for files, shell output, search results, and checklists.

use std::path::Path;

use ratatui::{
    style::{Modifier, Style},
    text::Line,
};
use serde_json::Value;

use crate::{
    TodoStatus, ToolCallDetails, format_unix_ms, history_search, sanitize_single_line,
    sanitize_terminal_text, theme,
    widgets::{markdown, plan, status_line::truncate_right, text},
};
use vanora_core::runtime::{SessionSearchHit, SessionSearchRole};
use vanora_tui_sdk::diff::{self, DiffStyle};

use super::{details::format_size, muted_row, styled_row};

/// The expanded read body: every output row, highlighted like the collapsed error preview, with
/// any trailing read continuation notice kept muted instead of syntax-highlighted.
pub(super) fn expanded_read_lines(
    output: &str,
    path: Option<&str>,
    style: Style,
) -> Vec<Line<'static>> {
    let language = path.and_then(read_preview_language);
    let mut in_block_comment = false;
    let (body, notice) = split_read_continuation_notice(output);
    let mut highlight_row = |line: &str| {
        let sanitized = sanitize_terminal_text(line);
        match &language {
            Some(language) => text::line(markdown::highlight_tool_line(
                language,
                &sanitized,
                &mut in_block_comment,
            )),
            None => styled_row(style, sanitized),
        }
    };
    let mut lines: Vec<Line<'static>> = if notice.is_some() {
        if body.is_empty() {
            Vec::new()
        } else {
            body.split('\n').map(&mut highlight_row).collect()
        }
    } else {
        body.lines().map(&mut highlight_row).collect()
    };
    if let Some(notice) = notice {
        if !lines.is_empty() {
            lines.push(text::line(Vec::new()));
        }
        lines.push(muted_row(sanitize_terminal_text(notice)));
    }
    lines
}

/// Whether a tool-details value carries an edit diff the card paints.
pub(super) fn has_edit_diff(details: &Value) -> bool {
    details.get("editDiff").is_some() || details.get("diff").is_some()
}

/// Whether a tool-details value carries the per-file changes of an `apply_patch` call.
pub(super) fn has_patch_files(details: &Value) -> bool {
    details
        .get("files")
        .and_then(Value::as_array)
        .is_some_and(|files| !files.is_empty())
}

/// The file body a write call carries, with the trailing blank lines trimmed.
pub(super) fn write_content_lines(detail: &ToolCallDetails) -> Option<Vec<&str>> {
    let content = detail.input.get("content").and_then(Value::as_str)?;
    let mut lines = content.lines().collect::<Vec<_>>();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    (!lines.is_empty()).then_some(lines)
}

/// The expanded write body: every written line, syntax-highlighted by file extension when known.
pub(super) fn expanded_write_lines(
    lines: &[&str],
    path: Option<&str>,
    style: Style,
) -> Vec<Line<'static>> {
    let language = path.and_then(read_preview_language);
    let mut in_block_comment = false;
    lines
        .iter()
        .map(|line| {
            let sanitized = sanitize_terminal_text(line);
            match &language {
                Some(language) => text::line(markdown::highlight_tool_line(
                    language,
                    &sanitized,
                    &mut in_block_comment,
                )),
                None => styled_row(style, sanitized),
            }
        })
        .collect()
}

/// The trimmed JavaScript source lines a `codemode` call executes.
fn codemode_raw_lines(input: &Value) -> Option<Vec<&str>> {
    let code = input.get("code").and_then(Value::as_str)?;
    let mut lines: Vec<&str> = code.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    (!lines.is_empty()).then_some(lines)
}

/// How many source lines a `codemode` call carries (excluding trailing blank lines).
pub(super) fn codemode_line_count(input: &Value) -> Option<usize> {
    codemode_raw_lines(input).map(|lines| lines.len())
}

/// Every JavaScript source line of a `codemode` call, syntax-highlighted as `"js"`.
pub(super) fn codemode_code_lines(input: &Value) -> Option<Vec<Line<'static>>> {
    let lines = codemode_raw_lines(input)?;
    let mut in_block_comment = false;
    Some(
        lines
            .into_iter()
            .map(|line| {
                let sanitized = sanitize_terminal_text(line);
                text::line(markdown::highlight_tool_line(
                    "js",
                    &sanitized,
                    &mut in_block_comment,
                ))
            })
            .collect(),
    )
}

/// The collapsed `codemode` code preview: up to 5 JS-highlighted rows plus a fold notice.
pub(super) fn collapsed_codemode_preview(
    input: &Value,
    tool_details_key: &str,
) -> Option<(Vec<Line<'static>>, bool)> {
    const MAX_PREVIEW_LINES: usize = 5;

    let mut lines = codemode_code_lines(input)?;
    let hidden = lines.len().saturating_sub(MAX_PREVIEW_LINES);
    if hidden > 0 {
        lines.truncate(MAX_PREVIEW_LINES);
        lines.push(muted_row(format!(
            "... ({hidden} more code lines, {tool_details_key} to expand)"
        )));
    }
    Some((lines, hidden > 0))
}

fn first_non_empty_trimmed(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

fn has_multiple_non_empty_lines(text: &str) -> bool {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .take(2)
        .count()
        > 1
}

/// Whether an `agent` call carries a multi-line prompt that a collapsed single-line header hides.
pub(super) fn agent_has_multiline_task(input: &Value) -> bool {
    if input
        .get("task")
        .and_then(Value::as_str)
        .is_some_and(has_multiple_non_empty_lines)
    {
        return true;
    }
    ["tasks", "chain"].into_iter().any(|key| {
        input
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("task")
                        .and_then(Value::as_str)
                        .is_some_and(has_multiple_non_empty_lines)
                })
            })
    })
}

/// Compact per-agent preview rows for collapsed batch (`tasks`) or chain (`chain`) `agent` cards.
pub(super) fn collapsed_agent_steps_preview(input: &Value) -> Option<(Vec<Line<'static>>, bool)> {
    const MAX_VISIBLE_STEPS: usize = 4;

    let (items, is_chain) = if let Some(tasks) = input.get("tasks").and_then(Value::as_array) {
        (tasks, false)
    } else {
        let chain = input.get("chain").and_then(Value::as_array)?;
        (chain, true)
    };
    if items.is_empty() {
        return None;
    }
    let role_style = theme::fg("accent").add_modifier(Modifier::BOLD);
    let task_style = theme::fg("toolTitle");
    let mut rows = Vec::new();
    for (index, item) in items.iter().take(MAX_VISIBLE_STEPS).enumerate() {
        let role = item
            .get("agent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|role| !role.is_empty())
            .unwrap_or("agent");
        let label = if is_chain {
            format!("{}. {}", index + 1, sanitize_single_line(role))
        } else {
            format!("▸ {}", sanitize_single_line(role))
        };
        let mut spans = vec![text::span(role_style, label)];
        if let Some(first_line) = item
            .get("task")
            .and_then(Value::as_str)
            .and_then(first_non_empty_trimmed)
        {
            spans.push(text::span(
                task_style,
                format!(": {}", sanitize_single_line(first_line)),
            ));
        }
        rows.push(text::line(spans));
    }
    let hidden = items.len().saturating_sub(MAX_VISIBLE_STEPS);
    if hidden > 0 {
        rows.push(muted_row(format!("⋯ {hidden} more agents")));
    }
    Some((rows, hidden > 0))
}

/// Readable expanded assignment rows for single, batch, or chain `agent` calls.
pub(super) fn expanded_agent_assignment_rows(
    input: &Value,
    workspace_root: Option<&Path>,
) -> Vec<Line<'static>> {
    let home = crate::home_dir();
    let shorten = |path: &str| {
        sanitize_single_line(&crate::shorten_display_path(
            path,
            workspace_root,
            home.as_deref(),
        ))
    };
    fn str_in<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }
    let mut rows = Vec::new();
    let group = input
        .get("tasks")
        .and_then(Value::as_array)
        .map(|items| (items, false))
        .or_else(|| {
            input
                .get("chain")
                .and_then(Value::as_array)
                .map(|items| (items, true))
        });
    if let Some((items, is_chain)) = group {
        let role_style = theme::fg("accent").add_modifier(Modifier::BOLD);
        let task_style = theme::fg("toolTitle");
        let indent_style = text::decoration(Style::default());
        for (index, item) in items.iter().enumerate() {
            let role = str_in(item, "agent").unwrap_or("agent");
            let label = if is_chain {
                format!("{}. {}", index + 1, sanitize_single_line(role))
            } else {
                format!("▸ {}", sanitize_single_line(role))
            };
            let mut header = vec![text::span(role_style, label)];
            if let Some(cwd) = str_in(item, "cwd") {
                header.push(text::span(
                    theme::fg("muted"),
                    format!(" ({})", shorten(cwd)),
                ));
            }
            if let Some(model) = str_in(item, "model") {
                header.push(text::span(
                    theme::fg("muted"),
                    format!(" · {}", sanitize_single_line(model)),
                ));
            }
            rows.push(text::line(header));
            if let Some(task) = item.get("task").and_then(Value::as_str) {
                let mut task_lines: Vec<&str> = task.lines().collect();
                while task_lines.last().is_some_and(|line| line.trim().is_empty()) {
                    task_lines.pop();
                }
                for line in task_lines {
                    rows.push(text::line(vec![
                        text::span(indent_style, "  "),
                        text::span(task_style, sanitize_terminal_text(line)),
                    ]));
                }
            }
        }
        return rows;
    }

    let mut meta = Vec::new();
    let mut has_extra_meta = false;
    if let Some(agent) = str_in(input, "agent") {
        meta.push(sanitize_single_line(agent));
    }
    if let Some(resume) = str_in(input, "resume") {
        meta.push(format!("resume {}", sanitize_single_line(resume)));
        has_extra_meta = true;
    }
    if let Some(model) = str_in(input, "model") {
        meta.push(format!("model {}", sanitize_single_line(model)));
        has_extra_meta = true;
    }
    if let Some(cwd) = str_in(input, "cwd") {
        meta.push(format!("cwd {}", shorten(cwd)));
        has_extra_meta = true;
    }
    if let Some(isolation) = str_in(input, "isolation") {
        meta.push(format!("isolation {}", sanitize_single_line(isolation)));
        has_extra_meta = true;
    }
    if has_extra_meta && !meta.is_empty() {
        rows.push(muted_row(meta.join(" · ")));
    }
    if let Some(task) = input.get("task").and_then(Value::as_str) {
        let mut task_lines: Vec<&str> = task.lines().collect();
        while task_lines.last().is_some_and(|line| line.trim().is_empty()) {
            task_lines.pop();
        }
        let task_style = theme::fg("toolTitle");
        for line in task_lines {
            rows.push(styled_row(task_style, sanitize_terminal_text(line)));
        }
    }
    rows
}

/// The collapsed write card's body: one row naming how many lines and bytes the call wrote and the
/// key that shows them. The file body itself waits for the expanded card.
pub(super) fn collapsed_write_preview(
    detail: &ToolCallDetails,
    tool_details_key: &str,
) -> (Vec<Line<'static>>, Option<String>) {
    let Some(lines) = write_content_lines(detail) else {
        return (Vec::new(), None);
    };
    let bytes = detail
        .input
        .get("content")
        .and_then(Value::as_str)
        .map_or(0, str::len);
    let total_lines = lines.len();
    let noun = if total_lines == 1 { "line" } else { "lines" };
    // The card names what was written; the body itself waits behind the expand key.
    let summary = text::line(vec![
        text::span(
            theme::fg("muted"),
            format!("{total_lines} {noun} · {}", format_size(bytes as u64)),
        ),
        text::span(
            theme::fg("dim"),
            format!(" · {} to view", tool_details_key.to_lowercase()),
        ),
    ]);
    (vec![summary], None)
}

/// The markdown fence languages the tool card can highlight, keyed by file extension.
const HIGHLIGHTED_READ_EXTENSIONS: &[&str] = &[
    "rust",
    "rs",
    "javascript",
    "js",
    "jsx",
    "typescript",
    "ts",
    "tsx",
    "python",
    "py",
    "json",
    "jsonc",
    "bash",
    "sh",
    "shell",
    "zsh",
    "go",
    "toml",
    "yaml",
    "yml",
];

/// The highlighter language a read path names, when its extension is one markdown knows.
fn read_preview_language(path: &str) -> Option<String> {
    let extension = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    HIGHLIGHTED_READ_EXTENSIONS
        .contains(&extension.as_str())
        .then_some(extension)
}

/// Splits off the trailing continuation notice `read` appends after a line-limited or truncated
/// slice, so collapsed summaries count only the file text itself and expanded views keep the
/// notice unhighlighted.
fn split_read_continuation_notice(output: &str) -> (&str, Option<&str>) {
    let Some((body, notice)) = output.rsplit_once("\n\n") else {
        return (output, None);
    };
    let is_read_notice = !notice.contains('\n')
        && notice.starts_with('[')
        && (notice.ends_with(" to continue.]")
            || (notice.contains(". Next offset=") && notice.ends_with(".]")))
        && (notice.starts_with("[Showing lines ") || notice.contains(" more lines in file. "));
    if is_read_notice {
        (body, Some(notice))
    } else {
        (output, None)
    }
}

/// The summary line `read` emits when it loaded an image (`Read image file [image/...]`).
fn read_image_header(output: &str) -> Option<&str> {
    let first = output.lines().next()?;
    let mime = first
        .strip_prefix("Read image file [")
        .and_then(|rest| rest.strip_suffix(']'))?;
    mime.starts_with("image/").then_some(first)
}

/// Whether the tool's result details report a truncated output.
fn result_is_truncated(detail: &ToolCallDetails) -> bool {
    detail
        .result_details
        .as_ref()
        .and_then(|details| details.get("truncation"))
        .and_then(|truncation| truncation.get("truncated"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The collapsed summary row for a successful `read` call and whether the card hides content a
/// viewport can scroll to.
fn collapsed_read_summary(
    detail: &ToolCallDetails,
    tool_details_key: &str,
) -> Option<(Line<'static>, bool)> {
    let output = detail.output.as_deref()?;
    if output.is_empty() {
        // Wait for the call to finish before calling an empty buffer an empty file.
        return detail
            .finished
            .then(|| (styled_row(theme::fg("muted"), "0 lines · 0B"), false));
    }
    let view_hint = || {
        text::span(
            theme::fg("dim"),
            format!(" · {} to view", tool_details_key.to_lowercase()),
        )
    };
    if let Some(header) = read_image_header(output) {
        let viewable = output.contains('\n') || detail.result_details.is_some();
        let mut spans = vec![text::span(theme::fg("muted"), sanitize_single_line(header))];
        if viewable {
            spans.push(view_hint());
        }
        return Some((text::line(spans), viewable));
    }
    let (body, notice) = split_read_continuation_notice(output);
    let total_lines = if body.is_empty() {
        0
    } else if notice.is_some() {
        // A limited or truncated slice joins the exact selected lines without an EOF sentinel.
        body.split('\n').count()
    } else {
        body.lines().count()
    };
    let noun = if total_lines == 1 { "line" } else { "lines" };
    let truncated = result_is_truncated(detail)
        || notice.is_some_and(|notice| notice.starts_with("[Showing lines "));
    let mut spans = vec![text::span(
        theme::fg("muted"),
        format!("{total_lines} {noun} · {}", format_size(body.len() as u64)),
    )];
    if truncated {
        spans.push(text::span(theme::fg("muted"), " · "));
        spans.push(text::span(theme::fg("warning"), "truncated"));
    }
    spans.push(view_hint());
    Some((text::line(spans), true))
}

/// The collapsed read card's body and whether it leaves out content its viewport can scroll to.
pub(super) fn collapsed_read_preview_state(
    detail: &ToolCallDetails,
    tool_details_key: &str,
    style: Style,
) -> (Vec<Line<'static>>, Option<String>, bool) {
    const MAX_ERROR_LINES: usize = 10;

    if !detail.is_error {
        return match collapsed_read_summary(detail, tool_details_key) {
            Some((summary, hides)) => (vec![summary], None, hides),
            None => (Vec::new(), None, false),
        };
    }
    let output = detail.output.as_deref().unwrap_or_default();
    if output.is_empty() {
        return (Vec::new(), None, false);
    }
    let language = detail
        .input
        .get("path")
        .and_then(Value::as_str)
        .and_then(read_preview_language);
    let mut in_block_comment = false;
    let output_lines = output.lines().collect::<Vec<_>>();
    let preview = output_lines
        .iter()
        .take(MAX_ERROR_LINES)
        .map(|line| {
            let sanitized = sanitize_terminal_text(line);
            match &language {
                Some(language) => text::line(markdown::highlight_tool_line(
                    language,
                    &sanitized,
                    &mut in_block_comment,
                )),
                None => styled_row(style, sanitized),
            }
        })
        .collect::<Vec<_>>();
    let omitted_lines = output_lines.len().saturating_sub(MAX_ERROR_LINES);
    let notice = (omitted_lines > 0).then(|| more_lines_hint(omitted_lines, tool_details_key));
    (preview, notice, false)
}

/// The `+`/`-`/context lines of an edit call's input diff, capped at the preview length.
///
/// Returns the rows and how many the cap hides, or `None` when the input carries no replacement.
fn edit_preview_rows(input: &Value) -> Option<(Vec<(char, String)>, usize)> {
    const MAX_PREVIEW_LINES: usize = 12;

    input.get("path").and_then(Value::as_str)?;
    let pairs = match input.get("edits").and_then(Value::as_array) {
        Some(edits) => edits
            .iter()
            .filter_map(|edit| {
                Some((
                    edit.get("oldText")?.as_str()?,
                    edit.get("newText")?.as_str()?,
                ))
            })
            .collect::<Vec<_>>(),
        None => vec![(
            input.get("oldText").and_then(Value::as_str)?,
            input.get("newText").and_then(Value::as_str)?,
        )],
    };

    let mut rows = Vec::new();
    let mut changed = false;
    for (old, new) in pairs {
        let old_lines = old.lines().collect::<Vec<_>>();
        let new_lines = new.lines().collect::<Vec<_>>();
        let prefix = old_lines
            .iter()
            .zip(&new_lines)
            .take_while(|(old, new)| old == new)
            .count();
        let max_suffix = old_lines.len().min(new_lines.len()).saturating_sub(prefix);
        let suffix = old_lines
            .iter()
            .rev()
            .zip(new_lines.iter().rev())
            .take(max_suffix)
            .take_while(|(old, new)| old == new)
            .count();
        let removed = &old_lines[prefix..old_lines.len() - suffix];
        let added = &new_lines[prefix..new_lines.len() - suffix];
        changed |= !removed.is_empty() || !added.is_empty();
        rows.extend(
            old_lines[..prefix]
                .iter()
                .map(|line| (' ', (*line).to_owned())),
        );
        rows.extend(removed.iter().map(|line| ('-', (*line).to_owned())));
        rows.extend(added.iter().map(|line| ('+', (*line).to_owned())));
        rows.extend(
            old_lines[old_lines.len() - suffix..]
                .iter()
                .map(|line| (' ', (*line).to_owned())),
        );
    }
    if !changed {
        return None;
    }
    let hidden = rows.len().saturating_sub(MAX_PREVIEW_LINES);
    rows.truncate(MAX_PREVIEW_LINES);
    Some((rows, hidden))
}

/// The call-stage diff preview of an edit, built from its input until the result diff arrives.
pub(super) fn collapsed_edit_preview(input: &Value, tool_details_key: &str) -> Vec<Line<'static>> {
    let Some((rows, hidden)) = edit_preview_rows(input) else {
        return Vec::new();
    };
    let style = DiffStyle {
        added: theme::fg("toolDiffAdded"),
        removed: theme::fg("toolDiffRemoved"),
        context: theme::fg("toolDiffContext"),
        metadata: theme::fg("muted"),
    };
    let mut lines = rows
        .into_iter()
        .map(|(marker, line)| {
            diff::line(sanitize_terminal_text(&format!("{marker}{line}")), &style)
        })
        .collect::<Vec<_>>();
    if hidden > 0 {
        lines.push(muted_row(more_lines_hint(hidden, tool_details_key)));
    }
    lines
}

/// Render the checklist a `todo` call submitted. The list is the tool's input, so the
/// preview never depends on the wording of the tool result.
pub(super) fn collapsed_todo_list_preview(
    input: &Value,
    style: Style,
) -> Option<(Vec<Line<'static>>, usize)> {
    const MAX_VISIBLE_ITEMS: usize = 5;

    let todos = input.get("todos")?.as_array()?;
    if todos.is_empty() {
        return Some((vec![styled_row(style, "No plan steps.".to_owned())], 0));
    }
    let completed = todos
        .iter()
        .filter(|item| item.get("status").and_then(Value::as_str) == Some("completed"))
        .count();
    let heading = format!("Plan {completed}/{} completed", todos.len());
    let mut preview = vec![styled_row(style, heading)];
    let mut omitted_items = 0;
    for item in todos.iter().take(MAX_VISIBLE_ITEMS) {
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let status = match item.get("status").and_then(Value::as_str) {
            Some("completed") => TodoStatus::Completed,
            Some("in_progress") => TodoStatus::InProgress,
            Some("blocked") => TodoStatus::Blocked,
            _ => TodoStatus::Pending,
        };
        // The steps are marked the way the pinned plan marks them, the running one by what the
        // agent is doing.
        let (marker, marker_token, _) = plan::step_marker(status);
        let shown = match item.get("activeForm").and_then(Value::as_str) {
            Some(active) if status == TodoStatus::InProgress && !active.trim().is_empty() => active,
            _ => title,
        };
        preview.push(text::line(vec![
            text::span(style.patch(theme::fg(marker_token)), marker),
            text::span(style, format!(" {}", sanitize_terminal_text(shown))),
        ]));
        if let Some(details) = item.get("details").and_then(Value::as_str) {
            preview.push(styled_row(
                style,
                sanitize_terminal_text(&format!("  {details}")),
            ));
        }
    }
    if todos.len() > MAX_VISIBLE_ITEMS {
        omitted_items = todos.len() - MAX_VISIBLE_ITEMS;
    }
    Some((preview, omitted_items))
}

pub(super) fn collapsed_bash_preview(
    output: &str,
    width: usize,
    tool_details_key: &str,
    style: Style,
) -> (Vec<Line<'static>>, Option<String>) {
    const MAX_VISUAL_LINES: usize = 5;

    if output.is_empty() {
        return (Vec::new(), None);
    }
    // The card shows only the last few wrapped rows, and a live command's output runs to thousands
    // of rows, so only the rows that reach the preview are sanitized and wrapped; every earlier
    // row is only counted towards the omitted total.
    let logical_rows = output.lines().collect::<Vec<_>>();
    let mut tail_start = logical_rows.len();
    let mut tail_rows = 0usize;
    let mut tail = Vec::new();
    while tail_start > 0 && tail_rows < MAX_VISUAL_LINES {
        tail_start -= 1;
        let wrapped = text::wrap_lines(&[bash_logical_row(logical_rows[tail_start])], width);
        tail_rows += wrapped.len();
        tail.push(wrapped);
    }
    let earlier_rows: usize = logical_rows[..tail_start]
        .iter()
        .map(|row| bash_visual_row_count(row, width))
        .sum();
    let omitted_lines = (earlier_rows + tail_rows).saturating_sub(MAX_VISUAL_LINES);
    let preview = tail
        .into_iter()
        .rev()
        .flatten()
        .skip(omitted_lines - earlier_rows)
        // The row keeps the colours the command asked for; `style` is what it falls back to.
        .map(|line| text::patch_row(line, style))
        .collect::<Vec<_>>();
    let notice = (omitted_lines > 0)
        .then(|| format!("... ({omitted_lines} earlier lines, {tool_details_key} to expand)"));
    (preview, notice)
}

/// One row of bash output as the collapsed preview wraps it.
///
/// The row keeps the SGR styles the command wrote, so a coloured diff previews as a diff; the
/// escape sequences themselves never reach a span.
fn bash_logical_row(row: &str) -> Line<'static> {
    text::ansi_line(row, Style::new())
}

/// How many rows [`bash_logical_row`] of `row` wraps to at `width`.
///
/// A printable ASCII row carries no sequence and is one column per byte, so a short one is a
/// single row without building it.
fn bash_visual_row_count(row: &str, width: usize) -> usize {
    if row.len() <= width.max(1) && row.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
        return 1;
    }
    text::wrap_lines(&[bash_logical_row(row)], width).len()
}

/// pi's preview hint: only the rows the collapsed card hides produce one.
pub(super) fn more_lines_hint(hidden_lines: usize, tool_details_key: &str) -> String {
    format!("... ({hidden_lines} more lines, {tool_details_key} to expand)")
}

/// Only a complete, successful search can establish that there were no matches.
pub(super) fn session_search_hits(detail: &ToolCallDetails) -> Option<Vec<SessionSearchHit>> {
    if detail.name != "session_search" || !detail.finished || detail.is_error {
        return None;
    }
    serde_json::from_str(detail.output.as_deref()?).ok()
}

/// The preview gives each match one row. The full card keeps the source IDs for each snippet.
pub(super) fn session_search_rows(
    hits: &[SessionSearchHit],
    preview_width: Option<usize>,
) -> Vec<Line<'static>> {
    if hits.is_empty() {
        return vec![muted_row("No matches in previous sessions")];
    }
    let mut rows = Vec::new();
    let visible = preview_width.map_or(hits.len(), |_| 3);
    for hit in hits.iter().take(visible) {
        let role = history_search::role_label(hit.role);
        // For a title hit the snippet already shows the matching part of the name.
        let name = hit
            .session_name
            .as_deref()
            .filter(|name| hit.role != SessionSearchRole::Title && !name.trim().is_empty())
            .map(sanitize_single_line);
        let snippet = sanitize_single_line(&hit.snippet);
        if let Some(width) = preview_width {
            let source = name.as_deref().unwrap_or(role);
            let label = format!("{} · ", truncate_right(source, width / 3));
            let remaining = width.saturating_sub(crate::display_width(&label));
            rows.push(text::line(vec![
                text::span(theme::fg("muted"), label),
                text::span(theme::fg("toolOutput"), truncate_right(&snippet, remaining)),
            ]));
        } else {
            let source = name.map_or_else(|| role.to_owned(), |name| format!("{name} · {role}"));
            rows.push(muted_row(format!(
                "{source} · {}",
                format_unix_ms(hit.created_at_ms)
            )));
            rows.push(styled_row(theme::fg("toolOutput"), snippet));
            rows.push(muted_row(format!(
                "Session {} · Entry {}",
                hit.session_id, hit.entry_id
            )));
        }
    }
    rows
}

pub(super) fn collapsed_search_preview(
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
