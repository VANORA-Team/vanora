//! The collapsed and expanded tool card rows.
//!
//! A collapsed card summarises the call and previews its output per tool, an
//! expanded card shows the full result in its place, and an image read shows the
//! result inline. A tool without a renderer falls back to its JSON arguments.
//! Cards are rows of spans, so the transcript wraps and paints them without
//! re-parsing ANSI.

use std::{borrow::Cow, path::Path};

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use serde_json::Value;

use crate::tui::{
    ImageCellSize, ToolCallDetails, sanitize_single_line, sanitize_terminal_text, theme,
    tool_call_title, widgets::text,
};

mod details;
mod previews;

#[cfg(test)]
mod tests;

pub(crate) use details::format_size;
use details::{output_shown_lines, render_tool_result_details, tool_result_detail_rows};
use previews::{
    collapsed_bash_preview, collapsed_edit_preview, collapsed_read_preview_state,
    collapsed_search_preview, collapsed_todo_list_preview, collapsed_write_preview,
    expanded_read_lines, has_edit_diff, more_lines_hint, session_search_hits, session_search_rows,
    write_content_lines,
};

/// How one call state dresses its card: the frame color and the status icon in the title.
///
/// A running call is framed in the accent color behind `◌`, a finished one in the muted border
/// color behind a green `✓`, and a failed one in the error color behind `✗`, so the state reads
/// from the frame before the title does. Neither mark has an emoji presentation, so no terminal
/// paints it two columns wide.
struct CardStyle {
    border: &'static str,
    icon: &'static str,
    icon_token: &'static str,
}

fn detail_runs_in_background(detail: &ToolCallDetails) -> bool {
    if !detail.finished || detail.is_error {
        return false;
    }
    let Some(details) = detail.result_details.as_ref() else {
        return false;
    };
    let status = details.get("status").and_then(Value::as_str);
    match detail.name.as_str() {
        "bash" | "write_stdin" => status == Some("running"),
        "agent" => {
            details.get("taskId").is_some()
                && matches!(status, None | Some("running") | Some("cancelling"))
        }
        "workflow" => {
            details.get("run_id").is_some()
                && matches!(status, None | Some("running") | Some("queued"))
        }
        _ => status == Some("running"),
    }
}

fn detail_was_cancelled(detail: &ToolCallDetails) -> bool {
    detail.finished
        && !detail.is_error
        && detail
            .result_details
            .as_ref()
            .and_then(|details| details.get("status"))
            .and_then(Value::as_str)
            == Some("cancelled")
}

fn clean_card_output(detail: &ToolCallDetails) -> Cow<'_, str> {
    let Some(output) = detail.output.as_deref() else {
        return Cow::Borrowed("");
    };
    match detail.name.as_str() {
        "bash" | "write_stdin" => {
            if let Some((prefix, _)) = output.split_once("\n\nProcess running with session ID ") {
                return Cow::Borrowed(prefix);
            }
            if let Some(rest) = output.strip_prefix("Process running with session ID ")
                && rest
                    .lines()
                    .next()
                    .is_some_and(|line| !line.trim().is_empty())
            {
                return Cow::Borrowed("(running in background)");
            }
            if detail.name == "write_stdin"
                && let Some(prefix) = output.strip_suffix("\n\nProcess exited with code 0")
            {
                if prefix == "(no new output)" {
                    return Cow::Borrowed("Exited with code 0");
                }
                return Cow::Borrowed(prefix);
            }
            Cow::Borrowed(output)
        }
        "agent"
            if (output.starts_with("Started background subagent task ")
                || output.starts_with("Resumed background subagent task "))
                && detail
                    .result_details
                    .as_ref()
                    .is_some_and(|details| details.get("taskId").is_some()) =>
        {
            let status = detail
                .result_details
                .as_ref()
                .and_then(|details| details.get("status"))
                .and_then(Value::as_str);
            let headline = match status {
                Some("completed") => "Completed in background · view in /sidebar",
                Some("failed") => "Failed in background · view in /sidebar",
                Some("cancelled") => "Stopped",
                Some("interrupted") => "Interrupted",
                _ => "Running in background · view in /sidebar",
            };
            if let Some((_, warning)) = output.split_once("\n\n") {
                Cow::Owned(format!("{headline}\n\n{warning}"))
            } else {
                Cow::Borrowed(headline)
            }
        }
        "workflow"
            if output.starts_with("Started workflow ")
                && detail
                    .result_details
                    .as_ref()
                    .is_some_and(|details| details.get("run_id").is_some()) =>
        {
            let status = detail
                .result_details
                .as_ref()
                .and_then(|details| details.get("status"))
                .and_then(Value::as_str);
            Cow::Borrowed(match status {
                Some("completed") => "Completed · view in /sidebar",
                Some("failed") => "Failed · view in /sidebar",
                Some("cancelled") => "Stopped",
                Some("queued") => "Queued · view in /sidebar",
                _ => "Running in background · view in /sidebar",
            })
        }
        _ => Cow::Borrowed(output),
    }
}

