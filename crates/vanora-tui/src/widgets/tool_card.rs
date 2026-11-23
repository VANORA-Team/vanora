//! The collapsed and expanded tool card rows.
//!
//! A collapsed card summarises the call and previews its output per tool, an
//! expanded card shows the full result in its place. A tool without a renderer
//! falls back to its JSON arguments. Both are rows of spans, so the transcript
//! wraps and paints them without re-parsing ANSI.

use std::{borrow::Cow, path::Path};

use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use serde_json::Value;

use crate::{
    ToolCallDetails, sanitize_single_line, sanitize_terminal_text, theme, tool_call_title,
    widgets::{markdown, text},
};

/// The background of one call state. pi carries the state in the background alone: a card spells
/// no status word of its own.
struct CardStyle {
    background: &'static str,
}

impl CardStyle {
    fn of(detail: &ToolCallDetails) -> Self {
        let background = match (detail.finished, detail.is_error) {
            (false, _) => "toolPendingBg",
            (true, true) => "toolErrorBg",
            (true, false) => "toolSuccessBg",
        };
        Self { background }
    }

    /// The card background paired with `foreground`.
    fn row(&self, foreground: &str) -> Style {
        theme::style(Some(foreground), Some(self.background))
    }
}

/// The rows one tool call paints: the summary card, or the expanded detail card.
#[cfg_attr(not(test), allow(dead_code))] // Kept for the frozen card tests the inset path reuses.
pub(crate) fn render(
    detail: &ToolCallDetails,
    show_details: bool,
    focused: bool,
    width: usize,
    workspace_root: Option<&Path>,
    tool_details_key: &str,
) -> Vec<Line<'static>> {
    render_with_inset(
        detail,
        show_details,
        focused,
        width,
        workspace_root,
        tool_details_key,
        CARD_INSET,
    )
}

/// The rows one tool call paints with the card box inset by `inset` columns on either side.
///
/// pi's tool `Box` takes its left and right padding from the output pad (0 or 1), so a card with
/// output padding off starts at the first column.
pub(crate) fn render_with_inset(
    detail: &ToolCallDetails,
    show_details: bool,
    focused: bool,
    width: usize,
    workspace_root: Option<&Path>,
    tool_details_key: &str,
    inset: usize,
) -> Vec<Line<'static>> {
    let inset = inset.min(CARD_INSET);
    let card = CardStyle::of(detail);
    if show_details {
        expanded(detail, focused, &card, width, inset)
    } else {
        collapsed(
            detail,
            focused,
            width,
            workspace_root,
            tool_details_key,
            &card,
            inset,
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
    inset: usize,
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
    let is_todo_list = detail.name == "todo";
    let (preview_start_notice, preview_lines, more_notice) = if is_todo_list {
        collapsed_todo_list_preview(&detail.input, output_style).map_or_else(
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
        let path = detail.input.get("path").and_then(Value::as_str);
        let (preview, notice) = collapsed_read_preview(
            output_preview,
            path,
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

    let mut title = Vec::new();
    if focused {
        title.push(text::span(card.row("toolTitle"), "› "));
    }
    title.extend(
        link_title_path(
            tool_call_title(detail, workspace_root),
            detail,
            workspace_root,
            crate::terminal_supports_hyperlinks(),
        )
        .spans,
    );
    if detail.name == "bash"
        && let Some(timeout) = detail.input.get("timeout").and_then(Value::as_u64)
    {
        title.push(text::span(
            card.row("toolTitle"),
            format!(" (timeout {timeout}s)"),
        ));
    }
    let mut lines = vec![text::line(title)];
    if detail.name == "bash" && !preview_lines.is_empty() {
        lines.push(text::line(Vec::new()));
    }
    if detail.name == "edit" && !detail.finished && detail.preview_details.is_none() {
        lines.extend(collapsed_edit_preview(&detail.input, tool_details_key));
    }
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
    if let Some(timer) = bash_timer(detail) {
        lines.push(muted_row(timer));
    }
    let mut card_lines = Vec::with_capacity(lines.len() + 2);
    card_lines.push(text::line(Vec::new()));
    card_lines.extend(lines);
    card_lines.push(text::line(Vec::new()));
    card_lines
        .into_iter()
        .map(|line| card_row(line, card.background, width, inset))
        .collect()
}

fn expanded(
    detail: &ToolCallDetails,
    focused: bool,
    card: &CardStyle,
    width: usize,
    inset: usize,
) -> Vec<Line<'static>> {
    let mut rows = Rows::new();
    rows.newline();
    if focused {
        rows.push_styled(card.row("toolTitle"), "› ");
    }
    rows.push_styled(card.row("toolTitle"), &sanitize_single_line(&detail.name));
    rows.push_styled(card.row("muted"), " · − Hide details");
    rows.newline();
    let result_only = shows_result_only(&detail.name);
    if result_only {
        if detail.name == "bash"
            && detail
                .output
                .as_deref()
                .is_some_and(|output| !output.is_empty())
        {
            rows.newline();
        }
        push_expanded_result(detail, card, &mut rows);
    } else {
        let input = serde_json::to_string_pretty(&detail.input).unwrap_or_else(|_| "{}".to_owned());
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
            rows.push_styled(
                card.row(label_color),
                &format!("[{label}: {}]", sanitize_single_line(&detail.name)),
            );
            rows.newline();
            rows.push_styled(
                card.row(output_color(detail)),
                &sanitize_terminal_text(output),
            );
            rows.newline();
        }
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
    for (preview_index, image_preview) in detail.image_previews.iter().enumerate() {
        if preview_index > 0 {
            rows.newline();
        }
        rows.push_lines(image_preview.clone());
        if image_preview
            .last()
            .is_none_or(|row| text::line_width(row) > 0)
        {
            rows.newline();
        }
    }
    if let Some(timer) = bash_timer(detail) {
        rows.push_styled(card.row("muted"), &timer);
        rows.newline();
    }
    rows.finish()
        .into_iter()
        .map(|line| card_row(line, card.background, width, inset))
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

/// The card box's padding on either side of its content when output padding is on: pi's tool
/// `Box` uses `outputPad` (0 or 1) for the same columns.
const CARD_INSET: usize = 1;

/// One card row laid out the way pi's `Box(inset, 1, bg)` paints it: the card background behind
/// every cell of the row, `inset` columns in front of the text and the gap to `width` behind it. A
/// span keeps the foreground it sets and only takes the card background when it has none of its
/// own, so the card's plain notices sit on the same band as the rest of it. A row without text is a
/// full-width band.
fn card_row(
    mut line: Line<'static>,
    background: &str,
    width: usize,
    inset: usize,
) -> Line<'static> {
    let band = theme::bg(background);
    let used = text::line_width(&line);
    if used == 0 {
        return styled_row(band, " ".repeat(width)).style(band);
    }
    for span in &mut line.spans {
        if span.style.bg.is_none_or(|color| color == Color::Reset) {
            span.style = span.style.patch(band);
        }
    }
    let fill = width.saturating_sub(used + inset);
    if fill > 0 {
        line.spans.push(text::span(band, " ".repeat(fill)));
    }
    if inset > 0 {
        line.spans.insert(0, text::span(band, " ".repeat(inset)));
    }
    line.style(band)
}

/// The tools whose call line links its path, the way pi's `linkPath` does for read/edit/write.
const LINKED_PATH_TOOLS: [&str; 3] = ["read", "edit", "write"];

/// The `file://` URL of `raw_path` resolved against the workspace root, with the bytes a URL cannot
/// carry percent-encoded the way Node's `pathToFileURL` writes them. A relative path with no root
/// has nothing to resolve against and gets no link.
fn file_url(raw_path: &str, workspace_root: Option<&Path>) -> Option<String> {
    if raw_path.is_empty() {
        return None;
    }
    let path = Path::new(raw_path);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root?.join(path)
    };
    let absolute = absolute.to_string_lossy();
    let (start, path) = if cfg!(windows) {
        let (start, path) = windows_url_parts(&absolute);
        (start, Cow::Owned(path))
    } else {
        (String::new(), absolute)
    };
    let mut url = format!("file://{start}");
    for byte in path.bytes() {
        match byte {
            b'/' | b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                url.push(char::from(byte));
            }
            _ => url.push_str(&format!("%{byte:02X}")),
        }
    }
    Some(url)
}

/// Splits a Windows path into what follows `file://` unencoded and the path to percent-encode, the
/// way Node's `pathToFileURL` writes it there: backslashes become slashes, `C:\x` becomes
/// `/C:/x` with its drive colon kept, and `\\server\share\x` puts the server in the URL's host.
/// A verbatim `\\?\` prefix is dropped first.
fn windows_url_parts(path: &str) -> (String, String) {
    let path = path.replace('\\', "/");
    let path = match path.strip_prefix("//?/") {
        Some(verbatim) => match verbatim.strip_prefix("UNC/") {
            Some(unc) => format!("//{unc}"),
            None => verbatim.to_owned(),
        },
        None => path,
    };
    if let Some(unc) = path.strip_prefix("//") {
        let (server, rest) = unc.split_once('/').unwrap_or((unc, ""));
        return (server.to_owned(), format!("/{rest}"));
    }
    match path.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => {
            (format!("/{}", &path[..2]), path[2..].to_owned())
        }
        _ => (String::new(), path),
    }
}

