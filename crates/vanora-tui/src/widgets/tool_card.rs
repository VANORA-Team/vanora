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

use crate::{
    TodoStatus, ToolCallDetails, sanitize_single_line, sanitize_terminal_text, theme,
    tool_call_title,
    widgets::{markdown, text},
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
    if let Some(preview) = crate::html_preview::preview_info(detail) {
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
                full_body(detail, &card),
                None,
                &card,
                view.focused,
                width,
            )
        } else {
            expanded(detail, view.focused, &card, width)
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
        Some(offset) if scrollable => {
            // The viewport keeps at least the collapsed card's height, so focusing it never
            // shrinks the card under the pointer.
            let collapsed_body = lines.len().saturating_sub(3);
            let (lines, geometry, rows) = viewport(
                detail,
                &card,
                collapsed_title(detail, workspace_root, &card),
                width,
                offset,
                collapsed_body,
                view.viewport_focused,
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
    offset: Option<usize>,
    collapsed_body: usize,
    focused: bool,
) -> (Vec<Line<'static>>, ViewportGeometry, Vec<Line<'static>>) {
    let rows = text::wrap_lines(&full_body(detail, card), inner);
    let total = rows.len().max(1);
    let height = collapsed_body
        .clamp(VIEWPORT_MIN_ROWS, VIEWPORT_MAX_ROWS)
        .min(total);
    let max = total - height;
    // A command's output is read from its end, the way its collapsed preview showed it.
    let start = offset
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
        crate::terminal_supports_hyperlinks(),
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
    focused: bool,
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
    let body = full_body(detail, card);
    frame_card(title, body, bash_timer(detail), card, focused, width)
}

/// The full card body: the call's result (or its input and result for a tool without a
/// result renderer), its details, notices and image previews.
fn full_body(detail: &ToolCallDetails, card: &CardStyle) -> Vec<Line<'static>> {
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
        if detail.output.is_some() {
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
        rows.push_lines(image_preview.clone());
        if image_preview
            .last()
            .is_none_or(|row| text::line_width(row) > 0)
        {
            rows.newline();
        }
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
    let questions = crate::ask_questions(&detail.input);
    if questions.is_empty() || detail.is_error {
        return None;
    }
    let answers = detail
        .result_details
        .as_ref()
        .and_then(|details| details.get("answers"))
        .and_then(|answers| {
            serde_json::from_value::<Vec<vanora_core::AskAnswer>>(answers.clone()).ok()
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

/// The expanded read body: every output row, highlighted like the collapsed error preview, with
/// any trailing read continuation notice kept muted instead of syntax-highlighted.
fn expanded_read_lines(output: &str, path: Option<&str>, style: Style) -> Vec<Line<'static>> {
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

/// Render the checklist a `todo` call submitted. The list is the tool's input, so the
/// preview never depends on the wording of the tool result.
pub(crate) fn collapsed_todo_list_preview(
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
        let (marker, marker_token, _) = super::plan::step_marker(status);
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

/// The collapsed write card's body: one row naming how many lines and bytes the call wrote and the
/// key that shows them. The file body itself waits for the expanded card.
pub(crate) fn collapsed_write_preview(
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
        && notice.ends_with(" to continue.]")
        && (notice.starts_with("[Showing lines ")
            || notice.contains(" more lines in file. Use offset="));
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
fn collapsed_read_preview_state(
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

/// The collapsed read card's body: on success, one row naming how many lines and bytes the call
/// read (or the loaded image summary) and the key that opens it; on error, up to ten lines of
/// output highlighted when the path names a known language.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn collapsed_read_preview(
    detail: &ToolCallDetails,
    tool_details_key: &str,
    style: Style,
) -> (Vec<Line<'static>>, Option<String>) {
    let (preview, notice, _) = collapsed_read_preview_state(detail, tool_details_key, style);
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
    tool_result_detail_rows(details, shown_lines, true)
}

/// The rows a details value paints. `raw_fallback` lets a value without a known shape print as
/// pretty JSON; a collapsed card passes `false`, so it never shows the raw dump.
fn tool_result_detail_rows(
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

#[cfg(test)]
mod tests {
    use ratatui::style::Modifier;
    use serde_json::json;

    use super::*;
    use crate::{display_width, widgets::init_test_theme};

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
            if let Some(rest) = row.strip_prefix("╭─ ").or_else(|| row.strip_prefix("╭❯ "))
            {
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

    /// The collapsed card title's painted parts, without the frame, the status icon and the fill.
    fn title_segments(detail: &ToolCallDetails) -> Vec<(String, Style)> {
        let top = &render(detail, false, false, 120, None, "Ctrl+O")[0];
        top.spans[3..top.spans.len() - 1]
            .iter()
            .filter(|span| !span.content.chars().all(|character| character == ' '))
            .map(|span| (span.content.to_string(), span.style))
            .collect()
    }

    /// The style a title segment paints in: the card rows keep the terminal background.
    fn title_style(token: &str, bold: bool) -> Style {
        let style = theme::fg(token);
        if bold {
            style.add_modifier(Modifier::BOLD)
        } else {
            style
        }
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
    fn collapsed_read_preview_summarises_instead_of_printing_the_body() {
        init_test_theme();
        let detail = with_output(
            tool_detail("read", json!({"path": "src/lib.rs"})),
            "line 1\nline 2",
        );
        let (preview, notice) = collapsed_read_preview(&detail, "Ctrl+O", theme::fg("toolOutput"));

        assert_eq!(texts(&preview), ["2 lines · 13B · ctrl+o to view"]);
        assert!(notice.is_none());

        let one = with_output(tool_detail("read", json!({"path": "a.txt"})), "x");
        assert_eq!(
            texts(&collapsed_read_preview(&one, "Ctrl+O", theme::fg("toolOutput")).0),
            ["1 line · 1B · ctrl+o to view"]
        );
    }

    #[test]
    fn collapsed_read_preview_strips_continuation_notice_and_marks_truncation() {
        init_test_theme();
        let sliced = with_output(
            tool_detail(
                "read",
                json!({"path": "src/session.rs", "offset": 10, "limit": 3}),
            ),
            "line 10\nline 11\n\n\n[42 more lines in file. Use offset=13 to continue.]",
        );
        let (preview, notice) = collapsed_read_preview(&sliced, "Ctrl+O", theme::fg("toolOutput"));
        assert!(notice.is_none());
        assert_eq!(
            texts(&preview),
            ["3 lines · 16B · ctrl+o to view"],
            "a trailing blank line inside a limited slice still counts as a line"
        );

        let mut truncated = with_output(
            tool_detail("read", json!({"path": "src/session.rs"})),
            "line 1\nline 2\n\n[Showing lines 1-2 of 5000. Use offset=3 to continue.]",
        );
        truncated.result_details = Some(json!({
            "truncation": { "truncated": true, "omittedLines": 4998 }
        }));
        let (preview, _) = collapsed_read_preview(&truncated, "Ctrl+O", theme::fg("toolOutput"));
        assert_eq!(
            texts(&preview),
            ["2 lines · 13B · truncated · ctrl+o to view"]
        );
        assert!(
            preview[0]
                .spans
                .iter()
                .any(|span| span.content == "truncated" && span.style == theme::fg("warning")),
            "the truncation marker paints in the warning color: {:?}",
            preview[0].spans
        );
    }

    #[test]
    fn collapsed_read_preview_handles_empty_running_and_image_reads() {
        init_test_theme();
        let running_read = running(tool_detail("read", json!({"path": "src/lib.rs"})));
        let card = render_card(&running_read, CardView::default(), 80, None, "Ctrl+O");
        assert_eq!(card_texts(&card.lines), ["read src/lib.rs", ""]);
        assert!(!card.scrollable);

        let empty_file = with_output(tool_detail("read", json!({"path": "empty.txt"})), "");
        let card = render_card(&empty_file, CardView::default(), 80, None, "Ctrl+O");
        assert_eq!(
            card_texts(&card.lines),
            ["read empty.txt", "0 lines · 0B", ""]
        );
        assert!(!card.scrollable);

        let plain_image = with_output(
            tool_detail("read", json!({"path": "shot.png"})),
            "Read image file [image/png]",
        );
        let card = render_card(&plain_image, CardView::default(), 80, None, "Ctrl+O");
        assert_eq!(
            card_texts(&card.lines),
            ["read shot.png", "Read image file [image/png]", ""]
        );
        assert!(!card.scrollable);

        let mut preview_image = plain_image;
        preview_image.output = Some(
            "Read image file [image/png]\n[Image resized from 1200x2670 to 899x2000.]".to_owned(),
        );
        preview_image
            .image_previews
            .push(vec![text::line(vec![text::plain("▀")])]);
        let card = render_card(&preview_image, CardView::default(), 80, None, "Ctrl+O");
        assert_eq!(
            card_texts(&card.lines),
            [
                "read shot.png",
                "Read image file [image/png]",
                "[Image resized from 1200x2670 to 899x2000.]",
                "▀",
                ""
            ]
        );
        assert!(!card.scrollable);
        let expanded = render_card(
            &preview_image,
            CardView {
                show_details: true,
                ..CardView::default()
            },
            80,
            None,
            "Ctrl+O",
        );
        assert_eq!(expanded.lines, card.lines);
    }

    #[test]
    fn collapsed_read_card_summarises_success_and_opens_a_highlighted_viewport() {
        init_test_theme();
        let read = with_output(
            tool_detail("read", json!({"path": "src/lib.rs"})),
            "fn main() {\n    let x = 1;\n}",
        );
        let collapsed = render_card(&read, CardView::default(), 80, None, "Ctrl+O");
        assert_eq!(
            card_texts(&collapsed.lines),
            ["read src/lib.rs", "3 lines · 28B · ctrl+o to view", ""]
        );
        assert!(
            collapsed.scrollable,
            "a successful read opens into a viewport"
        );

        let opened = render_card(
            &read,
            CardView {
                show_details: false,
                focused: false,
                viewport: Some(None),
                viewport_focused: true,
            },
            80,
            None,
            "Ctrl+O",
        );
        assert!(opened.viewport.is_some());
        let rows = card_texts(&opened.lines);
        assert_eq!(rows[0], "read src/lib.rs");
        assert_eq!(
            rows[1].trim_end_matches(['│', '┃']).trim_end(),
            "fn main() {"
        );
        assert_eq!(
            rows[2].trim_end_matches(['│', '┃']).trim_end(),
            "    let x = 1;"
        );
        assert_eq!(rows[3].trim_end_matches(['│', '┃']).trim_end(), "}");
        assert!(
            rows[1].ends_with('┃'),
            "the viewport paints its scrollbar: {rows:?}"
        );
        assert!(
            opened.lines[1]
                .spans
                .iter()
                .any(|span| span.content == "fn" && span.style.fg == theme::fg("syntaxKeyword").fg),
            "the viewport keeps the read syntax highlighting: {:?}",
            opened.lines[1].spans
        );

        let failed_read = failed(with_output(
            tool_detail("read", json!({"path": "src/lib.rs"})),
            "ENOENT: no such file",
        ));
        assert_eq!(
            card_texts(&render(&failed_read, false, false, 80, None, "Ctrl+O")),
            ["read src/lib.rs", "ENOENT: no such file", ""]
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
        assert_eq!(
            title_segments(&tool_detail(
                "workflow",
                json!({"action": "start", "title": "Status band review", "script": "return 1;"})
            )),
            [
                ("workflow".to_owned(), title_style("toolTitle", true)),
                (
                    " Status band review".to_owned(),
                    title_style("toolOutput", false)
                ),
            ]
        );
        assert_eq!(
            title_segments(&tool_detail(
                "workflow",
                json!({"action": "status", "run_id": "cell-550e8400-e29b-41d4-a716-446655440000"})
            )),
            [
                ("workflow".to_owned(), title_style("toolTitle", true)),
                (" status".to_owned(), title_style("toolOutput", false)),
            ],
            "workflow status titles never leak run_id"
        );
    }

    #[test]
    fn collapsed_read_preview_limits_errors_to_ten_lines() {
        init_test_theme();
        let output = (1..=12)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let detail = failed(with_output(
            tool_detail("read", json!({"path": "notes.md"})),
            &output,
        ));
        let (preview, notice) = collapsed_read_preview(&detail, "Ctrl+O", theme::fg("error"));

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
        let detail = failed(with_output(
            tool_detail("read", json!({"path": "src/main.rs"})),
            "fn main() {\n    let answer = 42;\n}",
        ));
        let (preview, notice) = collapsed_read_preview(&detail, "Ctrl+O", theme::fg("error"));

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
        let detail = failed(with_output(
            tool_detail("read", json!({"path": "notes.md"})),
            "fn main() {\n}",
        ));
        let (preview, _) = collapsed_read_preview(&detail, "Ctrl+O", theme::fg("error"));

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
    fn collapsed_write_preview_summarises_instead_of_printing_the_body() {
        init_test_theme();
        let content = (1..=13)
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n\n";
        let detail = tool_detail("write", json!({"path": "out.txt", "content": content}));
        let (preview, notice) = collapsed_write_preview(&detail, "Ctrl+O");

        assert_eq!(texts(&preview), ["13 lines · 31B · ctrl+o to view"]);
        assert_eq!(notice, None);
        let one = tool_detail("write", json!({"path": "a.txt", "content": "x"}));
        assert_eq!(
            texts(&collapsed_write_preview(&one, "Ctrl+O").0),
            ["1 line · 1B · ctrl+o to view"]
        );
    }

    #[test]
    fn a_collapsed_card_never_prints_raw_details() {
        init_test_theme();
        let mut detail = tool_detail("bash", json!({}));
        detail.preview_details = Some(json!({"arguments": "{\"command\""}));
        let rows = card_texts(&render(&detail, false, false, 80, None, "Ctrl+O"));
        assert!(
            !rows
                .iter()
                .any(|row| row.contains("Tool details") || row.contains("arguments")),
            "{rows:?}"
        );
        let expanded = card_texts(&render(&detail, true, false, 80, None, "Ctrl+O"));
        assert!(
            expanded.iter().any(|row| row.contains("[Tool details:")),
            "the expanded card still shows them: {expanded:?}"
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

        assert_eq!(card_texts(&lines), ["edit src/lib.rs", "-old", "+new", ""]);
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
                "$ cargo test",
                "... (3 earlier lines, Ctrl+O to expand)",
                "4",
                "5",
                "6",
                "7",
                "8",
                "",
            ]
        );

        assert_eq!(
            display_width(&texts(&hidden)[2]),
            80,
            "the notice row fills the frame"
        );
        assert_eq!(hidden[1].spans[1].style.fg, theme::fg("muted").fg);

        let complete = render(&bash("1\n2\n3"), false, false, 80, None, "Ctrl+O");
        assert_eq!(card_texts(&complete), ["$ cargo test", "1", "2", "3", ""]);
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
                assert_eq!(
                    expanded[0].spans[0].style.fg,
                    theme::fg("error").fg,
                    "{name} inset {inset} frames the card in the error color"
                );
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
                collapsed[0].spans[0].style.fg,
                theme::fg("error").fg,
                "{name} keeps the error frame"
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
            rows.iter().any(|row| row == "30"),
            "the expanded card keeps every row: {rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("more lines")));
        assert!(rows.iter().any(|row| row == "fn main() {"));
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .any(|span| span.content == "fn" && span.style.fg == theme::fg("syntaxKeyword").fg),
            "the expanded body keeps the read highlighting"
        );
    }

    #[test]
    fn expanded_read_card_keeps_continuation_notice_muted() {
        init_test_theme();
        let detail = with_output(
            tool_detail(
                "read",
                json!({"path": "src/main.rs", "offset": 1, "limit": 1}),
            ),
            "fn main() {}\n\n[40 more lines in file. Use offset=2 to continue.]",
        );
        let lines = render(&detail, true, false, 80, None, "Ctrl+O");
        let rows = card_texts(&lines);
        assert_eq!(
            rows,
            [
                "read · − Hide details",
                "fn main() {}",
                "",
                "[40 more lines in file. Use offset=2 to continue.]",
                "",
            ]
        );
        let notice_span = lines[3]
            .spans
            .iter()
            .find(|span| span.content.contains("40 more lines"))
            .expect("the continuation notice row");
        assert_eq!(notice_span.style.fg, theme::fg("muted").fg);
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

        assert!(rows.iter().any(|row| row == "30"), "{rows:?}");
        assert!(!rows.iter().any(|row| row.contains("more lines")));
        assert_eq!(lines[1].spans[1].style.fg, theme::fg("error").fg);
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

        assert!(rows.iter().any(|row| row == "-old"), "{rows:?}");
        assert!(rows.iter().any(|row| row == "+new"), "{rows:?}");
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
                .any(|row| row == "No changes made to src/lib.rs"),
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

        assert!(rows.iter().any(|row| row == "15"), "{rows:?}");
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

        assert_eq!(rows[1], "permission denied");
        assert_eq!(rows[2], "second row");
        assert_eq!(lines[1].spans[1].style.fg, theme::fg("error").fg);
        assert!(
            !rows.iter().any(|row| row == "body"),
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
                rows.iter().any(|row| row == "25"),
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

        assert_eq!(rows[0], "bash · − Hide details");
        assert_eq!(rows[1], "1");
        assert_eq!(rows[12], "12");
        assert_eq!(
            rows[13], "Took 4.2s",
            "the timer rides on the bottom border"
        );
        assert_eq!(rows.len(), 14);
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

        assert_eq!(rows[1], "Input:");
        assert!(
            rows.iter().any(|row| row.contains("\"query\": \"hello\"")),
            "{rows:?}"
        );
        assert!(rows.iter().any(|row| row == "[tool result: custom]"));
        assert!(rows.iter().any(|row| row == "custom result"));

        let failed = failed(with_output(
            tool_detail("custom", json!({"query": "hello"})),
            "boom",
        ));
        let failed_rows = card_texts(&render(&failed, true, false, 80, None, "Ctrl+O"));
        assert!(failed_rows.iter().any(|row| row == "[tool error: custom]"));
        assert!(failed_rows.iter().any(|row| row == "boom"));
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
            ["$ cargo test", "ok", "Took 4.2s"],
            "the timer rides on the bottom border"
        );
        let expanded = card_texts(&render(&took, true, false, 80, None, "Ctrl+O"));
        assert_eq!(expanded.last().map(String::as_str), Some("Took 4.2s"));
        assert_eq!(expanded[expanded.len() - 2], "ok");

        let mut elapsed = running(bash());
        elapsed.duration_ms = Some(90_000);
        assert_eq!(
            card_texts(&render(&elapsed, false, false, 80, None, "Ctrl+O")),
            ["$ cargo test", "ok", "Elapsed 1m 30s"]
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

    #[test]
    fn html_preview_card_hides_the_html_and_the_preview_id() {
        init_test_theme();
        let mut detail = tool_detail(
            "create_preview",
            json!({"html": "<script>example()</script>"}),
        );
        detail.result_details = Some(json!({
            "htmlPreview": {
                "id": "settings-layout",
                "title": "Settings layout",
                "revision": uuid::Uuid::new_v4(),
            }
        }));

        for expanded in [false, true] {
            let lines = render(&detail, expanded, false, 80, None, "F3");
            let rendered = lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(rendered.contains("Open preview"));
            assert!(!rendered.contains("<script>"));
            assert!(!rendered.contains("/preview"));
            assert!(!rendered.contains("settings-layout"));
        }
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
        assert_eq!(rows[0], "Plan 0/2 completed");
        assert_eq!(
            rows[1], "▸ Running the tests",
            "the running step is marked and read the way the pinned plan shows it"
        );
        assert_eq!(rows[2], "○ Write the note");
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

    #[test]
    fn cards_are_framed_to_the_full_width() {
        init_test_theme();
        let detail = with_output(tool_detail("bash", json!({"command": "cargo test"})), "ok");
        for inset in [0usize, CARD_INSET] {
            for expanded in [false, true] {
                let lines = render_with_inset(&detail, expanded, false, 40, None, "Ctrl+O", inset);
                let rows = texts(&lines);
                let (blank, framed) = rows.split_last().expect("a card has rows");
                assert!(blank.is_empty(), "the card ends on a blank row: {rows:?}");
                assert!(framed[0].starts_with("╭─ ✓ "), "{rows:?}");
                assert!(framed[0].ends_with('╮'), "{rows:?}");
                assert!(framed[framed.len() - 1].starts_with('╰'), "{rows:?}");
                assert!(framed[framed.len() - 1].ends_with('╯'), "{rows:?}");
                for row in &framed[1..framed.len() - 1] {
                    assert!(row.starts_with("│ ") && row.ends_with(" │"), "{row:?}");
                }
                for row in framed {
                    assert_eq!(display_width(row), 40, "{row:?} fills the width");
                }
            }
        }
        assert_eq!(
            card_texts(&render(&detail, false, false, 40, None, "Ctrl+O")),
            ["$ cargo test", "ok", ""]
        );
    }

    #[test]
    fn the_frame_and_the_icon_carry_the_call_state() {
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
        assert_eq!(card_texts(&finished), ["$ cargo test", "ok", "Took 1.2s"]);
        let running_card = render(
            &running(bash("compiling")),
            false,
            false,
            80,
            None,
            "Ctrl+O",
        );
        let failed_card = render(&failed(bash("boom")), false, false, 80, None, "Ctrl+O");
        for (card, border, icon, icon_token) in [
            (&finished, "borderMuted", "✓", "success"),
            (&running_card, "accent", "◌", "accent"),
            (&failed_card, "error", "✗", "error"),
        ] {
            assert_eq!(card[0].spans[0].style.fg, theme::fg(border).fg, "{border}");
            assert_eq!(card[0].spans[1].content, icon);
            assert_eq!(card[0].spans[1].style.fg, theme::fg(icon_token).fg);
            let bottom = &card[card.len() - 2];
            assert_eq!(bottom.spans[0].style.fg, theme::fg(border).fg);
            for line in card.iter() {
                for span in &line.spans {
                    assert!(
                        span.style
                            .bg
                            .is_none_or(|color| color == ratatui::style::Color::Reset),
                        "a card paints no background: {:?}",
                        texts(card)
                    );
                }
            }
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
    fn a_focused_card_is_framed_in_the_accent_color() {
        init_test_theme();
        let detail = with_output(tool_detail("bash", json!({"command": "ls"})), "a");
        let focused = render(&detail, false, true, 40, None, "Ctrl+O");
        assert!(
            texts(&focused)[0].starts_with("╭❯ ✓ "),
            "{:?}",
            texts(&focused)
        );
        assert_eq!(focused[0].spans[0].style.fg, theme::fg("accent").fg);
    }

    #[test]
    fn expanded_card_keeps_its_notices_inside_the_frame() {
        init_test_theme();
        let mut expandable =
            with_output(tool_detail("bash", json!({"command": "cargo test"})), "ok");
        expandable.output_truncated = true;
        let lines = render(&expandable, true, false, 60, None, "Ctrl+O");

        let rows = card_texts(&lines);
        assert_eq!(rows[0], "bash · − Hide details");
        assert_eq!(rows[1], "ok", "the expanded bash card prints its output");
        assert_eq!(rows[2], "[Earlier live output omitted from this preview.]");
        assert_eq!(display_width(&texts(&lines)[2]), 60);
        let notice = lines[2]
            .spans
            .iter()
            .find(|span| span.content.contains("Earlier live output"))
            .expect("the notice row");
        assert_eq!(notice.style.fg, theme::fg("muted").fg);
    }

    #[test]
    fn a_copy_of_an_expanded_card_leaves_out_its_hide_button() {
        init_test_theme();
        let detail = with_output(tool_detail("bash", json!({"command": "ls"})), "a\nb");
        let lines = render(&detail, true, false, 60, None, "Ctrl+O");
        let rows = lines.iter().map(text::copy_row_text).collect::<Vec<_>>();
        let copied = text::copied_text(rows.iter().map(|row| (row.as_str(), row.clone())));
        assert_eq!(copied.trim_end(), "bash\na\nb", "{copied:?}");
    }

    #[test]
    fn background_bash_card_tracks_running_then_settled_state_and_write_stdin_title() {
        init_test_theme();
        let mut transcript = crate::Transcript::default();
        transcript.record_tool_start(
            "call-bg".to_owned(),
            "bash".to_owned(),
            json!({"command": "cargo test --workspace"}),
        );
        transcript.record_tool_end(
            "call-bg",
            "compiling...\n\nProcess running with session ID cmd-99-0. An exit notification will arrive in this session."
                .to_owned(),
            false,
            Some(10_000),
            Some(json!({"sessionId": "cmd-99-0", "status": "running", "completionNotification": true})),
        );

        let bg_detail = transcript.tool_details.values().next().unwrap();
        let rendered = render(bg_detail, false, false, 70, None, "Ctrl+O");
        assert!(
            texts(&rendered)[0].starts_with("╭─ ● "),
            "background running bash must use ● instead of ✓: {:?}",
            texts(&rendered)
        );
        let rows = card_texts(&rendered);
        assert_eq!(rows[0], "$ cargo test --workspace");
        assert_eq!(rows[1], "compiling...");
        assert_eq!(rows.last().unwrap(), "Running in background");

        transcript.record_tool_start(
            "call-poll".to_owned(),
            "write_stdin".to_owned(),
            json!({"sessionId": "cmd-99-0"}),
        );
        transcript.record_tool_end(
            "call-poll",
            "test failed\n\nProcess exited with code 101".to_owned(),
            true,
            None,
            Some(json!({"sessionId": "cmd-99-0", "status": "exited", "exitCode": 101})),
        );

        let poll_detail = transcript.tool_details.get(&2).unwrap();
        let poll_collapsed = card_texts(&render(poll_detail, false, false, 70, None, "Ctrl+O"));
        assert_eq!(poll_collapsed[0], "bash (output) · cargo test --workspace");
        assert!(
            !poll_collapsed.iter().any(|row| row.contains("cmd-99-0")),
            "{poll_collapsed:?}"
        );
        let poll_expanded = card_texts(&render(poll_detail, true, false, 70, None, "Ctrl+O"));
        assert!(
            !poll_expanded
                .iter()
                .any(|row| row.contains("[Tool details:")),
            "internal process metadata must not dump raw JSON: {poll_expanded:?}"
        );

        let settled_bg = transcript.tool_details.get(&1).unwrap();
        let settled_lines = render(settled_bg, false, false, 70, None, "Ctrl+O");
        assert!(
            texts(&settled_lines)[0].starts_with("╭─ ✗ "),
            "settled non-zero background bash card must flip to ✗: {:?}",
            texts(&settled_lines)
        );
        assert!(
            !transcript.sync_background_processes(&[vanora_core::BackgroundProcessSnapshot {
                session_id: "cmd-99-0".to_owned(),
                command: "cargo test --workspace".to_owned(),
                working_directory: "/tmp".to_owned(),
                status: vanora_core::BackgroundProcessStatus::Exited,
                exit_code: Some(101),
                timed_out: false,
                started_at_ms: 1,
                ended_at_ms: Some(2),
                output_preview: "test failed".to_owned(),
            }])
        );
    }

    #[test]
    fn runtime_notifications_suppress_internal_wakeups_and_dedup_interrupted_notice() {
        let mut transcript = crate::Transcript::default();
        assert!(!crate::append_runtime_notification(
            &mut transcript,
            "Background process finished:\n{\"sessionId\":\"cmd-1\",\"exitCode\":0}"
        ));
        assert!(!crate::append_runtime_notification(
            &mut transcript,
            "Background subagent task 1234 is completed. Use task_get to collect its result."
        ));
        assert!(!crate::append_runtime_notification(
            &mut transcript,
            "Workflow wf-1234 finished."
        ));
        assert!(transcript.text.is_empty());

        assert!(crate::append_runtime_notification(
            &mut transcript,
            "[Team message from reviewer (550e8400-e29b-41d4-a716-446655440000)]\nLooks good!"
        ));
        assert!(
            !transcript.text.contains("[runtime]"),
            "{}",
            transcript.text
        );
        assert!(
            !transcript
                .text
                .contains("550e8400-e29b-41d4-a716-446655440000"),
            "{}",
            transcript.text
        );
        assert!(
            transcript.text.contains("Team message from reviewer")
                && transcript.text.contains("Looks good!"),
            "{}",
            transcript.text
        );

        assert!(crate::append_interrupted_notice(
            &mut transcript,
            Some("Operation aborted")
        ));
        assert!(!crate::append_interrupted_notice(&mut transcript, None));
        assert_eq!(transcript.text.matches("■ Interrupted").count(), 1);
    }
}