impl CardStyle {
    fn of(detail: &ToolCallDetails) -> Self {
        if !detail.finished {
            Self {
                border: "accent",
                icon: "◌",
                icon_token: "accent",
            }
        } else if detail_runs_in_background(detail) {
            Self {
                border: "accent",
                icon: "●",
                icon_token: "accent",
            }
        } else if detail.is_error {
            Self {
                border: "error",
                icon: "✗",
                icon_token: "error",
            }
        } else if detail_was_cancelled(detail) {
            Self {
                border: "borderMuted",
                icon: "■",
                icon_token: "warning",
            }
        } else {
            Self {
                border: "borderMuted",
                icon: "✓",
                icon_token: "success",
            }
        }
    }

    /// The style a card row paints `foreground` in. The frame carries the state, so the rows keep
    /// the terminal background.
    fn row(&self, foreground: &str) -> Style {
        theme::fg(foreground)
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

/// The rows one tool call paints, framed in a rounded box `width` columns wide.
///
/// `inset` was the padding of pi's tinted card box; the frame keeps its own one-column padding
/// inside the border, so the value no longer moves the rows.
pub(crate) fn render_with_inset(
    detail: &ToolCallDetails,
    show_details: bool,
    focused: bool,
    width: usize,
    workspace_root: Option<&Path>,
    tool_details_key: &str,
    inset: usize,
) -> Vec<Line<'static>> {
    let _ = inset.min(CARD_INSET);
    render_card(
        detail,
        CardView {
            show_details,
            focused,
            viewport: None,
            viewport_focused: false,
            image_cell_size: None,
        },
        width,
        workspace_root,
        tool_details_key,
    )
    .lines
}

/// How a card is shown: collapsed, expanded, or collapsed and opened into a scrolled viewport.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CardView {
    pub(crate) show_details: bool,
    pub(crate) focused: bool,
    /// `Some` while the reader opened the collapsed card into a viewport: the first body row it
    /// shows, or `None` for the card's own starting place (the end of a command's output, the top
    /// of anything else). A viewport stays open after the card loses focus.
    pub(crate) viewport: Option<Option<usize>>,
    /// Whether the viewport has the focus the wheel and Esc act on; it is framed in the accent
    /// color while it does.
    pub(crate) viewport_focused: bool,
    pub(crate) image_cell_size: Option<ImageCellSize>,
}

/// Where a viewport's window sits in the card body it scrolls, as its render laid it out.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ViewportGeometry {
    /// The body rows the window shows at once.
    pub(crate) height: usize,
    /// The furthest first row the window can show.
    pub(crate) max: usize,
    /// The first row the window shows.
    pub(crate) start: usize,
}

impl ViewportGeometry {
    /// The rows of the whole body.
    pub(crate) fn total(self) -> usize {
        self.height + self.max
    }

    /// The scrollbar thumb: its first row within the window, and how many rows it covers, the
    /// share of the body the window shows.
    pub(crate) fn thumb(self) -> (usize, usize) {
        let total = self.total().max(1);
        let rows = (self.height * self.height / total).clamp(1, self.height.max(1));
        let start = (self.start * (self.height - rows) + self.max / 2)
            .checked_div(self.max)
            .unwrap_or(0);
        (start, rows)
    }

    /// The first row a thumb dragged to window row `thumb_start` shows.
    pub(crate) fn start_for_thumb(self, thumb_start: usize) -> usize {
        let (_, rows) = self.thumb();
        let track = self.height.saturating_sub(rows);
        (thumb_start.min(track) * self.max + track / 2)
            .checked_div(track)
            .unwrap_or(0)
            .min(self.max)
    }
}