/// The `file://` URL the call line links for read/edit/write, when the terminal can show links.
fn path_link_url(
    detail: &ToolCallDetails,
    workspace_root: Option<&Path>,
    hyperlinks: bool,
) -> Option<String> {
    if !hyperlinks || !LINKED_PATH_TOOLS.contains(&detail.name.as_str()) {
        return None;
    }
    let raw_path = detail.input.get("path").and_then(Value::as_str)?;
    file_url(raw_path, workspace_root)
}

/// pi's `linkPath` for the call line: the path segment of read/edit/write becomes one OSC8 cell so
/// the terminal opens the file. `hyperlinks` is the terminal capability the card probes once.
fn link_title_path(
    mut title: Line<'static>,
    detail: &ToolCallDetails,
    workspace_root: Option<&Path>,
    hyperlinks: bool,
) -> Line<'static> {
    let Some(url) = path_link_url(detail, workspace_root, hyperlinks) else {
        return title;
    };
    // `tool_title_segments` lays read/edit/write out as the name then the path, so the path is span
    // 1. The segment carries the separator space in front of the path, and only the path is linked.
    let Some(span) = title.spans.get(1) else {
        return title;
    };
    let style = span.style;
    let content = span.content.to_string();
    let (lead, path) = content
        .strip_prefix(' ')
        .map_or(("", content.as_str()), |path| (" ", path));
    if path.is_empty() {
        return title;
    }
    // A hyperlink cell is one span holding exactly the open sequence, its label and the close
    // sequence, so the separator space stays a span of its own.
    title.spans[1] = text::span(style, format!("\x1b]8;;{url}\x1b\\{path}\x1b]8;;\x1b\\"));
    if !lead.is_empty() {
        title.spans.insert(1, text::span(style, lead.to_owned()));
    }
    title
}