/// A card's rows, whether its collapsed form hides content a viewport can scroll to, and, for a
/// viewport, where its window sits and the whole wrapped body it scrolls (for a copy of text
/// selected inside it).
pub(crate) struct CardRows {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) scrollable: bool,
    pub(crate) viewport: Option<ViewportGeometry>,
    pub(crate) viewport_rows: Option<std::sync::Arc<Vec<Line<'static>>>>,
}

/// The fewest and the most body rows a card's viewport shows at once.
const VIEWPORT_MIN_ROWS: usize = 8;
const VIEWPORT_MAX_ROWS: usize = 16;

/// The rows one tool call paints in `view`.
pub(crate) fn render_card(
    detail: &ToolCallDetails,
    view: CardView,
    width: usize,
    workspace_root: Option<&Path>,
    tool_details_key: &str,
) -> CardRows {
    let card = CardStyle::of(detail);
    let width = frame_inner_width(width);
    if let Some(preview) = crate::tui::html_preview::preview_info(detail) {
        let label = text::span(
            theme::fg("accent").add_modifier(ratatui::style::Modifier::UNDERLINED),
            "Open preview",
        );
        let lines = frame_card(
            vec![text::span(
                card.row("toolTitle"),
                sanitize_single_line(&preview.title),
            )],
            vec![text::line(vec![label])],
            None,
            &card,
            view.focused,
            width,
        );
        return CardRows {
            lines,
            scrollable: false,
            viewport: None,
            viewport_rows: None,
        };
    }
    let inline_image = detail.shows_image_inline();
    if inline_image || view.show_details {
        let lines = if inline_image {
            frame_card(
                collapsed_title(detail, workspace_root, &card),
                full_body(detail, &card, width, view.image_cell_size),
                None,
                &card,
                view.focused,
                width,
            )
        } else {
            expanded(detail, view, &card, width)
        };
        return CardRows {
            lines,
            scrollable: false,
            viewport: None,
            viewport_rows: None,
        };
    }
    let (lines, scrollable) = collapsed(
        detail,
        view.focused,
        width,
        workspace_root,
        tool_details_key,
        &card,
    );
    match view.viewport {
        Some(_) if scrollable => {
            // The viewport keeps at least the collapsed card's height, so focusing it never
            // shrinks the card under the pointer.
            let collapsed_body = lines.len().saturating_sub(3);
            let (lines, geometry, rows) = viewport(
                detail,
                &card,
                collapsed_title(detail, workspace_root, &card),
                width,
                view,
                collapsed_body,
            );
            CardRows {
                lines,
                scrollable,
                viewport: Some(geometry),
                viewport_rows: Some(std::sync::Arc::new(rows)),
            }
        }
        _ => CardRows {
            lines,
            scrollable,
            viewport: None,
            viewport_rows: None,
        },
    }
}

/// A card opened into a viewport: its whole body in a window of rows, with a scrollbar on the
/// right rail and the visible range in the bottom border. A focused viewport is framed in the
/// accent color; one that lost focus keeps its window and scroll position in the card's own
/// frame. Returns the rows, where the window sits, and the whole wrapped body.
fn viewport(
    detail: &ToolCallDetails,
    card: &CardStyle,
    title: Vec<Span<'static>>,
    inner: usize,
    view: CardView,
    collapsed_body: usize,
) -> (Vec<Line<'static>>, ViewportGeometry, Vec<Line<'static>>) {
    let focused = view.viewport_focused;
    let rows = text::wrap_lines(&full_body(detail, card, inner, view.image_cell_size), inner);
    let total = rows.len().max(1);
    let height = collapsed_body
        .clamp(VIEWPORT_MIN_ROWS, VIEWPORT_MAX_ROWS)
        .min(total);
    let max = total - height;
    // A command's output is read from its end, the way its collapsed preview showed it.
    let start = view
        .viewport
        .flatten()
        .unwrap_or(if matches!(detail.name.as_str(), "bash" | "write_stdin") {
            max
        } else {
            0
        })
        .min(max);
    let geometry = ViewportGeometry { height, max, start };
    let window = rows
        .get(start..(start + height).min(rows.len()))
        .unwrap_or_default()
        .to_vec();
    let border = if focused {
        theme::fg("accent").add_modifier(ratatui::style::Modifier::BOLD)
    } else {
        theme::fg(card.border)
    };
    let mut heading = vec![
        text::span(
            text::frame_decoration(theme::fg(card.icon_token)),
            card.icon,
        ),
        text::span(text::frame_decoration(Style::default()), " "),
    ];
    heading.extend(title);
    let hint = if focused {
        "wheel scrolls · esc leaves"
    } else {
        "click to scroll"
    };
    let meta = format!("{}–{} of {total} · {hint}", start + 1, start + window.len());
    let mut lines = text::framed_box(
        heading,
        &window,
        Some(text::span(theme::fg("dim"), meta)),
        border,
        focused.then_some("╭❯ "),
        inner,
    );
    // The right rail doubles as the scrollbar: the thumb covers the share of the body on screen.
    let (thumb_start, thumb_rows) = geometry.thumb();
    let thumb_style = if focused {
        theme::fg("accent").add_modifier(ratatui::style::Modifier::BOLD)
    } else {
        theme::fg("muted")
    };
    for (index, line) in lines.iter_mut().skip(1).take(height).enumerate() {
        if let Some(rail) = line.spans.last_mut() {
            let thumb = index >= thumb_start && index < thumb_start + thumb_rows;
            *rail = text::span(
                text::decoration(if thumb {
                    thumb_style
                } else {
                    theme::fg("borderMuted")
                }),
                if thumb { " ┃" } else { " │" },
            );
        }
    }
    (lines, geometry, rows)
}

/// The title a collapsed card's top border carries: the call, its path or pattern, and a bash
/// command's timeout.
fn collapsed_title(
    detail: &ToolCallDetails,
    workspace_root: Option<&Path>,
    card: &CardStyle,
) -> Vec<Span<'static>> {
    let mut title = link_title_path(
        tool_call_title(detail, workspace_root),
        detail,
        workspace_root,
        crate::tui::terminal_supports_hyperlinks(),
    )
    .spans;
    if detail.name == "bash"
        && let Some(timeout) = detail.input.get("timeout").and_then(Value::as_u64)
    {
        title.push(text::span(
            card.row("toolTitle"),
            format!(" (timeout {timeout}s)"),
        ));
    }
    title
}

/// The collapsed card and whether it leaves out content its viewport can scroll to: earlier or
/// later output rows, or a read or written file's body.
fn collapsed(
    detail: &ToolCallDetails,
    focused: bool,
    width: usize,
    workspace_root: Option<&Path>,
    tool_details_key: &str,
    card: &CardStyle,
) -> (Vec<Line<'static>>, bool) {
    let output_style = card.row(if detail.is_error {
        "error"
    } else {
        "toolOutput"
    });
    let cleaned_output = clean_card_output(detail);
    let output_preview = cleaned_output.as_ref();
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
    let mut read_hides_content = false;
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
                    (omitted_items > 0).then(|| format!("⋯ {omitted_items} more")),
                )
            },
        )
    } else if detail.name == "bash" || detail.name == "write_stdin" {
        let (preview, notice) =
            collapsed_bash_preview(output_preview, width, tool_details_key, output_style);
        (notice, preview, None)
    } else if detail.name == "read" {
        let (preview, notice, hides) =
            collapsed_read_preview_state(detail, tool_details_key, output_style);
        read_hides_content = hides;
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
    } else if let Some(hits) = session_search_hits(detail) {
        let notice = (!hits.is_empty()).then(|| {
            let count = hits.len();
            let noun = if count == 1 { "match" } else { "matches" };
            format!(
                "{count} {noun} · {} to view",
                tool_details_key.to_lowercase()
            )
        });
        (None, session_search_rows(&hits, Some(width)), notice)
    } else if detail.name == "write" {
        let (preview, notice) = collapsed_write_preview(detail, tool_details_key);
        (None, preview, notice)
    } else if let Some(rows) = (detail.name == "ask")
        .then(|| ask_rows(detail, card))
        .flatten()
    {
        (None, rows, None)
    } else {
        (
            None,
            generic_preview(),
            (remaining_lines > 0).then(|| more_lines_hint(remaining_lines, tool_details_key)),
        )
    };

    let title = collapsed_title(detail, workspace_root, card);
    let hides_content = !is_todo_list
        && (preview_start_notice.is_some()
            || (more_notice.is_some() && !preview_lines.is_empty())
            || read_hides_content
            || (detail.name == "write"
                && !detail.is_error
                && write_content_lines(detail).is_some()));
    let mut lines = Vec::new();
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
        lines.extend(tool_result_detail_rows(
            preview_details,
            output_shown_lines(detail),
            false,
        ));
    }
    (
        frame_card(title, lines, bash_timer(detail), card, focused, width),
        hides_content,
    )
}