fn muted_row(text: impl Into<std::borrow::Cow<'static, str>>) -> Line<'static> {
    styled_row(theme::fg("muted"), text)
}

/// A notice row in pi's warning colour: the full-output and truncation notices.
fn warning_row(text: impl Into<std::borrow::Cow<'static, str>>) -> Line<'static> {
    styled_row(theme::fg("warning"), text)
}

/// pi's duration format: `4.2s` below a minute, then `1m 30s` and `2h 3m 4s`.
fn format_tool_duration(duration_ms: u64) -> String {
    let seconds = duration_ms as f64 / 1000.0;
    if seconds < 60.0 {
        // pi rounds the tenth up on a tie, the way `toFixed` does.
        return format!("{:.1}s", (duration_ms as f64 / 100.0).round() / 10.0);
    }
    let total_seconds = duration_ms / 1000;
    let minutes = total_seconds / 60;
    let remainder = total_seconds % 60;
    if minutes < 60 {
        return format!("{minutes}m {remainder}s");
    }
    format!("{}h {}m {remainder}s", minutes / 60, minutes % 60)
}

/// pi's bash timing line: `Elapsed 4.2s` while the command streams, `Took 4.2s` once it ends. Only
/// bash carries one; every other tool reports no duration.
fn bash_timer(detail: &ToolCallDetails) -> Option<String> {
    if detail.name != "bash" {
        return None;
    }
    let label = if detail.finished { "Took" } else { "Elapsed" };
    Some(format!(
        "{label} {}",
        format_tool_duration(detail.duration_ms?)
    ))
}

/// The tools whose expanded card paints the call's result instead of its JSON arguments.
const RESULT_FIRST_TOOLS: [&str; 7] = ["bash", "read", "edit", "write", "grep", "find", "ls"];

/// Whether `name` names a tool whose expanded card shows its result on its own.
fn shows_result_only(name: &str) -> bool {
    RESULT_FIRST_TOOLS.contains(&name)
}

/// The token an output row paints in: the error colour once the call failed.
fn output_color(detail: &ToolCallDetails) -> &'static str {
    // Pi paints bash output in the normal tool-output colour even when the command failed; the
    // error card background carries the failure. Other tools paint the failing text in `error`.
    if detail.is_error && detail.name != "bash" {
        "error"
    } else {
        "toolOutput"
    }
}

/// The expanded body of a result-first tool: its result instead of the input arguments.
fn push_expanded_result(detail: &ToolCallDetails, card: &CardStyle, rows: &mut Rows) {
    let output_style = card.row(output_color(detail));
    let push_output = |rows: &mut Rows, output: &str| {
        if output.is_empty() {
            return;
        }
        rows.push_styled(output_style, &sanitize_terminal_text(output));
        rows.newline();
    };
    match detail.name.as_str() {
        "read" => {
            let path = detail.input.get("path").and_then(Value::as_str);
            for line in expanded_read_lines(
                detail.output.as_deref().unwrap_or_default(),
                path,
                output_style,
            ) {
                rows.push_spans(line.spans);
                rows.newline();
            }
        }
        "edit" => {
            let has_diff = detail.result_details.as_ref().is_some_and(has_edit_diff)
                || detail.preview_details.as_ref().is_some_and(has_edit_diff);
            if !has_diff {
                push_output(rows, detail.output.as_deref().unwrap_or_default());
            }
        }
        "write" if !detail.is_error => match write_content_lines(detail) {
            Some(lines) => {
                for line in lines {
                    rows.push_styled(output_style, &sanitize_terminal_text(line));
                    rows.newline();
                }
            }
            None => push_output(rows, detail.output.as_deref().unwrap_or_default()),
        },
        _ => push_output(rows, detail.output.as_deref().unwrap_or_default()),
    }
}

/// The expanded read body: every output row, highlighted like the collapsed error preview.
fn expanded_read_lines(output: &str, path: Option<&str>, style: Style) -> Vec<Line<'static>> {
    let language = path.and_then(read_preview_language);
    let mut in_block_comment = false;
    output
        .lines()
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

/// Whether a tool-details value carries an edit diff the card paints.
fn has_edit_diff(details: &Value) -> bool {
    details.get("editDiff").is_some() || details.get("diff").is_some()
}

/// The file body a write call carries, with the trailing blank lines trimmed.
fn write_content_lines(detail: &ToolCallDetails) -> Option<Vec<&str>> {
    let content = detail.input.get("content").and_then(Value::as_str)?;
    let mut lines = content.lines().collect::<Vec<_>>();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    (!lines.is_empty()).then_some(lines)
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
    if explicit_path.is_none()
        && truncation_path.is_none()
        && let Some(reason) = truncation
            .and_then(|truncation| truncation.get("fullOutput"))
            .filter(|full_output| {
                !full_output
                    .get("available")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            })
            .and_then(|full_output| full_output.get("reason"))
            .and_then(Value::as_str)
    {
        notices.push(format!(
            "[Full output unavailable: {}]",
            sanitize_single_line(reason)
        ));
    }
    notices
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

/// Render the checklist a `todo` call submitted. The list is the tool's input, so the
/// preview never depends on the wording of the tool result.
pub(crate) fn collapsed_todo_list_preview(
    input: &Value,
    style: Style,
) -> Option<(Vec<Line<'static>>, usize)> {
    const MAX_VISIBLE_ITEMS: usize = 5;

    let todos = input.get("todos")?.as_array()?;
    if todos.is_empty() {
        return Some((vec![styled_row(style, "No TODO items.".to_owned())], 0));
    }
    let completed = todos
        .iter()
        .filter(|item| item.get("status").and_then(Value::as_str) == Some("completed"))
        .count();
    let heading = format!("TODOs ({completed}/{} completed):", todos.len());
    let mut preview = vec![styled_row(style, heading)];
    let mut omitted_items = 0;
    for item in todos.iter().take(MAX_VISIBLE_ITEMS) {
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let marker = match item.get("status").and_then(Value::as_str) {
            Some("completed") => "x",
            Some("in_progress") => "~",
            Some("blocked") => "!",
            _ => " ",
        };
        let shown = match item.get("activeForm").and_then(Value::as_str) {
            Some(active) if marker == "~" => active,
            _ => title,
        };
        preview.push(styled_row(
            style,
            sanitize_terminal_text(&format!("- [{marker}] {shown}")),
        ));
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

/// One row of bash output as the collapsed preview wraps it.
fn bash_logical_row(row: &str) -> Line<'static> {
    text::line(vec![text::span(Style::new(), sanitize_terminal_text(row))])
}

/// How many rows [`bash_logical_row`] of `row` wraps to at `width`.
///
/// A printable ASCII row sanitizes to itself and is one column per byte, so a short one is a
/// single row without building it.
fn bash_visual_row_count(row: &str, width: usize) -> usize {
    if row.len() <= width.max(1) && row.bytes().all(|byte| (0x20..0x7f).contains(&byte)) {
        return 1;
    }
    text::wrap_lines(&[bash_logical_row(row)], width).len()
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
    let Some(lines) = write_content_lines(detail) else {
        return (Vec::new(), None);
    };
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

/// pi's collapsed read body: the file text is an expanded-only view, so a successful call prints
/// none of it and only an error shows output.
pub(crate) fn collapsed_read_preview(
    output: &str,
    path: Option<&str>,
    is_error: bool,
    tool_details_key: &str,
    style: Style,
) -> (Vec<Line<'static>>, Option<String>) {
    const MAX_ERROR_LINES: usize = 10;

    if !is_error || output.is_empty() {
        return (Vec::new(), None);
    }
    let language = path.and_then(read_preview_language);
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
    (preview, notice)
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
fn collapsed_edit_preview(input: &Value, tool_details_key: &str) -> Vec<Line<'static>> {
    let Some((rows, hidden)) = edit_preview_rows(input) else {
        return Vec::new();
    };
    let mut lines = rows
        .into_iter()
        .map(|(marker, line)| {
            let color = match marker {
                '+' => "toolDiffAdded",
                '-' => "toolDiffRemoved",
                _ => "toolDiffContext",
            };
            text::line(vec![text::span(
                theme::fg(color),
                sanitize_terminal_text(&format!("{marker}{line}")),
            )])
        })
        .collect::<Vec<_>>();
    if hidden > 0 {
        lines.push(muted_row(more_lines_hint(hidden, tool_details_key)));
    }
    lines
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
    for notice in tool_output_notices(details, shown_lines) {
        lines.push(warning_row(notice));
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
    use ratatui::style::Modifier;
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

    /// The collapsed card title's painted parts, without the box inset, the focused prefix and the
    /// trailing fill.
    fn title_segments(detail: &ToolCallDetails) -> Vec<(String, Style)> {
        render(detail, false, false, 120, None, "Ctrl+O")[1]
            .spans
            .iter()
            .skip(1)
            .filter(|span| !span.content.chars().all(|character| character == ' '))
            .map(|span| (span.content.to_string(), span.style))
            .collect()
    }

    /// The style a title segment paints on a successful card.
    fn title_style(token: &str, bold: bool) -> Style {
        let style = theme::style(Some(token), Some("toolSuccessBg"));
        if bold {
            style.add_modifier(Modifier::BOLD)
        } else {
            style
        }
    }

    #[test]
    fn tool_cards_paint_the_same_cells_as_the_ansi_builders() {
        init_test_theme();
        let mut cases = 0;
        for (label, detail) in fixtures() {
            for show_details in [false, true] {
                for focused in [false, true] {
                    for width in [40u16, 120] {
                        for inset in [0usize, CARD_INSET] {
                            let lines = render_with_inset(
                                &detail,
                                show_details,
                                focused,
                                usize::from(width),
                                None,
                                "Ctrl+O",
                                inset,
                            );
                            let legacy = legacy_rows(
                                &detail,
                                show_details,
                                focused,
                                usize::from(width),
                                None,
                                "Ctrl+O",
                                inset,
                            );
                            assert_same_rows(
                                &format!(
                                    "{label} details {show_details} focused {focused} width {width} inset {inset}"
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
        }
        assert_eq!(cases, 416);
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

    /// The preview wraps only the rows it shows and counts the rest, so it has to show and count
    /// exactly what wrapping every row of the output does.
    #[test]
    fn collapsed_bash_preview_matches_wrapping_every_row() {
        init_test_theme();
        let style = theme::fg("toolOutput");
        let wrap_every_row = |output: &str, width: usize| {
            let rows = output
                .lines()
                .map(|row| text::line(vec![text::span(Style::new(), sanitize_terminal_text(row))]))
                .collect::<Vec<_>>();
            let visual = text::wrap_lines(&rows, width);
            let omitted = visual.len().saturating_sub(5);
            (texts(&visual[omitted..]), omitted)
        };
        let long = "word ".repeat(40);
        let outputs = [
            "one line".to_owned(),
            "a\nb\n".to_owned(),
            "\n\n\n".to_owned(),
            format!("{long}\nshort\n{long}"),
            format!("short\n{long}"),
            (0..50)
                .map(|row| format!("line {row}"))
                .collect::<Vec<_>>()
                .join("\n"),
            format!(
                "{}\n{long}\n日本語のテキスト{long}\ttab\x07bell\r\nend\r\n",
                "x".repeat(100)
            ),
            "αβγ δεζ ηθι\nκλμ\n".repeat(10),
        ];
        for output in &outputs {
            for width in [0, 1, 3, 10, 37, 80] {
                let (preview, notice) = collapsed_bash_preview(output, width, "Ctrl+O", style);
                let (expected, omitted) = wrap_every_row(output, width);
                assert_eq!(texts(&preview), expected, "{output:?} at width {width}");
                assert_eq!(
                    notice,
                    (omitted > 0)
                        .then(|| format!("... ({omitted} earlier lines, Ctrl+O to expand)")),
                    "{output:?} at width {width}"
                );
            }
        }
    }

    #[test]
    fn collapsed_read_preview_hides_success_output() {
        init_test_theme();
        let (preview, notice) = collapsed_read_preview(
            "line 1\nline 2",
            Some("src/lib.rs"),
            false,
            "Ctrl+O",
            theme::fg("toolOutput"),
        );

        assert!(preview.is_empty(), "success prints no file body");
        assert!(notice.is_none());
    }

    #[test]
    fn collapsed_read_card_shows_only_its_call_on_success() {
        init_test_theme();
        let read = with_output(
            tool_detail("read", json!({"path": "src/lib.rs"})),
            "line 1\nline 2",
        );
        assert_eq!(
            card_texts(&render(&read, false, false, 80, None, "Ctrl+O")),
            ["", " read src/lib.rs", ""]
        );

        let failed_read = failed(with_output(
            tool_detail("read", json!({"path": "src/lib.rs"})),
            "ENOENT: no such file",
        ));
        assert_eq!(
            card_texts(&render(&failed_read, false, false, 80, None, "Ctrl+O")),
            ["", " read src/lib.rs", " ENOENT: no such file", ""]
        );
    }

    #[test]
    fn collapsed_card_titles_paint_the_tool_name_and_path_segments() {
        init_test_theme();
        let read = tool_detail(
            "read",
            json!({"path": "src/lib.rs", "offset": 12, "limit": 19}),
        );
        assert_eq!(
            title_segments(&read),
            [
                ("read".to_owned(), title_style("toolTitle", true)),
                (" src/lib.rs".to_owned(), title_style("accent", false)),
                (":12-30".to_owned(), title_style("warning", false)),
            ]
        );

        assert_eq!(
            title_segments(&tool_detail("read", json!({"path": "notes.md"}))),
            [
                ("read".to_owned(), title_style("toolTitle", true)),
                (" notes.md".to_owned(), title_style("accent", false)),
            ],
            "a read without a range paints no warning segment"
        );
        assert_eq!(
            title_segments(&tool_detail("edit", json!({"path": "src/lib.rs"}))),
            [
                ("edit".to_owned(), title_style("toolTitle", true)),
                (" src/lib.rs".to_owned(), title_style("accent", false)),
            ]
        );
        assert_eq!(
            title_segments(&tool_detail("write", json!({"path": "out.txt"}))),
            [
                ("write".to_owned(), title_style("toolTitle", true)),
                (" out.txt".to_owned(), title_style("accent", false)),
            ]
        );
        assert_eq!(
            title_segments(&tool_detail("ls", json!({"path": "docs", "limit": 50}))),
            [
                ("ls".to_owned(), title_style("toolTitle", true)),
                (" docs".to_owned(), title_style("accent", false)),
                (" (limit 50)".to_owned(), title_style("toolOutput", false)),
            ]
        );
    }

    #[test]
    fn collapsed_card_titles_paint_the_pattern_segments() {
        init_test_theme();
        let grep = tool_detail(
            "grep",
            json!({"pattern": "fn main", "path": "crates", "glob": "*.rs", "limit": 10}),
        );
        assert_eq!(
            title_segments(&grep),
            [
                ("grep".to_owned(), title_style("toolTitle", true)),
                (" /fn main/".to_owned(), title_style("accent", false)),
                (" in crates".to_owned(), title_style("toolOutput", false)),
                (" (*.rs)".to_owned(), title_style("toolOutput", false)),
                (" limit 10".to_owned(), title_style("toolOutput", false)),
            ]
        );

        let find = tool_detail(
            "find",
            json!({"pattern": "*.rs", "path": "src", "limit": 20}),
        );
        assert_eq!(
            title_segments(&find),
            [
                ("find".to_owned(), title_style("toolTitle", true)),
                (" *.rs".to_owned(), title_style("accent", false)),
                (" in src".to_owned(), title_style("toolOutput", false)),
                (" (limit 20)".to_owned(), title_style("toolOutput", false)),
            ]
        );
    }

    #[test]
    fn collapsed_card_titles_keep_bash_and_unknown_tools_plain() {
        init_test_theme();
        assert_eq!(
            title_segments(&tool_detail("bash", json!({"command": "cargo test"}))),
            [("$ cargo test".to_owned(), title_style("toolTitle", false))]
        );
        assert_eq!(
            title_segments(&tool_detail("custom", json!({"query": "hello"}))),
            [("custom".to_owned(), title_style("toolTitle", false))]
        );
    }

    #[test]
    fn collapsed_read_preview_limits_errors_to_ten_lines() {
        init_test_theme();
        let output = (1..=12)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let (preview, notice) = collapsed_read_preview(
            &output,
            Some("notes.md"),
            true,
            "Ctrl+O",
            theme::fg("error"),
        );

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
    fn collapsed_read_preview_highlights_a_known_extension() {
        init_test_theme();
        let (preview, notice) = collapsed_read_preview(
            "fn main() {\n    let answer = 42;\n}",
            Some("src/main.rs"),
            true,
            "Ctrl+O",
            theme::fg("error"),
        );

        assert!(notice.is_none());
        assert_eq!(
            texts(&preview),
            ["fn main() {", "    let answer = 42;", "}"]
        );
        assert!(
            preview[0]
                .spans
                .iter()
                .any(|span| span.content == "fn" && span.style == theme::fg("syntaxKeyword")),
            "the keyword keeps its syntax colour: {:?}",
            preview[0].spans
        );
    }

    #[test]
    fn collapsed_read_preview_keeps_plain_rows_for_unknown_extensions() {
        init_test_theme();
        let (preview, _) = collapsed_read_preview(
            "fn main() {\n}",
            Some("notes.md"),
            true,
            "Ctrl+O",
            theme::fg("error"),
        );

        assert_eq!(texts(&preview), ["fn main() {", "}"]);
        assert!(
            preview
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style == theme::fg("error")),
            "an unknown extension keeps the plain output colour"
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
    fn collapsed_edit_preview_marks_removed_and_added_lines() {
        init_test_theme();
        let input = json!({
            "path": "src/lib.rs",
            "oldText": "fn old() {\n    // gone\n}",
            "newText": "fn old() {\n    // kept\n}"
        });
        let lines = collapsed_edit_preview(&input, "Ctrl+O");

        assert_eq!(
            texts(&lines),
            [" fn old() {", "-    // gone", "+    // kept", " }"]
        );
        assert_eq!(lines[0].spans[0].style, theme::fg("toolDiffContext"));
        assert_eq!(lines[1].spans[0].style, theme::fg("toolDiffRemoved"));
        assert_eq!(lines[2].spans[0].style, theme::fg("toolDiffAdded"));
    }

    #[test]
    fn collapsed_edit_preview_reads_the_edits_array() {
        init_test_theme();
        let input = json!({
            "path": "src/lib.rs",
            "edits": [
                {"oldText": "a", "newText": "b"},
                {"oldText": "c", "newText": "d"}
            ]
        });
        let lines = collapsed_edit_preview(&input, "Ctrl+O");

        assert_eq!(texts(&lines), ["-a", "+b", "-c", "+d"]);
    }

    #[test]
    fn collapsed_edit_preview_caps_at_twelve_rows() {
        init_test_theme();
        let content = (1..=20)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let input = json!({"path": "out.txt", "oldText": "", "newText": content});
        let lines = collapsed_edit_preview(&input, "Ctrl+O");

        assert_eq!(lines.len(), 13);
        assert_eq!(text_of(&lines[0]), "+1");
        assert_eq!(text_of(&lines[11]), "+12");
        assert_eq!(text_of(&lines[12]), "... (8 more lines, Ctrl+O to expand)");
    }

    #[test]
    fn collapsed_edit_preview_needs_a_path_and_a_change() {
        init_test_theme();
        assert!(
            collapsed_edit_preview(&json!({"oldText": "a", "newText": "b"}), "Ctrl+O").is_empty(),
            "a missing path has no preview"
        );
        assert!(
            collapsed_edit_preview(
                &json!({"path": "src/lib.rs", "oldText": "a", "newText": "a"}),
                "Ctrl+O"
            )
            .is_empty(),
            "an unchanged replacement has no diff rows"
        );
    }

    #[test]
    fn running_edit_card_previews_the_input_diff() {
        init_test_theme();
        let detail = running(tool_detail(
            "edit",
            json!({"path": "src/lib.rs", "oldText": "old", "newText": "new"}),
        ));
        let lines = render(&detail, false, false, 80, None, "Ctrl+O");

        assert_eq!(
            card_texts(&lines),
            ["", " edit src/lib.rs", " -old", " +new", ""]
        );
    }

    #[test]
    fn running_edit_card_prefers_the_server_preview_diff() {
        init_test_theme();
        let mut detail = running(tool_detail(
            "edit",
            json!({"path": "src/lib.rs", "oldText": "old", "newText": "new"}),
        ));
        detail.preview_details = Some(json!({
            "diff": "-server\n+server",
            "editDiff": {
                "path": "src/lib.rs",
                "replacementCount": 1,
                "addedLines": 1,
                "removedLines": 1
            }
        }));
        let lines = render(&detail, false, false, 80, None, "Ctrl+O");
        let rows = card_texts(&lines);

        assert!(
            rows.iter().all(|row| !row.contains("-old")),
            "the input preview does not repeat the server diff: {rows:?}"
        );
        assert!(rows.iter().any(|row| row.contains("-server")));
        assert!(rows.iter().any(|row| row.contains("+server")));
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
                " $ cargo test",
                "",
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
            display_width(&texts(&hidden)[3]),
            80,
            "the notice row is filled with the card background"
        );
        assert_eq!(hidden[3].spans[1].style.bg, theme::bg("toolSuccessBg").bg);

        let complete = render(&bash("1\n2\n3"), false, false, 80, None, "Ctrl+O");
        assert_eq!(
            card_texts(&complete),
            ["", " $ cargo test", "", " 1", " 2", " 3", ""]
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
        assert_eq!(
            card_texts(&finished),
            ["", " $ cargo test", "", " ok", " Took 1.2s", ""]
        );
        assert_eq!(
            texts(&finished)
                .iter()
                .map(|row| display_width(row))
                .collect::<Vec<_>>(),
            [80, 80, 80, 80, 80, 80],
            "the blank rows and the content rows all fill the width"
        );
        assert_eq!(finished[0].spans[0].style.bg, theme::bg("toolSuccessBg").bg);
        assert_eq!(finished[5].spans[0].style.bg, theme::bg("toolSuccessBg").bg);
        assert_eq!(finished[1].spans[0].style.bg, theme::bg("toolSuccessBg").bg);
        assert_eq!(finished[4].spans[1].style.fg, theme::fg("muted").fg);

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
        assert_eq!(rows[1], " bash · − Hide details");
        assert_eq!(display_width(&texts(&lines)[0]), 60);
        assert_eq!(rows[3], " ok", "the expanded bash card prints its output");
        assert_eq!(rows[4], " [Earlier live output omitted from this preview.]");
        assert_eq!(
            display_width(&texts(&lines)[4]),
            60,
            "a row without a background of its own is still filled with the card's"
        );
        assert_eq!(lines[4].spans[0].style.bg, theme::bg("toolSuccessBg").bg);
        assert_eq!(
            lines[4].spans[1].style.fg,
            theme::fg("muted").fg,
            "the notice keeps its muted foreground"
        );
        assert_eq!(
            lines[4].spans[1].style.bg,
            theme::bg("toolSuccessBg").bg,
            "the notice text sits on the card background"
        );
        assert_eq!(
            display_width(&texts(&lines)[5]),
            60,
            "the blank row that closes the card is a band too"
        );
    }

    #[test]
    fn card_inset_follows_the_output_pad() {
        init_test_theme();
        let detail = with_output(tool_detail("bash", json!({"command": "cargo test"})), "ok");
        let padded = render_with_inset(&detail, false, false, 40, None, "Ctrl+O", CARD_INSET);
        let flush = render_with_inset(&detail, false, false, 40, None, "Ctrl+O", 0);

        assert_eq!(
            card_texts(&padded),
            ["", " $ cargo test", "", " ok", ""],
            "the padded card keeps pi's one inset column"
        );
        assert_eq!(
            card_texts(&flush),
            ["", "$ cargo test", "", "ok", ""],
            "output padding off drops the card's inset column"
        );
        assert_eq!(
            padded[1].spans[0].content, " ",
            "the inset column leads a padded row"
        );
        assert_eq!(
            flush[1].spans[0].content, "$ cargo test",
            "without the inset the title prefix leads the row"
        );
        for lines in [&padded, &flush] {
            for (index, line) in lines.iter().enumerate() {
                assert_eq!(
                    display_width(&text_of(line)),
                    40,
                    "row {index} fills the width"
                );
            }
        }

        let expanded = render_with_inset(&detail, true, false, 40, None, "Ctrl+O", 0);
        assert_eq!(card_texts(&expanded)[1], "bash · − Hide details");
        assert_eq!(card_texts(&expanded)[3], "ok");
        for (index, line) in expanded.iter().enumerate() {
            assert_eq!(
                display_width(&text_of(line)),
                40,
                "expanded row {index} fills the width"
            );
        }
    }

    #[test]
    fn failed_cards_paint_the_error_state_without_an_extra_label() {
        init_test_theme();
        let cases = [
            ("bash", json!({"command": "false"})),
            // An unknown extension keeps the error body plain; a highlighted read keeps its syntax
            // colours by design, the way the collapsed preview does.
            ("read", json!({"path": "notes.md"})),
            (
                "edit",
                json!({"path": "src/lib.rs", "oldText": "a", "newText": "b"}),
            ),
            ("write", json!({"path": "out.txt", "content": "body"})),
        ];
        for (name, input) in cases {
            let detail = failed(with_output(tool_detail(name, input), "boom"));
            for inset in [0usize, CARD_INSET] {
                let expanded = render_with_inset(&detail, true, false, 60, None, "Ctrl+O", inset);
                for line in &expanded {
                    for span in &line.spans {
                        assert_eq!(
                            span.style.bg,
                            theme::bg("toolErrorBg").bg,
                            "{name} inset {inset} paints the error background"
                        );
                    }
                }
                let body = expanded
                    .iter()
                    .flat_map(|line| &line.spans)
                    .find(|span| span.content.contains("boom"))
                    .unwrap_or_else(|| panic!("{name} paints its error body"));
                let expected = if name == "bash" {
                    theme::fg("toolOutput").fg
                } else {
                    theme::fg("error").fg
                };
                assert_eq!(body.style.fg, expected, "{name} error body");
                let rows = card_texts(&expanded);
                assert!(
                    !rows.iter().any(|row| row.contains("[tool error")),
                    "{name} adds no label of its own: {rows:?}"
                );
            }
            let collapsed =
                render_with_inset(&detail, false, false, 60, None, "Ctrl+O", CARD_INSET);
            let rows = card_texts(&collapsed);
            assert!(
                !rows.iter().any(|row| row.contains("[tool error")),
                "{name} adds no label of its own: {rows:?}"
            );
            assert_eq!(
                collapsed[0].spans[0].style.bg,
                theme::bg("toolErrorBg").bg,
                "{name} keeps the error background"
            );
            if name != "edit" {
                let body = collapsed
                    .iter()
                    .flat_map(|line| &line.spans)
                    .find(|span| span.content.contains("boom"))
                    .unwrap_or_else(|| panic!("{name} paints its error body: {rows:?}"));
                assert_eq!(body.style.fg, theme::fg("error").fg, "{name} error body");
            }
        }
    }

    #[test]
    fn linked_path_titles_carry_a_file_url() {
        init_test_theme();
        let root = Path::new("/work");
        for name in ["read", "edit", "write"] {
            let detail = tool_detail(name, json!({"path": "src/lib.rs"}));
            let linked = link_title_path(
                tool_call_title(&detail, Some(root)),
                &detail,
                Some(root),
                true,
            );
            assert_eq!(linked.spans[1].content, " ");
            assert_eq!(
                linked.spans[2].content,
                "\x1b]8;;file:///work/src/lib.rs\x1b\\src/lib.rs\x1b]8;;\x1b\\",
                "{name} links its path with an OSC8 file URL"
            );
            assert!(
                !linked.spans[0].content.contains("\x1b]8"),
                "{name} leaves the tool name unlinked"
            );
        }

        let spaced = tool_detail("read", json!({"path": "a b/c.rs"}));
        let linked = link_title_path(
            tool_call_title(&spaced, Some(root)),
            &spaced,
            Some(root),
            true,
        );
        assert!(
            linked.spans[2].content.contains("file:///work/a%20b/c.rs"),
            "the URL percent-encodes the path: {:?}",
            linked.spans[2].content
        );
        if cfg!(windows) {
            let drive = tool_detail("read", json!({"path": r"C:\work\a b.rs"}));
            assert_eq!(
                path_link_url(&drive, None, true).as_deref(),
                Some("file:///C:/work/a%20b.rs"),
                "a Windows drive path links the way pathToFileURL writes it"
            );
        }

        let plain = link_title_path(
            tool_call_title(&spaced, Some(root)),
            &spaced,
            Some(root),
            false,
        );
        assert_eq!(plain.spans[1].content, " a b/c.rs");
        assert!(
            path_link_url(&spaced, None, true).is_none(),
            "a relative path without a root has no URL"
        );
        assert!(
            path_link_url(&spaced, Some(root), false).is_none(),
            "a terminal without hyperlinks gets no URL"
        );
        assert!(
            path_link_url(
                &tool_detail("bash", json!({"command": "ls"})),
                Some(root),
                true
            )
            .is_none(),
            "bash links no path"
        );

        // The ANSI mirror links the same way, whether or not the test terminal advertises links.
        let detail = tool_detail("read", json!({"path": "src/lib.rs"}));
        for inset in [0usize, CARD_INSET] {
            let rendered =
                render_with_inset(&detail, false, false, 80, Some(root), "Ctrl+O", inset);
            let legacy = legacy_rows(&detail, false, false, 80, Some(root), "Ctrl+O", inset);
            assert_same_rows("linked read title", &rendered, &legacy, 80);
        }
    }

    #[test]
    fn windows_paths_split_into_the_url_parts_node_writes() {
        let parts = |path: &str| {
            let (start, rest) = windows_url_parts(path);
            format!("{start}|{rest}")
        };
        assert_eq!(parts(r"C:\work\src\lib.rs"), "/C:|/work/src/lib.rs");
        assert_eq!(
            parts(r"d:\work/mixed\a b.rs"),
            "/d:|/work/mixed/a b.rs",
            "either separator becomes a slash and the drive keeps its case"
        );
        assert_eq!(
            parts(r"\\?\C:\work\lib.rs"),
            "/C:|/work/lib.rs",
            "a verbatim drive path drops its prefix"
        );
        assert_eq!(
            parts(r"\\server\share\lib.rs"),
            "server|/share/lib.rs",
            "a UNC path puts the server in the host"
        );
        assert_eq!(
            parts(r"\\?\UNC\server\share\lib.rs"),
            "server|/share/lib.rs"
        );
        assert_eq!(
            parts(r"/work\src/lib.rs"),
            "|/work/src/lib.rs",
            "a path without a drive keeps its root"
        );
    }

    #[test]
    fn expanded_known_tool_cards_drop_the_input_arguments() {
        init_test_theme();
        let cases = [
            (
                "bash",
                json!({"command": "cargo test", "env": {"RUST_LOG": "debug"}}),
                "result row",
            ),
            (
                "read",
                json!({"path": "src/lib.rs", "offset": 3, "limit": 9}),
                "result row",
            ),
            (
                "edit",
                json!({"path": "src/lib.rs", "oldText": "old", "newText": "new"}),
                "result row",
            ),
            (
                "write",
                json!({"path": "out.txt", "content": "hello"}),
                "hello",
            ),
            (
                "grep",
                json!({"pattern": "fn main", "glob": "*.rs"}),
                "result row",
            ),
            (
                "find",
                json!({"pattern": "*.rs", "path": "src"}),
                "result row",
            ),
            ("ls", json!({"path": "docs", "limit": 20}), "result row"),
        ];
        for (name, input, result_row) in cases {
            let detail = with_output(tool_detail(name, input.clone()), "result row");
            let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));
            assert!(
                !rows
                    .iter()
                    .any(|row| row.contains("Input:") || row.contains('{') || row.contains('}')),
                "{name} prints its arguments: {rows:?}"
            );
            assert!(
                rows.iter().any(|row| row.trim_start() == result_row),
                "{name} prints its result: {rows:?}"
            );

            let bare = tool_detail(name, input);
            let bare_rows = card_texts(&render(&bare, true, false, 80, None, "Ctrl+O"));
            assert!(
                !bare_rows
                    .iter()
                    .any(|row| row.contains("Input:") || row.contains('{') || row.contains('}')),
                "{name} without output still prints no arguments: {bare_rows:?}"
            );
        }
    }

    #[test]
    fn expanded_read_card_shows_the_whole_highlighted_output() {
        init_test_theme();
        let body = format!(
            "fn main() {{\n{}",
            (1..=30)
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        );
        let detail = with_output(tool_detail("read", json!({"path": "src/main.rs"})), &body);
        let lines = render(&detail, true, false, 80, None, "Ctrl+O");
        let rows = card_texts(&lines);

        assert!(
            rows.iter().any(|row| row == " 30"),
            "the expanded card keeps every row: {rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("more lines")));
        assert!(rows.iter().any(|row| row == " fn main() {"));
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .any(|span| span.content == "fn" && span.style.fg == theme::fg("syntaxKeyword").fg),
            "the expanded body keeps the read highlighting"
        );
    }

    #[test]
    fn expanded_failed_read_card_shows_the_whole_error() {
        init_test_theme();
        let output = (1..=30)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let detail = failed(with_output(
            tool_detail("read", json!({"path": "notes.md"})),
            &output,
        ));
        let lines = render(&detail, true, false, 80, None, "Ctrl+O");
        let rows = card_texts(&lines);

        assert!(rows.iter().any(|row| row == " 30"), "{rows:?}");
        assert!(!rows.iter().any(|row| row.contains("more lines")));
        assert_eq!(lines[2].spans[1].style.fg, theme::fg("error").fg);
    }

    #[test]
    fn expanded_edit_card_shows_the_diff_without_the_result_line() {
        init_test_theme();
        let mut detail = with_output(
            tool_detail(
                "edit",
                json!({"path": "src/lib.rs", "oldText": "old", "newText": "new"}),
            ),
            "Successfully replaced 1 occurrence(s)",
        );
        detail.preview_details = Some(json!({
            "diff": "-old\n+new",
            "editDiff": {
                "path": "src/lib.rs",
                "replacementCount": 1,
                "addedLines": 1,
                "removedLines": 1
            }
        }));
        let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));

        assert!(rows.iter().any(|row| row == " -old"), "{rows:?}");
        assert!(rows.iter().any(|row| row == " +new"), "{rows:?}");
        assert!(!rows.iter().any(|row| row.contains("Successfully")));
        assert!(!rows.iter().any(|row| row.contains("Input:")));
    }

    #[test]
    fn expanded_edit_card_falls_back_to_the_result_without_a_diff() {
        init_test_theme();
        let detail = with_output(
            tool_detail(
                "edit",
                json!({"path": "src/lib.rs", "oldText": "a", "newText": "b"}),
            ),
            "No changes made to src/lib.rs",
        );
        let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));

        assert!(
            rows.iter()
                .any(|row| row == " No changes made to src/lib.rs"),
            "{rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("Input:")));
    }

    #[test]
    fn expanded_write_card_shows_the_whole_file_body() {
        init_test_theme();
        let content = (1..=15)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n\n";
        let detail = with_output(
            tool_detail("write", json!({"path": "out.txt", "content": content})),
            "Successfully wrote to out.txt",
        );
        let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));

        assert!(rows.iter().any(|row| row == " 15"), "{rows:?}");
        assert!(!rows.iter().any(|row| row.contains("more lines")));
        assert!(!rows.iter().any(|row| row.contains("Input:")));
    }

    #[test]
    fn expanded_write_error_card_shows_the_error_text() {
        init_test_theme();
        let detail = failed(with_output(
            tool_detail("write", json!({"path": "out.txt", "content": "body"})),
            "permission denied\nsecond row",
        ));
        let lines = render(&detail, true, false, 80, None, "Ctrl+O");
        let rows = card_texts(&lines);

        assert_eq!(rows[2], " permission denied");
        assert_eq!(rows[3], " second row");
        assert_eq!(lines[2].spans[1].style.fg, theme::fg("error").fg);
        assert!(
            !rows.iter().any(|row| row == " body"),
            "a failed write paints no file body: {rows:?}"
        );
    }

    #[test]
    fn expanded_search_and_list_cards_show_the_whole_output() {
        init_test_theme();
        let output = (1..=25)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        for (name, input) in [
            ("grep", json!({"pattern": "fn main", "path": "crates"})),
            ("find", json!({"pattern": "*.rs", "path": "src"})),
            ("ls", json!({"path": "docs"})),
        ] {
            let detail = with_output(tool_detail(name, input), &output);
            let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));
            assert!(
                rows.iter().any(|row| row == " 25"),
                "{name} keeps every row: {rows:?}"
            );
            assert!(
                !rows
                    .iter()
                    .any(|row| row.contains("more lines") || row.contains("Input:")),
                "{name}: {rows:?}"
            );
        }
    }

    #[test]
    fn expanded_bash_card_shows_the_whole_output_and_its_timer() {
        init_test_theme();
        let output = (1..=12)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let mut detail = with_output(
            tool_detail("bash", json!({"command": "cargo test"})),
            &output,
        );
        detail.duration_ms = Some(4200);
        let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));

        assert_eq!(rows[1], " bash · − Hide details");
        assert_eq!(rows[3], " 1");
        assert_eq!(rows[14], " 12");
        assert_eq!(rows[15], " Took 4.2s");
        assert_eq!(rows[16], "");
        assert!(
            !rows
                .iter()
                .any(|row| row.contains("earlier lines") || row.contains("Input:"))
        );
    }

    #[test]
    fn expanded_unknown_tool_card_keeps_the_input_json_and_labels() {
        init_test_theme();
        let detail = with_output(
            tool_detail("custom", json!({"query": "hello"})),
            "custom result",
        );
        let rows = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));

        assert_eq!(rows[2], " Input:");
        assert!(
            rows.iter().any(|row| row.contains("\"query\": \"hello\"")),
            "{rows:?}"
        );
        assert!(rows.iter().any(|row| row == " [tool result: custom]"));
        assert!(rows.iter().any(|row| row == " custom result"));

        let failed = failed(with_output(
            tool_detail("custom", json!({"query": "hello"})),
            "boom",
        ));
        let failed_rows = card_texts(&render(&failed, true, false, 80, None, "Ctrl+O"));
        assert!(failed_rows.iter().any(|row| row == " [tool error: custom]"));
        assert!(failed_rows.iter().any(|row| row == " boom"));
    }

    #[test]
    fn tool_durations_use_pis_seconds_minutes_hours_format() {
        init_test_theme();

        assert_eq!(format_tool_duration(4200), "4.2s");
        assert_eq!(format_tool_duration(90_000), "1m 30s");
        assert_eq!(format_tool_duration(7_384_000), "2h 3m 4s");
        assert_eq!(format_tool_duration(0), "0.0s");
        assert_eq!(
            format_tool_duration(59_900),
            "59.9s",
            "the last second below a minute still keeps its tenth"
        );
    }

    #[test]
    fn bash_card_ends_with_pis_timer_line() {
        init_test_theme();
        let bash = || with_output(tool_detail("bash", json!({"command": "cargo test"})), "ok");

        let mut took = bash();
        took.duration_ms = Some(4200);
        assert_eq!(
            card_texts(&render(&took, false, false, 80, None, "Ctrl+O")),
            ["", " $ cargo test", "", " ok", " Took 4.2s", ""]
        );
        let expanded = card_texts(&render(&took, true, false, 80, None, "Ctrl+O"));
        assert_eq!(expanded.last().map(String::as_str), Some(""));
        assert_eq!(expanded[expanded.len() - 2], " Took 4.2s");
        assert_eq!(expanded[expanded.len() - 3], " ok");

        let mut elapsed = running(bash());
        elapsed.duration_ms = Some(90_000);
        assert_eq!(
            card_texts(&render(&elapsed, false, false, 80, None, "Ctrl+O")),
            ["", " $ cargo test", "", " ok", " Elapsed 1m 30s", ""]
        );

        let mut read = with_output(tool_detail("read", json!({"path": "src/lib.rs"})), "text");
        read.duration_ms = Some(4200);
        for show_details in [false, true] {
            let rows = card_texts(&render(&read, show_details, false, 80, None, "Ctrl+O"));
            assert!(
                !rows.iter().any(|row| row.contains("Took"))
                    && !rows.iter().any(|row| row.contains("Elapsed")),
                "only bash reports a duration: {rows:?}"
            );
        }
    }

    #[test]
    fn tool_cards_spell_no_status_word() {
        init_test_theme();
        let cases = [
            running(with_output(
                tool_detail("bash", json!({"command": "cargo test"})),
                "compiling",
            )),
            failed(with_output(
                tool_detail("bash", json!({"command": "cargo test"})),
                "boom",
            )),
            with_output(tool_detail("read", json!({"path": "src/lib.rs"})), "text"),
            with_output(
                failed(tool_detail("read", json!({"path": "src/lib.rs"}))),
                "ENOENT",
            ),
        ];
        for detail in cases {
            for show_details in [false, true] {
                let rows = card_texts(&render(&detail, show_details, false, 80, None, "Ctrl+O"));
                for word in ["running", "completed", "failed", " ms"] {
                    assert!(
                        !rows.iter().any(|row| row.contains(word)),
                        "{} details {show_details} spells {word}: {rows:?}",
                        detail.name
                    );
                }
            }
        }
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

        let combined = render_tool_result_details(
            &json!({
                "fullOutputPath": "/tmp/out.log",
                "truncation": {"truncated": true, "omittedLines": 12}
            }),
            7,
        );
        assert_eq!(
            texts(&combined),
            ["[Full output: /tmp/out.log. Truncated: showing 7 of 19 lines]"]
        );

        assert_eq!(line_limited[0].spans[0].style, theme::fg("warning"));
        assert_eq!(byte_limited[0].spans[0].style, theme::fg("warning"));
        assert_eq!(full_output[0].spans[0].style, theme::fg("warning"));
    }

    fn tool_detail(name: &str, input: Value) -> ToolCallDetails {
        ToolCallDetails {
            name: name.to_owned(),
            input,
            output: None,
            output_newlines: 0,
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

    fn row_text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    }

    #[test]
    fn the_todo_preview_shows_the_active_form_while_a_step_runs() {
        let input = json!({"todos": [
            {"title": "Run the tests", "activeForm": "Running the tests", "status": "in_progress"},
            {"title": "Write the note", "status": "pending"}
        ]});
        let (lines, omitted) =
            collapsed_todo_list_preview(&input, Style::default()).expect("the checklist renders");
        let rows = lines.iter().map(row_text).collect::<Vec<_>>();
        assert_eq!(rows[0], "TODOs (0/2 completed):");
        assert_eq!(rows[1], "- [~] Running the tests");
        assert_eq!(rows[2], "- [ ] Write the note");
        assert_eq!(omitted, 0);
    }

    #[test]
    fn the_todo_preview_keeps_five_steps_and_counts_the_rest() {
        let todos = (1..=7)
            .map(|index| json!({"title": format!("Step {index}"), "status": "pending"}))
            .collect::<Vec<_>>();
        let (lines, omitted) =
            collapsed_todo_list_preview(&json!({"todos": todos}), Style::default())
                .expect("the checklist renders");
        assert_eq!(lines.len(), 6, "a heading and five steps");
        assert_eq!(omitted, 2);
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
        let mut streaming_duration = running(with_output(
            tool_detail("bash", json!({"command": "cargo test"})),
            "compiling",
        ));
        streaming_duration.duration_ms = Some(90_000);
        let mut truncated = tool_detail("bash", json!({"command": "cargo test"}));
        truncated.output_truncated = true;
        let mut truncated = with_output(truncated, "tail one\ntail two");
        truncated.preview_details =
            Some(json!({"truncation": {"truncated": true, "omittedBytes": 4096}}));
        let todo_titles = [
            ("Done item", "completed"),
            ("Second item", "pending"),
            ("Third item", "pending"),
            ("Fourth item", "pending"),
            ("Fifth item", "pending"),
            ("Sixth item", "pending"),
            ("Seventh item", "completed"),
        ];
        let mut todo = tool_detail(
            "todo",
            json!({"todos": todo_titles
                .iter()
                .map(|(title, status)| json!({"title": title, "status": status}))
                .collect::<Vec<_>>()}),
        );
        todo.output = Some("Plan updated · 7 steps (2 completed, 5 pending)".to_owned());
        let mut todo_empty = tool_detail("todo", json!({"todos": []}));
        todo_empty.output = Some("Plan updated · no steps".to_owned());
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
        let edit_running = running(tool_detail(
            "edit",
            json!({"path": "src/lib.rs", "oldText": "old", "newText": "new"}),
        ));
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
            ("bash streaming duration", streaming_duration),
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
            (
                "edit failed",
                failed(with_output(
                    tool_detail(
                        "edit",
                        json!({"path": "src/lib.rs", "oldText": "a", "newText": "b"}),
                    ),
                    "No changes made\nsecond row",
                )),
            ),
            ("edit expanded args", edit_expanded),
            ("edit running preview", edit_running),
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
    fn legacy_collapsed_todo_list_preview(input: &Value) -> Option<(Vec<String>, usize)> {
        const MAX_VISIBLE_ITEMS: usize = 5;

        let todos = input.get("todos")?.as_array()?;
        if todos.is_empty() {
            return Some((vec!["No TODO items.".to_owned()], 0));
        }
        let completed = todos
            .iter()
            .filter(|item| item.get("status").and_then(Value::as_str) == Some("completed"))
            .count();
        let mut preview = vec![format!("TODOs ({completed}/{} completed):", todos.len())];
        let mut omitted_items = 0;
        for item in todos.iter().take(MAX_VISIBLE_ITEMS) {
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let marker = match item.get("status").and_then(Value::as_str) {
                Some("completed") => "x",
                Some("in_progress") => "~",
                Some("blocked") => "!",
                _ => " ",
            };
            let shown = match item.get("activeForm").and_then(Value::as_str) {
                Some(active) if marker == "~" => active,
                _ => title,
            };
            preview.push(format!("- [{marker}] {shown}"));
            if let Some(details) = item.get("details").and_then(Value::as_str) {
                preview.push(format!("  {details}"));
            }
        }
        if todos.len() > MAX_VISIBLE_ITEMS {
            omitted_items = todos.len() - MAX_VISIBLE_ITEMS;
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
        let Some(lines) = write_content_lines(detail) else {
            return (Vec::new(), None);
        };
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
        path: Option<&str>,
        is_error: bool,
        tool_details_key: &str,
        background: &str,
    ) -> (Vec<String>, Option<String>) {
        const MAX_ERROR_LINES: usize = 10;

        if !is_error || output.is_empty() {
            return (Vec::new(), None);
        }
        let rows = legacy_read_rows(output, path, "error", background);
        let omitted_lines = rows.len().saturating_sub(MAX_ERROR_LINES);
        let preview = rows.into_iter().take(MAX_ERROR_LINES).collect();
        let notice =
            (omitted_lines > 0).then(|| legacy_more_lines_hint(omitted_lines, tool_details_key));
        (preview, notice)
    }

    /// Every row of a read body, highlighted like the collapsed error preview.
    fn legacy_read_rows(
        output: &str,
        path: Option<&str>,
        style: &str,
        background: &str,
    ) -> Vec<String> {
        let language = path.and_then(read_preview_language);
        let mut in_block_comment = false;
        output
            .lines()
            .map(|line| {
                let sanitized = sanitize_terminal_text(line);
                match &language {
                    Some(language) => {
                        let mut spans = markdown::highlight_tool_line(
                            language,
                            &sanitized,
                            &mut in_block_comment,
                        );
                        let band = theme::bg(background);
                        for span in &mut spans {
                            span.style = span.style.patch(band);
                        }
                        text::to_ansi(&[text::line(spans)])
                    }
                    None => theme::styled(Some(style), Some(background), &sanitized),
                }
            })
            .collect()
    }

    /// The expanded body of a result-first tool, before its details rows.
    fn legacy_expanded_result(
        detail: &ToolCallDetails,
        background: &str,
        width: usize,
        inset: usize,
    ) -> Vec<String> {
        let style = output_color(detail);
        let band_output = |output: &str| -> Vec<String> {
            if output.is_empty() {
                return Vec::new();
            }
            legacy_band_rows(
                &sanitize_terminal_text(output),
                style,
                background,
                width,
                inset,
            )
            .split('\n')
            .map(str::to_owned)
            .collect()
        };
        match detail.name.as_str() {
            "read" => legacy_read_rows(
                detail.output.as_deref().unwrap_or_default(),
                detail.input.get("path").and_then(Value::as_str),
                style,
                background,
            )
            .iter()
            .map(|row| legacy_band_row(row, background, width, inset))
            .collect(),
            "edit" => {
                let has_diff = detail.result_details.as_ref().is_some_and(has_edit_diff)
                    || detail.preview_details.as_ref().is_some_and(has_edit_diff);
                if has_diff {
                    Vec::new()
                } else {
                    band_output(detail.output.as_deref().unwrap_or_default())
                }
            }
            "write" if !detail.is_error => match write_content_lines(detail) {
                Some(lines) => lines
                    .into_iter()
                    .map(|line| {
                        legacy_band_row(
                            &theme::styled(
                                Some(style),
                                Some(background),
                                &sanitize_terminal_text(line),
                            ),
                            background,
                            width,
                            inset,
                        )
                    })
                    .collect(),
                None => band_output(detail.output.as_deref().unwrap_or_default()),
            },
            _ => band_output(detail.output.as_deref().unwrap_or_default()),
        }
    }

    /// The input diff the call stage paints before the server's preview diff arrives.
    fn legacy_collapsed_edit_preview(
        input: &Value,
        tool_details_key: &str,
        background: &str,
    ) -> Vec<String> {
        let Some((rows, hidden)) = edit_preview_rows(input) else {
            return Vec::new();
        };
        let mut lines = rows
            .into_iter()
            .map(|(marker, line)| {
                let color = match marker {
                    '+' => "toolDiffAdded",
                    '-' => "toolDiffRemoved",
                    _ => "toolDiffContext",
                };
                theme::styled(
                    Some(color),
                    Some(background),
                    &sanitize_terminal_text(&format!("{marker}{line}")),
                )
            })
            .collect::<Vec<_>>();
        if hidden > 0 {
            lines.push(theme::styled(
                Some("muted"),
                Some(background),
                &legacy_more_lines_hint(hidden, tool_details_key),
            ));
        }
        lines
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
        inset: usize,
    ) -> Vec<String> {
        let rendered = legacy_render_tool_call_details(
            detail,
            show_details,
            focused,
            width,
            workspace_root,
            tool_details_key,
            inset,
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
        inset: usize,
    ) -> String {
        let background = match (detail.finished, detail.is_error) {
            (false, _) => "toolPendingBg",
            (true, true) => "toolErrorBg",
            (true, false) => "toolSuccessBg",
        };
        if !show_details {
            let output_preview = detail.output.as_deref().unwrap_or_default();
            let output_lines = output_preview.lines().collect::<Vec<_>>();
            let remaining_lines = output_lines.len().saturating_sub(3);
            let generic_preview_lines = output_lines
                .iter()
                .take(3)
                .map(|line| (*line).to_owned())
                .collect::<Vec<_>>();
            let is_todo_list = detail.name == "todo";
            let (preview_start_notice, preview_lines, more_notice) = if is_todo_list {
                if let Some((preview, omitted_items)) =
                    legacy_collapsed_todo_list_preview(&detail.input)
                {
                    let more_notice =
                        (omitted_items > 0).then(|| format!("… {omitted_items} more TODO item(s)"));
                    (None, preview, more_notice)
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
                let path = detail.input.get("path").and_then(Value::as_str);
                let (preview, omitted_notice) = legacy_collapsed_read_preview(
                    output_preview,
                    path,
                    detail.is_error,
                    tool_details_key,
                    background,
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
            // The collapsed card is pi's `Box(1, 1, bg)`: a full-width blank row on either side
            // and every content row inset and filled to the width.
            let mut rows = vec![legacy_blank_row(background, width)];
            rows.push(legacy_band_row(
                &legacy_tool_call_title(detail, workspace_root, focused, background),
                background,
                width,
                inset,
            ));
            if detail.name == "bash" && !preview_lines.is_empty() {
                rows.push(legacy_blank_row(background, width));
            }
            if detail.name == "edit" && !detail.finished && detail.preview_details.is_none() {
                rows.extend(
                    legacy_collapsed_edit_preview(&detail.input, tool_details_key, background)
                        .iter()
                        .map(|row| legacy_band_row(row, background, width, inset)),
                );
            }
            if let Some(preview_start_notice) = preview_start_notice {
                rows.push(legacy_band_row(
                    &theme::styled(Some("muted"), Some(background), &preview_start_notice),
                    background,
                    width,
                    inset,
                ));
            }
            if !preview_lines.is_empty() {
                let output_color = if detail.is_error {
                    "error"
                } else {
                    "toolOutput"
                };
                rows.extend(preview_lines.iter().map(|line| {
                    if detail.name == "read" {
                        legacy_band_row(line, background, width, inset)
                    } else {
                        legacy_band_row(
                            &theme::styled(
                                Some(output_color),
                                Some(background),
                                &sanitize_terminal_text(line),
                            ),
                            background,
                            width,
                            inset,
                        )
                    }
                }));
                if let Some(more_notice) = more_notice {
                    rows.push(legacy_band_row(
                        &theme::styled(Some("muted"), Some(background), &more_notice),
                        background,
                        width,
                        inset,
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
                        inset,
                    )
                }));
                if let Some(notice) = notice {
                    rows.push(legacy_band_row(
                        &theme::styled(Some("muted"), Some(background), &notice),
                        background,
                        width,
                        inset,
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
                    inset,
                ));
            }
            if let Some(preview_details) = detail.preview_details.as_ref() {
                rows.extend(legacy_render_tool_result_details(
                    preview_details,
                    legacy_shown_lines(detail),
                    background,
                    width,
                    inset,
                ));
            }
            if let Some(timer) = bash_timer(detail) {
                rows.push(legacy_band_row(
                    &theme::styled(Some("muted"), Some(background), &timer),
                    background,
                    width,
                    inset,
                ));
            }
            rows.push(legacy_blank_row(background, width));
            return rows.join("\n");
        }

        let title = format!(
            "{}{}",
            if focused { "› " } else { "" },
            sanitize_single_line(&detail.name)
        );
        let mut expanded = format!(
            "{}\n{}\n",
            legacy_blank_row(background, width),
            legacy_band_row(
                &format!(
                    "{}{}",
                    theme::styled(Some("toolTitle"), Some(background), &title),
                    theme::styled(Some("muted"), Some(background), " · − Hide details")
                ),
                background,
                width,
                inset,
            ),
        );
        let result_only = shows_result_only(&detail.name);
        if result_only {
            if detail.name == "bash"
                && detail
                    .output
                    .as_deref()
                    .is_some_and(|output| !output.is_empty())
            {
                expanded.push_str(&legacy_blank_row(background, width));
                expanded.push('\n');
            }
            for row in legacy_expanded_result(detail, background, width, inset) {
                expanded.push_str(&row);
                expanded.push('\n');
            }
        } else {
            let input =
                serde_json::to_string_pretty(&detail.input).unwrap_or_else(|_| "{}".to_owned());
            expanded.push_str(&legacy_band_row(
                &theme::styled(Some("muted"), Some(background), "Input:"),
                background,
                width,
                inset,
            ));
            expanded.push('\n');
            expanded.push_str(&legacy_band_rows(
                &sanitize_terminal_text(&input),
                "toolOutput",
                background,
                width,
                inset,
            ));
            expanded.push('\n');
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
                            &format!("[{label}: {}]", sanitize_single_line(&detail.name))
                        ),
                        background,
                        width,
                        inset,
                    ),
                    legacy_band_rows(
                        &sanitize_terminal_text(output),
                        output_color(detail),
                        background,
                        width,
                        inset,
                    )
                ));
            }
        }
        if let Some(result_details) = detail.result_details.as_ref() {
            for line in legacy_render_tool_result_details(
                result_details,
                legacy_shown_lines(detail),
                background,
                width,
                inset,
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
                inset,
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
                inset,
            ));
            expanded.push('\n');
        }
        for (preview_index, image_preview) in detail.image_previews.iter().enumerate() {
            if preview_index > 0 {
                expanded.push('\n');
            }
            for (index, row) in image_preview.iter().enumerate() {
                if index > 0 {
                    expanded.push('\n');
                }
                expanded.push_str(&text::to_ansi(&[card_row(
                    row.clone(),
                    background,
                    width,
                    inset,
                )]));
            }
        }
        if expanded.ends_with('\n') {
            expanded.pop();
        }
        if let Some(timer) = bash_timer(detail) {
            expanded.push('\n');
            expanded.push_str(&legacy_band_row(
                &theme::styled(Some("muted"), Some(background), &timer),
                background,
                width,
                inset,
            ));
        }
        expanded.push('\n');
        expanded.push_str(&legacy_blank_row(background, width));
        expanded
    }

    /// The collapsed call line the frozen ANSI builder painted: the focused prefix, then pi's
    /// segments, each in its own token, with the tool name bold.
    fn legacy_tool_call_title(
        detail: &ToolCallDetails,
        workspace_root: Option<&Path>,
        focused: bool,
        background: &str,
    ) -> String {
        let segment = |token: &str, bold: bool, text: &str| {
            let styled = theme::styled(Some(token), Some(background), text);
            if bold {
                format!("\x1b[1m{styled}\x1b[22m")
            } else {
                styled
            }
        };
        let mut title = if focused {
            segment("toolTitle", false, "› ")
        } else {
            String::new()
        };
        let url = path_link_url(
            detail,
            workspace_root,
            crate::terminal_supports_hyperlinks(),
        );
        for (index, part) in crate::tool_title_segments(detail, workspace_root)
            .into_iter()
            .enumerate()
        {
            let mut text = part.text;
            if index == 1
                && let Some(url) = url.as_deref()
                && let Some(path) = text.strip_prefix(' ')
            {
                text = format!(" \x1b]8;;{url}\x1b\\{path}\x1b]8;;\x1b\\");
            }
            title.push_str(&segment(part.token, part.bold, &text));
        }
        if detail.name == "bash"
            && let Some(timeout) = detail.input.get("timeout").and_then(Value::as_u64)
        {
            title.push_str(&segment(
                "toolTitle",
                false,
                &format!(" (timeout {timeout}s)"),
            ));
        }
        title
    }

    /// The full-width blank row the card box paints on either side of a collapsed card.
    fn legacy_blank_row(background: &str, width: usize) -> String {
        theme::background(background, &" ".repeat(width))
    }

    /// One backgrounded card row: the inset column, the styled `row`, and the fill to `width` in
    /// the card background. A row without text is a full-width band.
    fn legacy_band_row(row: &str, background: &str, width: usize, inset: usize) -> String {
        let used = display_width(row);
        if used == 0 {
            return legacy_blank_row(background, width);
        }
        let fill = width.saturating_sub(used + inset);
        format!(
            "{}{row}{}",
            if inset > 0 {
                theme::background(background, &" ".repeat(inset))
            } else {
                String::new()
            },
            if fill > 0 {
                theme::background(background, &" ".repeat(fill))
            } else {
                String::new()
            }
        )
    }

    /// The rows of `text`, each styled in `foreground`/`background` and boxed as a card row.
    fn legacy_band_rows(
        text: &str,
        foreground: &str,
        background: &str,
        width: usize,
        inset: usize,
    ) -> String {
        text.split('\n')
            .map(|row| {
                legacy_band_row(
                    &theme::styled(Some(foreground), Some(background), row),
                    background,
                    width,
                    inset,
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

    fn legacy_render_tool_result_details(
        details: &Value,
        shown_lines: usize,
        background: &str,
        width: usize,
        inset: usize,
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
        for notice in tool_output_notices(details, shown_lines) {
            rows.push(run(Some("warning"), &notice));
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
            .map(|row| legacy_band_row(&row, background, width, inset))
            .collect()
    }
}