fn expanded(
    detail: &ToolCallDetails,
    view: CardView,
    card: &CardStyle,
    width: usize,
) -> Vec<Line<'static>> {
    let mut title = if detail.name == "write_stdin" {
        collapsed_title(detail, None, card)
    } else {
        vec![text::span(
            card.row("toolTitle")
                .add_modifier(ratatui::style::Modifier::BOLD),
            sanitize_single_line(&detail.name),
        )]
    };
    // The hide button is a control, not part of the card's text: a selection skips it and a
    // copy leaves it out.
    title.push(text::span(
        text::decoration(card.row("muted")),
        " · − Hide details",
    ));
    let body = full_body(detail, card, width, view.image_cell_size);
    frame_card(title, body, bash_timer(detail), card, view.focused, width)
}

/// The full card body: the call's result (or its input and result for a tool without a
/// result renderer), its details, notices and image previews.
fn full_body(
    detail: &ToolCallDetails,
    card: &CardStyle,
    width: usize,
    image_cell_size: Option<ImageCellSize>,
) -> Vec<Line<'static>> {
    let mut rows = Rows::new();
    let result_only = shows_result_only(&detail.name);
    if result_only {
        push_expanded_result(detail, card, &mut rows);
    } else {
        let input = serde_json::to_string_pretty(&detail.input).unwrap_or_else(|_| "{}".to_owned());
        rows.push_styled(card.row("muted"), "Input:");
        rows.newline();
        rows.push_styled(card.row("toolOutput"), &sanitize_terminal_text(&input));
        rows.newline();
        let cleaned = clean_card_output(detail);
        if let Some(hits) = session_search_hits(detail) {
            rows.push_lines(session_search_rows(&hits, None));
            rows.newline();
        } else if detail.output.is_some() {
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
                &sanitize_terminal_text(&cleaned),
            );
            rows.newline();
        }
    }
    let shown_lines = output_shown_lines(detail);
    // An `ask` card already painted its answers from the details.
    if let Some(result_details) = detail
        .result_details
        .as_ref()
        .filter(|_| detail.name != "ask")
    {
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
        rows.push_lines(image_preview.rows(width, image_cell_size));
    }
    let mut body = rows.finish();
    while body.last().is_some_and(|row| text::line_width(row) == 0) {
        body.pop();
    }
    body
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

/// The tools whose call line links its path, the way pi's `linkPath` does for read/edit/write.
const LINKED_PATH_TOOLS: [&str; 3] = ["read", "edit", "write"];

/// The columns a card frame takes around its rows.
const FRAME_COLUMNS: usize = text::FRAME_COLUMNS;
/// The narrowest card the frame is drawn for.
const MIN_FRAME_WIDTH: usize = 12;

/// The width the rows inside a card's frame wrap to.
fn frame_inner_width(width: usize) -> usize {
    width.max(MIN_FRAME_WIDTH) - FRAME_COLUMNS
}

/// Frames a card's rows in a rounded box whose rows are `inner` columns wide (the width the rows
/// were laid out for, see [`frame_inner_width`]).
///
/// The top border carries the status icon and `title`, the bottom border the `meta` text (the
/// bash timer). A focused card is framed in the accent color with `❯` in its corner.
fn frame_card(
    title: Vec<Span<'static>>,
    body: Vec<Line<'static>>,
    meta: Option<String>,
    card: &CardStyle,
    focused: bool,
    inner: usize,
) -> Vec<Line<'static>> {
    let border = if focused {
        theme::fg("accent").add_modifier(ratatui::style::Modifier::BOLD)
    } else {
        theme::fg(card.border)
    };
    let mut heading = vec![
        text::span(
            text::frame_decoration(theme::fg(card.icon_token)),
            card.icon,
        ),
        text::span(text::frame_decoration(Style::default()), " "),
    ];
    heading.extend(title);
    text::framed_box(
        heading,
        &body,
        meta.map(|meta| text::span(theme::fg("dim"), meta)),
        border,
        focused.then_some("╭❯ "),
        inner,
    )
}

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

/// pi's bash timing line: `Elapsed 4.2s` while the command streams, `Took 4.2s` once it ends, or
/// `Running in background` while a background process, agent or workflow is still active.
fn bash_timer(detail: &ToolCallDetails) -> Option<String> {
    if detail_runs_in_background(detail) {
        return Some("Running in background".to_owned());
    }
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
const RESULT_FIRST_TOOLS: [&str; 11] = [
    "bash",
    "write_stdin",
    "read",
    "edit",
    "write",
    "grep",
    "find",
    "ls",
    "create_preview",
    "publish_preview",
    "ask",
];

/// An `ask` card's rows: each question, with the answer it got under it, or a note that the call
/// is still waiting or went on without waiting. A failed call, and one recorded before forms that
/// returned its answer as plain text, keep the generic preview of their output.
fn ask_rows(detail: &ToolCallDetails, card: &CardStyle) -> Option<Vec<Line<'static>>> {
    let questions = crate::tui::ask_questions(&detail.input);
    if questions.is_empty() || detail.is_error {
        return None;
    }
    let answers = detail
        .result_details
        .as_ref()
        .and_then(|details| details.get("answers"))
        .and_then(|answers| {
            serde_json::from_value::<Vec<crate::runtime::AskAnswer>>(answers.clone()).ok()
        });
    let deferred = detail
        .output
        .as_deref()
        .and_then(|output| serde_json::from_str::<Value>(output).ok())
        .is_some_and(|output| output["status"] == "pending");
    let note = match (&answers, detail.finished) {
        (Some(_), _) => None,
        (None, false) => Some("waiting for your answers"),
        (None, true) if deferred => {
            Some("asked without waiting · your answers show below once given")
        }
        (None, true) => return None,
    };
    let mut rows = Vec::new();
    for (index, question) in questions.iter().enumerate() {
        rows.push(styled_row(
            card.row("muted"),
            format!("? {}", sanitize_single_line(&question.question)),
        ));
        if let Some(answer) = answers.as_ref().and_then(|answers| answers.get(index)) {
            rows.push(styled_row(
                card.row("toolOutput"),
                format!("  → {}", sanitize_single_line(&answer.summary())),
            ));
        }
    }
    rows.extend(note.map(muted_row));
    Some(rows)
}

/// Whether `name` names a tool whose expanded card shows its result on its own.
fn shows_result_only(name: &str) -> bool {
    RESULT_FIRST_TOOLS.contains(&name)
}

/// The token an output row paints in: the error colour once the call failed.
fn output_color(detail: &ToolCallDetails) -> &'static str {
    // Pi paints bash output in the normal tool-output colour even when the command failed; the
    // error card background carries the failure. Other tools paint the failing text in `error`.
    if detail.is_error && detail.name != "bash" && detail.name != "write_stdin" {
        "error"
    } else {
        "toolOutput"
    }
}

/// The expanded body of a result-first tool: its result instead of the input arguments.
fn push_expanded_result(detail: &ToolCallDetails, card: &CardStyle, rows: &mut Rows) {
    let output_style = card.row(output_color(detail));
    let cleaned = clean_card_output(detail);
    let push_output = |rows: &mut Rows, output: &str| {
        if output.is_empty() {
            return;
        }
        rows.push_styled(output_style, &sanitize_terminal_text(output));
        rows.newline();
    };
    match detail.name.as_str() {
        "ask" => match ask_rows(detail, card) {
            Some(lines) => {
                rows.push_lines(lines);
                rows.newline();
            }
            None => push_output(rows, &cleaned),
        },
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
                push_output(rows, &cleaned);
            }
        }
        "write" if !detail.is_error => match write_content_lines(detail) {
            Some(lines) => {
                for line in lines {
                    rows.push_styled(output_style, &sanitize_terminal_text(line));
                    rows.newline();
                }
            }
            None => push_output(rows, &cleaned),
        },
        _ => push_output(rows, &cleaned),
    }
}
