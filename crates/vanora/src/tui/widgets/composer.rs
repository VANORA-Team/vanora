//! The composer rows: the editor borders, the input rows, the per-state hint and
//! the autocomplete menu.
//!
//! These rows were ANSI strings painted straight into cells; they build spans here
//! instead, so the styling travels as data. The `legacy_*` builders in the tests are
//! frozen copies of the strings they replaced.

use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::tui::{
    AccessConfirmation, AccessPanel, App, ImageCellSize, ImagePlacement, InteractionKind,
    PromptLayout, PromptSelection, RemoteAccess, RemoteGrantPermission, RunState, display_width,
    highlight_selection_columns, keymap, prompt_selection_columns, sanitize_single_line,
    sanitize_terminal_text, theme, widgets::text,
};

/// Attachment labels are part of the editor presentation, independent of
/// the text sent to the model.
pub(crate) fn attachment_labels(app: &App, width: usize, cursor: bool) -> Line<'static> {
    let labels = (1..=app.pending_images.len())
        .map(|index| format!("[Image #{index}]"))
        .collect::<Vec<_>>()
        .join(" ");
    let room = width.saturating_sub(usize::from(cursor));
    let (labels, _) = crate::tui::truncate_fragment_to_width(&labels, room);
    let mut spans = vec![text::span(theme::fg("accent"), labels)];
    if cursor {
        spans.push(text::span(
            theme::fg("text").add_modifier(Modifier::REVERSED),
            " ",
        ));
    }
    text::line(spans)
}

/// Paint one compact strip of bordered thumbnails. The placements are
/// relative to the strip until the frame positions it above the prompt.
pub(crate) fn attachment_previews(
    app: &App,
    width: usize,
    max_rows: usize,
    cell_size: ImageCellSize,
) -> (Vec<Line<'static>>, Vec<ImagePlacement>) {
    if !app.show_images || app.block_images || max_rows < 3 {
        return (Vec::new(), Vec::new());
    }
    let mut cache = app.pending_image_previews.borrow_mut();
    let thumbnails = cache.for_images(&app.pending_images);
    let mut rows = Vec::<Vec<Span<'static>>>::new();
    let mut placements = Vec::new();
    let mut column = 0;
    for thumbnail in thumbnails.iter().flatten() {
        let (columns, height) = cell_size.fit(thumbnail.dimensions, 6, 3);
        let (columns, height) = (usize::from(columns), usize::from(height));
        if height + 2 > max_rows || column + columns + 2 > width {
            continue;
        }
        let x = column;
        let border = theme::fg("borderMuted");
        rows.resize_with(rows.len().max(height + 2), Vec::new);
        for (y, row) in rows.iter_mut().enumerate().take(height + 2) {
            let previous_width: usize = row.iter().map(|span| display_width(&span.content)).sum();
            if x > previous_width {
                row.push(text::plain(" ".repeat(x - previous_width)));
            }
            if y == 0 || y == height + 1 {
                let (left, right) = if y == 0 {
                    ('┌', '┐')
                } else {
                    ('└', '┘')
                };
                row.push(text::span(
                    border,
                    format!("{left}{}{right}", "─".repeat(columns)),
                ));
            } else {
                row.push(text::span(border, "│"));
                row.push(text::plain(" ".repeat(columns)));
                row.push(text::span(border, "│"));
            }
        }
        placements.push(ImagePlacement {
            area: Rect::new((x + 1) as u16, 1, columns as u16, height as u16),
            raster: thumbnail.raster.clone(),
        });
        column += columns + 4;
    }
    (rows.into_iter().map(text::line).collect(), placements)
}

/// The columns the composer's left border rail (`│ `) takes in front of every body row.
pub(crate) const FRAME_LEFT_WIDTH: usize = 2;
/// What an empty editor invites the reader to type.
pub(crate) const PLACEHOLDER: &str = "Ask Vanora anything…";

/// Whether a modal, picker, overlay, full-screen page, or view-only mode is open over the composer.
pub(crate) fn composer_overlay_open(app: &App) -> bool {
    app.is_view_only()
        || app.access_panel.is_some()
        || app.login.is_some()
        || app.im_setup.is_some()
        || app.mcp_picker.is_some()
        || app.host_picker.is_some()
        || app.host_tasks.is_open()
        || app.model_picker.is_some()
        || app.role_model_picker.is_some()
        || app.theme_picker.is_some()
        || app.permission_preset_picker.is_some()
        || app.thinking_picker.is_some()
        || app.model_thinking_picker.is_some()
        || app.session_picker.is_some()
        || app.settings_picker.is_some()
        || app.warnings_picker.is_some()
        || app.trust_picker.is_some()
        || app.local_workspace_trust.is_some()
        || app.side_question_picker.is_some()
        || app.goal_input_owned()
        || app.goal_confirmation.is_some()
        || app.compact_confirm.is_some()
        || app.bug_report_prompt.is_some()
        || app.undo_dialog.is_some()
        || app.branch_picker.is_some()
        || app.branch_summary_picker.is_some()
        || app.branch_summary_editor.is_some()
        || app.tree_label_edit.is_some()
        || app.scoped_models_editor.is_some()
        || app.durable_panel.is_some()
        || crate::tui::tui_plugins::is_open(app)
        || app.show_todos
        || app.show_info_page
}

/// Whether an overlay, full-screen panel, focused card, view-only session, or the agents sidebar
/// owns keyboard focus instead of the composer.
pub(crate) fn composer_unfocused(app: &App) -> bool {
    composer_overlay_open(app)
        || app.tool_detail_focus.is_some()
        || (app.state != RunState::AwaitingInteraction && (app.sidebar_focused || app.show_team))
}

/// The border style of the composer's rounded frame.
///
/// The frame normally shares the calm `borderMuted` hairline of finished tool cards so the
/// context gauge's rule runs across the top edge without a seam. When typing addresses a subagent
/// run or answers an agent question, the frame shifts to `accent` to mark the mode.
pub(crate) fn frame_border_style(app: &App) -> Style {
    if !composer_unfocused(app) {
        if app.subagent_steer.is_some()
            && matches!(app.state, RunState::Editing | RunState::Running)
        {
            return theme::fg("accent");
        }
        if app.state == RunState::AwaitingInteraction
            && app
                .current_interaction()
                .is_some_and(|request| matches!(request.kind(), InteractionKind::Question { .. }))
        {
            return theme::fg("accent");
        }
    }
    theme::fg("borderMuted")
}

/// The right-rail scrollbar thumb range `(start_row, thumb_rows)` when a multi-line prompt
/// overflows its visible window, matching the formula scrolled tool cards use.
fn scrollbar_thumb(first_line: usize, visible: usize, total: usize) -> Option<(usize, usize)> {
    if total <= visible || visible == 0 {
        return None;
    }
    let max = total - visible;
    let start_line = first_line.min(max);
    let rows = (visible * visible / total).clamp(1, visible);
    let start = (start_line * (visible - rows) + max / 2)
        .checked_div(max)
        .unwrap_or(0);
    Some((start, rows))
}

/// Wraps one content row in the composer's rounded side rails (`│ ... │`), with `margin` outer
/// spaces on the left and `padding` inner blank columns inside each rail.
///
/// `thumb` paints the right rail as a scrollbar thumb (`┃`), matching scrolled tool cards.
pub(crate) fn frame_body_line(
    app: &App,
    row: Line<'static>,
    margin: usize,
    box_width: usize,
    padding: usize,
    thumb: bool,
) -> Line<'static> {
    if box_width < text::FRAME_COLUMNS {
        let mut spans = Vec::new();
        if margin > 0 {
            spans.push(text::plain(" ".repeat(margin)));
        }
        let clipped = text::clip(row, u16::try_from(box_width).unwrap_or(u16::MAX));
        spans.extend(clipped.spans);
        return text::line(spans);
    }
    let inner = box_width - text::FRAME_COLUMNS;
    let content_room = inner.saturating_sub(padding * 2);
    let clipped = text::clip(row, u16::try_from(content_room).unwrap_or(u16::MAX));
    let used = text::line_width(&clipped);
    let fill = content_room.saturating_sub(used);
    let border = frame_border_style(app);
    let (right_glyph, right_style) = if thumb {
        let style = if border == theme::fg("accent") {
            theme::fg("accent").add_modifier(Modifier::BOLD)
        } else {
            theme::fg("muted")
        };
        (" ┃", style)
    } else {
        (" │", border)
    };
    let mut spans = Vec::with_capacity(clipped.spans.len() + 5);
    if margin > 0 {
        spans.push(text::plain(" ".repeat(margin)));
    }
    spans.push(text::span(border, "│ "));
    if padding > 0 {
        spans.push(text::plain(" ".repeat(padding)));
    }
    spans.extend(clipped.spans);
    if fill + padding > 0 {
        spans.push(text::plain(" ".repeat(fill + padding)));
    }
    spans.push(text::span(right_style, right_glyph));
    text::line(spans)
}

/// Wraps every visible editor row in the composer's rounded side rails (`│ ... │`).
///
/// When `scroll` reports `(first_line, visible_rows, total_lines)` with more lines than fit, the
/// right rail doubles as a scrollbar thumb (`┃`) over the visible rows.
pub(crate) fn frame_rows(
    app: &App,
    rows: Vec<Line<'static>>,
    margin: usize,
    box_width: usize,
    padding: usize,
    scroll: Option<(usize, usize, usize)>,
) -> Vec<Line<'static>> {
    let thumb = scroll.and_then(|(first, visible, total)| scrollbar_thumb(first, visible, total));
    rows.into_iter()
        .enumerate()
        .map(|(offset, row)| {
            let on_thumb =
                thumb.is_some_and(|(start, len)| offset >= start && offset < start + len);
            frame_body_line(app, row, margin, box_width, padding, on_thumb)
        })
        .collect()
}

/// The key hint shown in the composer's bottom border when the editor owns focus.
fn bottom_border_hint(app: &App) -> Vec<Span<'static>> {
    if composer_unfocused(app) || hint_row(app).is_some() {
        return Vec::new();
    }
    if !matches!(app.state, RunState::Editing | RunState::Running) {
        return Vec::new();
    }
    if app.subagent_steer.is_some() {
        return vec![
            text::span(theme::fg("accent"), "esc"),
            text::span(theme::fg("dim").add_modifier(Modifier::ITALIC), " cancel"),
        ];
    }
    if app.is_message_only() {
        return vec![
            text::span(theme::fg("accent"), "message-only"),
            text::span(
                theme::fg("dim").add_modifier(Modifier::ITALIC),
                " · /chat · /advise",
            ),
        ];
    }
    let keys = app.keymap.current();
    let Some(key) = keys
        .action_keys(keymap::THINKING_CYCLE)
        .first()
        .map(|key| key.to_lowercase())
    else {
        return Vec::new();
    };
    vec![
        text::span(theme::fg("accent"), key),
        text::span(
            theme::fg("dim").add_modifier(Modifier::ITALIC),
            " to change thinking",
        ),
    ]
}

/// The bottom border of the composer's rounded frame (`╰─── ... ─╯`), carrying the visible line
/// range while a multi-line prompt is scrolled and the contextual key hint on its right side.
pub(crate) fn bottom_border(
    app: &App,
    margin: usize,
    box_width: usize,
    scroll: Option<(usize, usize, usize)>,
) -> Line<'static> {
    let border = frame_border_style(app);
    let mut spans = Vec::new();
    if margin > 0 {
        spans.push(text::plain(" ".repeat(margin)));
    }
    if box_width < 2 {
        spans.push(text::span(border, "─".repeat(box_width)));
        return text::line(spans);
    }
    let scroll_span = scroll
        .filter(|(_, visible, total)| *total > *visible && *visible > 0)
        .map(|(first, visible, total)| {
            let end = (first + visible).min(total);
            text::span(theme::fg("dim"), format!("{}–{end} of {total}", first + 1))
        });
    let hint_spans = bottom_border_hint(app);
    let span_width = |items: &[Span<'static>]| -> usize {
        items
            .iter()
            .map(|span| display_width(span.content.as_ref()))
            .sum()
    };
    // Prefer both scroll range and key hint, then the scroll range alone, then the hint alone.
    let meta: Vec<Span<'static>> = match (scroll_span, hint_spans.is_empty()) {
        (Some(range), false) => {
            let mut both = vec![range.clone(), text::span(theme::fg("dim"), " · ")];
            both.extend(hint_spans.iter().cloned());
            if span_width(&both) + 6 <= box_width {
                both
            } else if display_width(range.content.as_ref()) + 6 <= box_width {
                vec![range]
            } else {
                Vec::new()
            }
        }
        (Some(range), true) => {
            if display_width(range.content.as_ref()) + 6 <= box_width {
                vec![range]
            } else {
                Vec::new()
            }
        }
        (None, false) => {
            if span_width(&hint_spans) + 6 <= box_width {
                hint_spans
            } else {
                Vec::new()
            }
        }
        (None, true) => Vec::new(),
    };
    let meta_width = span_width(&meta);
    if !meta.is_empty() && meta_width + 6 <= box_width {
        spans.push(text::span(
            border,
            format!("╰{} ", "─".repeat(box_width - 5 - meta_width)),
        ));
        spans.extend(meta);
        spans.push(text::span(border, " ─╯"));
    } else {
        spans.push(text::span(
            border,
            format!("╰{}╯", "─".repeat(box_width - 2)),
        ));
    }
    text::line(spans)
}

/// The input row of an empty editor: the cursor and either the subagent steer target or the
/// placeholder text.
pub(crate) fn placeholder_row(app: &App, width: usize) -> Line<'static> {
    let cursor = text::span(theme::fg("text").add_modifier(Modifier::REVERSED), " ");
    let mut spans = vec![cursor];
    // A message addressed to a subagent run says so where it is typed.
    if let Some(steer) = &app.subagent_steer {
        let verb = if steer.follow_up {
            "Follow up"
        } else {
            "Steer"
        };
        let room = width.saturating_sub(2);
        let label = format!("{verb} {} · Esc cancel", sanitize_single_line(&steer.label));
        let (label, _) = crate::tui::truncate_fragment_to_width(&label, room);
        spans.push(text::span(
            theme::fg("accent").add_modifier(Modifier::ITALIC),
            label,
        ));
        return text::line(spans);
    }
    let placeholder_width = display_width(PLACEHOLDER);
    if width > placeholder_width + 1 {
        spans.push(text::span(
            theme::fg("dim").add_modifier(Modifier::ITALIC),
            PLACEHOLDER,
        ));
    }
    text::line(spans)
}

/// The prompt input rows visible for `layout`, scrolled to the cursor row and padded to `width`.
///
/// `selection` paints the prompt's screen selection with the `selectedBg` token; it never changes
/// the text or the layout.
pub(crate) fn prompt_rows(
    layout: &PromptLayout,
    rows: usize,
    width: usize,
    selection: Option<(&str, &PromptSelection)>,
) -> Vec<Line<'static>> {
    input_rows(
        layout,
        rows,
        width,
        theme::fg("text"),
        |_, _, _| "",
        selection,
    )
}

/// The interaction-question input rows: the `? ` label, the scroll marker and the same cursor.
pub(crate) fn interaction_rows(
    layout: &PromptLayout,
    rows: usize,
    width: usize,
) -> Vec<Line<'static>> {
    input_rows(
        layout,
        rows,
        width,
        theme::style(None, None),
        |line_index, visible_row, scroll| {
            if line_index == 0 {
                "? "
            } else if visible_row == 0 && scroll > 0 {
                "↑ "
            } else {
                "  "
            }
        },
        None,
    )
}

/// The row under the editor content for every state that shows a hint instead of the prompt.
///
/// An interaction never lands here: its keys belong to a hint row of their own, above the
/// editor, so the editor keeps its input rows for the answer the reader is typing.
pub(crate) fn hint_row(app: &App) -> Option<Line<'static>> {
    if let Some(panel) = &app.access_panel {
        return Some(text::line(vec![text::plain(access_panel_controls(panel))]));
    }
    match app.state {
        RunState::Editing | RunState::Running | RunState::AwaitingInteraction => None,
        _ => {
            let keys = app.keymap.current();
            Some(text::line(vec![text::plain(format!(
                " {} new · {} switch · {} close · Ctrl+W delete word · Esc/q close ",
                keys.display_keys(keymap::TAB_NEW),
                keys.display_keys(keymap::TAB_NEXT),
                keys.display_keys(keymap::TAB_CLOSE),
            ))]))
        }
    }
}

/// Keeps the answers docked while the document supplies room for the full text of a tall panel.
pub(crate) fn interaction_layout(
    app: &App,
    width: usize,
    max_rows: usize,
) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    let Some(request) = app.current_interaction() else {
        return (Vec::new(), Vec::new());
    };
    let panel = interaction_panel(app, request.kind(), width);
    if panel.len() <= max_rows {
        return (panel, Vec::new());
    }
    let mut controls = compact_interaction_banner(app, request.kind());
    let page_hint = " · PgUp/PgDn details";
    if let Some(keys) = controls.get_mut(1) {
        if text::line_width(keys) + display_width(page_hint) <= width {
            keys.spans.push(text::span(theme::fg("dim"), page_hint));
        } else {
            keys.spans
                .insert(0, text::span(theme::fg("dim"), " PgUp details ·"));
        }
    }
    controls.truncate(max_rows);
    (controls, panel)
}

#[cfg(test)]
pub(crate) fn interaction_banner(app: &App, width: usize, max_rows: usize) -> Vec<Line<'static>> {
    interaction_layout(app, width, max_rows).0
}

/// One answer an approval offers: the key that picks it, what it does, and its color.
struct PanelOption {
    key: &'static str,
    label: &'static str,
    token: &'static str,
}

/// The approval's answers on one row: the selected one is a solid chip in its color, the others
/// show their key in that color and their label in muted text.
fn option_row(options: &[PanelOption], selected: usize) -> Line<'static> {
    let mut spans = Vec::new();
    for (index, option) in options.iter().enumerate() {
        if index > 0 {
            spans.push(text::plain("   "));
        }
        if index == selected {
            spans.push(text::span(
                theme::fg(option.token).add_modifier(Modifier::REVERSED | Modifier::BOLD),
                format!(" {} {} ", option.key, option.label),
            ));
        } else {
            spans.push(text::span(
                theme::fg(option.token).add_modifier(Modifier::BOLD),
                format!(" {}", option.key),
            ));
            spans.push(text::span(
                theme::fg("muted"),
                format!(" {} ", option.label),
            ));
        }
    }
    text::line(spans)
}

fn panel_text(value: &str, style: Style) -> Vec<Line<'static>> {
    sanitize_terminal_text(value)
        .split('\n')
        .map(|row| text::line(vec![text::span(style, row.to_owned())]))
        .collect()
}

/// The most columns a question's tab takes in the panel title.
const QUESTION_TAB_COLUMNS: usize = 18;

/// `text` cut to `width` columns, ending in `…` when it had to be cut.
fn clip_with_ellipsis(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_owned();
    }
    let (kept, _) = crate::tui::truncate_fragment_to_width(text, width.saturating_sub(1));
    format!("{kept}…")
}

/// The question panel's title: `? Question` for a single question, and for a form one tab per
/// question, the current one solid and a confirmed one checked. A form whose tabs do not fit
/// names its place instead. A question the agent keeps working past says so.
fn question_panel_title(
    app: &App,
    questions: &[crate::runtime::AskQuestion],
    current: usize,
    deferred: bool,
    inner: usize,
) -> Vec<Span<'static>> {
    let mut title = vec![text::span(
        theme::fg("accent").add_modifier(Modifier::BOLD),
        "?",
    )];
    let header = |index: usize| {
        let question = &questions[index];
        let label = question
            .header
            .as_deref()
            .map(sanitize_single_line)
            .unwrap_or_else(|| format!("Q{}", index + 1));
        clip_with_ellipsis(&label, QUESTION_TAB_COLUMNS)
    };
    if questions.len() < 2 {
        title.push(text::span(
            theme::fg("text").add_modifier(Modifier::BOLD),
            " Question",
        ));
        if let Some(header) = questions
            .first()
            .and_then(|question| question.header.as_deref())
        {
            title.push(text::span(
                theme::fg("muted"),
                format!(" · {}", sanitize_single_line(header)),
            ));
        }
    } else {
        let mut tabs = Vec::new();
        for index in 0..questions.len() {
            let label = header(index);
            tabs.push(text::plain(" "));
            if index == current {
                tabs.push(text::span(
                    theme::fg("accent").add_modifier(Modifier::REVERSED | Modifier::BOLD),
                    format!(" {label} "),
                ));
            } else if app.ask_form.draft(index).confirmed {
                tabs.push(text::span(theme::fg("success"), format!("✓ {label}")));
            } else {
                tabs.push(text::span(theme::fg("muted"), label));
            }
        }
        // The frame keeps six columns around its title.
        if text::line_width(&text::line(tabs.clone())) + 2 <= inner.saturating_sub(2) {
            title.extend(tabs);
        } else {
            title.push(text::span(
                theme::fg("text").add_modifier(Modifier::BOLD),
                format!(" Question {} of {}", current + 1, questions.len()),
            ));
            title.push(text::span(
                theme::fg("muted"),
                format!(" · {}", header(current)),
            ));
        }
    }
    if deferred {
        title.push(text::span(theme::fg("dim"), " · agent keeps working"));
    }
    title
}

/// The row every question ends with, for an answer in the reader's own words: a prompt to type
/// one, or the first line of what is typed on the editor row below. Typing moves the highlight
/// onto it. A multi-select question checks it once there are words; on a single-choice question
/// words kept while an option is highlighted are added to that option, which `+` marks.
fn own_answer_row_line(
    app: &App,
    multi_select: bool,
    selected: bool,
    inner: usize,
) -> Line<'static> {
    let typed = app.interaction_input.trim();
    let marker = if multi_select {
        if typed.is_empty() { "[ ] " } else { "[x] " }
    } else if selected || typed.is_empty() {
        "✎ "
    } else {
        "+ "
    };
    let mut spans = vec![
        text::span(
            theme::fg("accent").add_modifier(Modifier::BOLD),
            if selected { "❯ " } else { "  " },
        ),
        text::span(
            theme::fg(if selected || !typed.is_empty() {
                "accent"
            } else {
                "dim"
            }),
            marker,
        ),
    ];
    let room = inner.saturating_sub(2 + display_width(marker));
    if typed.is_empty() {
        spans.push(text::span(
            theme::fg(if selected { "muted" } else { "dim" }).add_modifier(Modifier::ITALIC),
            clip_with_ellipsis("Type your own answer", room),
        ));
    } else {
        let mut lines = typed.lines();
        let first = sanitize_single_line(lines.next().unwrap_or_default());
        let shown = if lines.next().is_some() {
            format!("{first} …")
        } else {
            first
        };
        spans.push(text::span(
            theme::fg("text").add_modifier(Modifier::BOLD),
            clip_with_ellipsis(&shown, room),
        ));
    }
    text::line(spans)
}

/// The question panel's rows and its key hint: the question, then its options with the highlight
/// and, for a multi-select question, the checks, then the own-answer row. The highlight stays in
/// view while words are typed, since an option and the reader's own words answer together.
fn question_panel_body(
    app: &App,
    questions: &[crate::runtime::AskQuestion],
    current: usize,
    deferred: bool,
    inner: usize,
) -> (Vec<Line<'static>>, String) {
    let question = &questions[current];
    let draft = app.ask_form.draft(current);
    let mut body = panel_text(&question.question, theme::fg("text"));
    let own_row = crate::tui::own_answer_row(question);
    let highlighted = app.interaction_choice.min(own_row);
    body.push(text::line(Vec::new()));
    for (index, option) in question.options.iter().enumerate() {
        let selected = index == highlighted;
        let marker = if question.multi_select {
            if draft.checked.contains(&index) {
                "[x] ".to_owned()
            } else {
                "[ ] ".to_owned()
            }
        } else {
            format!("{} ", index + 1)
        };
        let marker_width = display_width(&marker);
        body.push(text::line(vec![
            text::span(
                theme::fg("accent").add_modifier(Modifier::BOLD),
                if selected { "❯ " } else { "  " },
            ),
            text::span(
                theme::fg(if selected || draft.checked.contains(&index) {
                    "accent"
                } else {
                    "dim"
                }),
                marker,
            ),
            text::span(
                if selected {
                    theme::fg("text").add_modifier(Modifier::BOLD)
                } else {
                    theme::fg("muted")
                },
                sanitize_single_line(&option.label),
            ),
        ]));
        if let Some(description) = &option.description {
            let indent = 2 + marker_width;
            for mut row in panel_text(description, theme::fg("dim")) {
                row.spans.insert(0, text::plain(" ".repeat(indent)));
                body.push(row);
            }
        }
    }
    body.push(own_answer_row_line(
        app,
        question.multi_select,
        highlighted == own_row,
        inner,
    ));
    // Enter sends the form from the last question still waiting for an answer.
    let sends = (0..questions.len())
        .filter(|index| *index != current)
        .all(|index| app.ask_form.draft(index).confirmed);
    let enter = if sends { "send" } else { "next" };
    // Each hint carries its rank: the frame drops a hint row that does not fit, so the least
    // needed keys go first on a narrow panel.
    let mut hints = Vec::new();
    if question.options.is_empty() {
        hints.push(("type", "your answer", 3));
    } else if question.multi_select {
        hints.extend([
            ("↑↓", "move", 4),
            ("space", "check", 1),
            ("type", "to add your own", 5),
        ]);
    } else {
        hints.extend([("↑↓", "pick", 4), ("type", "to add your own", 5)]);
    }
    if questions.len() > 1 {
        hints.push(("tab", "switch", 2));
    }
    // Esc dismisses a question the agent did not wait for, and cancels the turn that waits.
    let esc = if deferred { "dismiss" } else { "cancel" };
    hints.extend([("enter", enter, 0), ("esc", esc, 0)]);
    let joined = |hints: &[(&str, &str, u8)]| {
        hints
            .iter()
            .map(|(key, label, _)| format!("{key} {label}"))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    while display_width(&joined(&hints)) + 2 > inner
        && let Some(least) = hints
            .iter()
            .enumerate()
            .filter(|(_, (_, _, rank))| *rank > 0)
            .max_by_key(|(_, (_, _, rank))| *rank)
            .map(|(index, _)| index)
    {
        hints.remove(least);
    }
    (body, joined(&hints))
}

/// The framed panel for one interaction, a blank row above it and the frame's own blank row below.
fn interaction_panel(app: &App, kind: &InteractionKind, width: usize) -> Vec<Line<'static>> {
    // One column of margin on either side lines the panel up with the transcript's cards.
    let inner = width.saturating_sub(2 + text::FRAME_COLUMNS).max(8);
    let keys = |hints: &[(&str, &str)]| {
        hints
            .iter()
            .map(|(key, label)| format!("{key} {label}"))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let (title, body, hint, border) = match kind {
        InteractionKind::Permission {
            tool_name,
            input,
            reason,
            prefix_rule,
            requested_by,
            ..
        } => {
            let session_command = (tool_name == "write_stdin")
                .then(|| input.get("sessionId").and_then(serde_json::Value::as_str))
                .flatten()
                .and_then(|id| app.transcript.process_commands.get(id).cloned());
            let can_answer = app.can_answer_interaction(kind);
            let detail = crate::tui::ToolCallDetails {
                name: tool_name.clone(),
                input: input.clone(),
                session_command,
                output: None,
                output_newlines: 0,
                preview_details: None,
                result_details: None,
                finished: false,
                output_truncated: false,
                image_previews: Vec::new(),
                is_error: false,
                duration_ms: None,
            };
            let command = (tool_name == "bash")
                .then(|| input.get("command").and_then(serde_json::Value::as_str))
                .flatten();
            let mut body = if let Some(command) = command {
                panel_text(&format!("$ {command}"), theme::fg("toolTitle"))
            } else {
                vec![crate::tui::approval_call_title(
                    &detail,
                    app.workspace_root.as_deref(),
                )]
            };
            if let Some(author) = requested_by {
                body.extend(panel_text(
                    &format!(
                        "Requested by: {} ({})",
                        sanitize_single_line(&author.name),
                        author.role
                    ),
                    theme::fg("text"),
                ));
            }
            if let Some(reason) = reason {
                body.extend(panel_text(&format!("Reason: {reason}"), theme::fg("text")));
            }
            if let Some(justification) = input
                .get("justification")
                .and_then(serde_json::Value::as_str)
            {
                body.extend(panel_text(
                    &format!("Justification: {justification}"),
                    theme::fg("text"),
                ));
            }
            let mut options = vec![
                PanelOption {
                    key: "a",
                    label: "Allow once",
                    token: "success",
                },
                PanelOption {
                    key: "s",
                    label: "Allow for this session",
                    token: "accent",
                },
                PanelOption {
                    key: "d",
                    label: "Deny",
                    token: "error",
                },
            ];
            if let Some(prefix) = prefix_rule {
                body.extend(panel_text(
                    &format!("Command prefix: {}", prefix.join(" ")),
                    theme::fg("text"),
                ));
                options.push(PanelOption {
                    key: "p",
                    label: "Allow prefix",
                    token: "accent",
                });
            }
            body.push(text::line(Vec::new()));
            let hint = if can_answer {
                body.push(option_row(
                    &options,
                    app.interaction_choice.min(options.len() - 1),
                ));
                keys(&[("↑↓", "select"), ("enter", "confirm"), ("esc", "cancel")])
            } else {
                body.push(text::line(vec![text::span(
                    theme::fg("warning").add_modifier(Modifier::ITALIC),
                    "Waiting for Host Owner approval…",
                )]));
                "host owner approval required".to_owned()
            };
            let title = vec![
                text::span(theme::fg("warning").add_modifier(Modifier::BOLD), "!"),
                text::span(
                    theme::fg("text").add_modifier(Modifier::BOLD),
                    format!(" Allow {}?", sanitize_single_line(tool_name)),
                ),
            ];
            (title, body, hint, "warning")
        }
        InteractionKind::PlanApproval { .. } => {
            let can_answer = app.can_answer_interaction(kind);
            let options = crate::tui::PLAN_APPROVAL_CHOICES
                .iter()
                .enumerate()
                .map(|(index, (decision, label))| PanelOption {
                    key: ["1", "2", "3"][index.min(2)],
                    label,
                    token: match decision {
                        crate::tui::PlanDecision::Execute => "success",
                        crate::tui::PlanDecision::Deny => "error",
                        _ => "accent",
                    },
                })
                .collect::<Vec<_>>();
            let (body, hint) = if can_answer {
                (
                    vec![
                        text::line(vec![text::span(
                            theme::fg("muted"),
                            "The agent proposed a plan and waits for your decision.",
                        )]),
                        text::line(Vec::new()),
                        option_row(&options, app.interaction_choice.min(options.len() - 1)),
                    ],
                    keys(&[("↑↓", "select"), ("enter", "confirm"), ("esc", "cancel")]),
                )
            } else {
                (
                    vec![text::line(vec![text::span(
                        theme::fg("warning").add_modifier(Modifier::ITALIC),
                        "Waiting for Host Owner approval of the proposed plan…",
                    )])],
                    "host owner approval required".to_owned(),
                )
            };
            let title = vec![
                text::span(theme::fg("warning").add_modifier(Modifier::BOLD), "!"),
                text::span(
                    theme::fg("text").add_modifier(Modifier::BOLD),
                    " Approve the plan?",
                ),
            ];
            (title, body, hint, "warning")
        }
        InteractionKind::HostCoordination { .. } => (
            vec![text::plain("Review the Host task")],
            Vec::new(),
            String::new(),
            "warning",
        ),
        InteractionKind::Question { target, .. } => {
            let questions = kind.questions().unwrap_or_default();
            let current = app.ask_form.current.min(questions.len().saturating_sub(1));
            if questions.is_empty() {
                return Vec::new();
            }
            let deferred = app
                .current_interaction()
                .is_some_and(crate::tui::UiInteractionRequest::is_deferred);
            let mut title = question_panel_title(app, &questions, current, deferred, inner);
            if let Some(target) = target.as_ref().filter(|target| !target.is_any()) {
                title.push(text::span(
                    theme::fg("accent"),
                    format!(" · for {}", sanitize_single_line(&target.participant_name)),
                ));
            }
            if !app.can_answer_interaction(kind) {
                let target_name = target
                    .as_ref()
                    .map(|t| sanitize_single_line(&t.participant_name))
                    .unwrap_or_else(|| "another participant".to_owned());
                let question_row = text::line(vec![text::span(
                    theme::fg("text"),
                    sanitize_single_line(&questions[current].question),
                )]);
                let mut body = vec![question_row];
                body.push(text::line(Vec::new()));
                body.push(text::line(vec![text::span(
                    theme::fg("muted").add_modifier(Modifier::ITALIC),
                    format!("Waiting for {target_name} to answer…"),
                )]));
                (title, body, format!("addressed to {target_name}"), "accent")
            } else {
                let (body, hint) = question_panel_body(app, &questions, current, deferred, inner);
                (title, body, hint, "accent")
            }
        }
    };
    let framed = text::framed_box(
        title,
        &body,
        Some(text::span(theme::fg("dim"), hint)),
        theme::fg(border),
        None,
        inner,
    );
    let mut rows = vec![text::line(Vec::new())];
    rows.extend(framed.into_iter().map(|mut row| {
        if text::line_width(&row) > 0 {
            row.spans.insert(0, text::plain(" "));
        }
        row
    }));
    rows
}

/// The two-row form a short terminal gets: the question folded onto one row, then its keys.
fn compact_interaction_banner(app: &App, kind: &InteractionKind) -> Vec<Line<'static>> {
    let (mark, prompt, keys): (&str, String, Vec<(&str, &str)>) = match kind {
        InteractionKind::Question { .. } => {
            let questions = kind.questions().unwrap_or_default();
            let current = app.ask_form.current.min(questions.len().saturating_sub(1));
            let Some(question) = questions.get(current) else {
                return Vec::new();
            };
            let mut keys = Vec::new();
            if question.multi_select {
                keys.extend([("↑/↓", "move"), ("Space", "check")]);
            } else if !question.options.is_empty() {
                keys.push(("↑/↓", "pick"));
            }
            if questions.len() > 1 {
                keys.push(("Tab", "switch"));
            }
            let deferred = app
                .current_interaction()
                .is_some_and(crate::tui::UiInteractionRequest::is_deferred);
            keys.extend([
                ("Enter", "answer"),
                ("Esc", if deferred { "dismiss" } else { "cancel" }),
            ]);
            let mut prompt = sanitize_single_line(&question.question);
            if questions.len() > 1 {
                prompt = format!("({}/{}) {prompt}", current + 1, questions.len());
            }
            let typed = !app.interaction_input.trim().is_empty();
            prompt.push_str(&match question.options.get(app.interaction_choice) {
                Some(option) if typed => {
                    format!(" ❯ {} + your words", sanitize_single_line(&option.label))
                }
                Some(option) => format!(" ❯ {}", sanitize_single_line(&option.label)),
                None => " ❯ your own answer".to_owned(),
            });
            ("?", prompt, keys)
        }
        InteractionKind::Permission {
            tool_name,
            reason,
            prefix_rule,
            ..
        } => {
            let mut summary = format!("Allow tool {}?", sanitize_single_line(tool_name));
            let mut keys = vec![("a", "Allow once"), ("s", "Allow session"), ("d", "Deny")];
            if let Some(prefix) = prefix_rule {
                summary.push_str(&format!(
                    " Prefix {}",
                    sanitize_single_line(&prefix.join(" "))
                ));
                keys.push(("p", "Allow prefix"));
            } else if let Some(reason) = reason {
                summary.push(' ');
                summary.push_str(&sanitize_single_line(reason));
            }
            keys.push(("Esc", "cancel"));
            ("!", summary, keys)
        }
        InteractionKind::PlanApproval { .. } => (
            "!",
            "Approve the proposed plan?".to_owned(),
            vec![
                ("1", "Execute"),
                ("2", "Keep planning"),
                ("3", "Deny"),
                ("Esc", "cancel"),
            ],
        ),
        InteractionKind::HostCoordination { .. } => {
            ("!", "Review the Host task".to_owned(), Vec::new())
        }
    };
    let mut hint = vec![text::plain("   ")];
    for (index, (key, label)) in keys.into_iter().enumerate() {
        if index > 0 {
            hint.push(text::span(theme::fg("dim"), " · "));
        }
        hint.push(text::span(
            theme::fg("accent").add_modifier(Modifier::BOLD),
            key,
        ));
        hint.push(text::span(theme::fg("muted"), format!(" {label}")));
    }
    vec![
        text::line(vec![
            text::plain(" "),
            text::span(theme::fg("warning").add_modifier(Modifier::BOLD), mark),
            text::plain(" "),
            text::span(theme::fg("text").add_modifier(Modifier::BOLD), prompt),
        ]),
        text::line(hint),
    ]
}

/// The list takes one row per visible candidate, plus a count if candidates are hidden.
pub(crate) fn autocomplete_height(app: &App) -> usize {
    app.prompt_autocomplete_menu.as_ref().map_or(0, |menu| {
        let max = app.autocomplete_max_visible.max(1);
        menu.items.len().min(max) + usize::from(menu.items.len() > max)
    })
}

/// The candidates the autocomplete menu shows in `rows` rows: the first one's index and how many,
/// a window kept around the selection.
pub(crate) fn autocomplete_window(app: &App, rows: usize) -> Option<(usize, usize)> {
    let menu = app.prompt_autocomplete_menu.as_ref()?;
    let visible_items = rows
        .min(menu.items.len())
        .min(app.autocomplete_max_visible.max(1));
    let visible_start = menu
        .selected
        .saturating_sub(visible_items / 2)
        .min(menu.items.len().saturating_sub(visible_items));
    Some((visible_start, visible_items))
}

/// The autocomplete menu rows: up to five candidates and the `(i/n)` indicator below them.
///
/// The labels line up in one column so the descriptions start together; the selected candidate
/// sits on the `selectedBg` band behind a `❯` cursor.
pub(crate) fn autocomplete_rows(app: &App, rows: usize, width: usize) -> Vec<Line<'static>> {
    let Some(menu) = &app.prompt_autocomplete_menu else {
        return Vec::new();
    };
    let Some((visible_start, visible_items)) = autocomplete_window(app, rows) else {
        return Vec::new();
    };
    let visible = (visible_start..menu.items.len()).take(visible_items);
    let label_column = menu
        .items
        .iter()
        .map(|item| display_width(&sanitize_single_line(&item.label)))
        .max()
        .unwrap_or(0)
        .min(width / 2);
    let mut lines = Vec::new();
    for index in visible {
        let item = &menu.items[index];
        let selected = index == menu.selected;
        let band = if selected {
            theme::bg("selectedBg")
        } else {
            Style::default()
        };
        let label = text::clip_text(&sanitize_single_line(&item.label), label_column.max(1));
        let label_width = display_width(&label);
        let mut spans = vec![
            text::span(band, "   "),
            text::span(
                band.patch(theme::fg(if selected { "accent" } else { "dim" })),
                if selected { "❯ " } else { "  " },
            ),
            text::span(
                band.patch(theme::fg(if selected { "text" } else { "muted" }))
                    .add_modifier(if selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
                label,
            ),
            text::span(band, " ".repeat(label_column - label_width + 2)),
        ];
        let used = 5 + label_column + 2;
        let description = sanitize_single_line(&item.description);
        if !description.is_empty() && used < width {
            let room = width - used;
            let description = if display_width(&description) > room {
                format!("{}…", text::clip_text(&description, room.saturating_sub(1)))
            } else {
                description
            };
            spans.push(text::span(
                band.patch(theme::fg(if selected { "muted" } else { "dim" })),
                description,
            ));
        }
        let fill = width.saturating_sub(text::line_width(&text::line(spans.clone())));
        spans.push(text::span(band, " ".repeat(fill)));
        lines.push(text::line(spans));
    }
    if rows > visible_items && visible_items < menu.items.len() {
        lines.push(text::line(vec![text::span(
            theme::fg("dim"),
            format!("     ({}/{})", menu.selected + 1, menu.items.len()),
        )]));
    }
    lines
}

/// The space a short queue reserves in the dock, including its heading and separator.
const PENDING_MESSAGE_ROWS: usize = 5;

/// The columns of a queued message's tag, the longer of `Steering` and `Follow-up`, so the
/// messages after the tags line up.
const QUEUE_TAG_COLUMNS: usize = 9;

/// Wraps the pending messages. A queue too tall for the dock is readable in the conversation.
pub(crate) fn pending_layout(
    app: &App,
    steering: &[String],
    follow_up: &[String],
    width: usize,
    max_rows: usize,
) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    let total = steering.len() + follow_up.len();
    if total == 0 {
        return (Vec::new(), Vec::new());
    }
    let entries = steering
        .iter()
        .map(|message| ("Steering", "accent", message))
        .chain(
            follow_up
                .iter()
                .map(|message| ("Follow-up", "muted", message)),
        );
    let heading = queue_heading(app, total, width);
    let mut body = text::wrap_lines(&[heading], width);
    for (tag, token, message) in entries {
        body.extend(queued_message_rows(tag, token, message, width));
    }
    let room = max_rows.min(PENDING_MESSAGE_ROWS);
    if body.len() < room {
        let mut rows = vec![text::line(Vec::new()); room - body.len()];
        rows.extend(body);
        return (rows, Vec::new());
    }
    let summary = text::line(vec![text::span(
        theme::fg("accent"),
        format!(" Queued · {total} · PgUp for details"),
    )]);
    let summary = text::clip(summary, u16::try_from(width).unwrap_or(u16::MAX));
    let rows = (room > 0).then_some(summary).into_iter().collect();
    body.insert(0, text::line(Vec::new()));
    (rows, body)
}

#[cfg(test)]
pub(crate) fn pending_rows(
    app: &App,
    steering: &[String],
    follow_up: &[String],
    width: usize,
) -> Vec<Line<'static>> {
    pending_layout(app, steering, follow_up, width, PENDING_MESSAGE_ROWS).0
}

/// The queued block's heading: its name, how many messages wait, and the key that takes them
/// back into the editor.
fn queue_heading(app: &App, total: usize, width: usize) -> Line<'static> {
    let count = if total == 1 {
        "1 message".to_owned()
    } else {
        format!("{total} messages")
    };
    let key = app
        .keymap
        .current()
        .display_keys(keymap::MESSAGE_DEQUEUE)
        .to_lowercase();
    let edit_hint = format!(" · {key} to edit");
    let long_count = format!(" · {count} waiting for the agent");
    let short_count = format!(" · {count}");
    let title_width = display_width("  Queued");
    let count = if title_width + display_width(&long_count) + display_width(&edit_hint) <= width {
        long_count
    } else {
        short_count
    };
    let mut spans = vec![
        text::plain("  "),
        text::span(theme::fg("accent").add_modifier(Modifier::BOLD), "Queued"),
    ];
    let hint_fits = title_width + display_width(&count) + display_width(&edit_hint) <= width;
    spans.push(text::span(theme::fg("muted"), count));
    if hint_fits {
        spans.push(text::span(theme::fg("dim"), edit_hint));
    }
    text::line(spans)
}

/// Uses the user-message band for both the first and the continuation rows.
fn queued_message_rows(
    tag: &'static str,
    token: &'static str,
    message: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = panel_text(message, theme::fg("userMessageText"));
    let mut prefix = vec![
        text::span(
            text::decoration(theme::fg("accent")),
            crate::tui::draw::USER_MESSAGE_BAR,
        ),
        text::plain(" "),
        text::span(theme::fg(token), tag),
    ];
    prefix.push(text::plain(
        " ".repeat(QUEUE_TAG_COLUMNS.saturating_sub(display_width(tag)) + 2),
    ));
    lines[0].spans.splice(..0, prefix);
    let band_width = u16::try_from(width).unwrap_or(u16::MAX);
    text::wrap_lines(&lines, width)
        .into_iter()
        .map(|row| text::user_message_band_row(row, band_width))
        .collect()
}

/// The controls row shown while the remote access panel is open.
fn access_panel_controls(panel: &AccessPanel) -> String {
    if panel.naming.is_some() {
        return " Type optional participant name · Enter create · Esc cancel ".to_owned();
    }
    if let Some(confirmation) = &panel.confirmation {
        return match confirmation {
            AccessConfirmation::Revoke(_) => " y confirm revoke · n cancel · Esc close ",
            AccessConfirmation::SharePersonalDesktopHistory(_, _) => {
                " y share personal desktop history · n cancel · Esc close "
            }
        }
        .to_owned();
    }
    if panel.created_token.is_some() {
        return " c dismiss visible token · Esc close ".to_owned();
    }
    match &panel.identity {
        RemoteAccess::Owner => {
            " ↑/↓ select · v view · m message · f full · d revoke · r refresh · Esc close "
                .to_owned()
        }
        RemoteAccess::Paired { .. } => " Paired LAN device · Esc close ".to_owned(),
        RemoteAccess::Grant {
            permission: RemoteGrantPermission::View,
            ..
        } => " View-only guest · prompts and cancellation disabled · Esc close ".to_owned(),
        RemoteAccess::Grant {
            permission: RemoteGrantPermission::Message,
            ..
        } => " Message-only guest · send messages & answer targeted questions · Esc close "
            .to_owned(),
        RemoteAccess::Grant {
            permission: RemoteGrantPermission::Full,
            ..
        } => " Full-access guest · sharing controls require the owner · Esc close ".to_owned(),
    }
}

/// The rows of `layout` from the cursor row down, each labelled, cursor-marked and padded to `width`.
fn input_rows(
    layout: &PromptLayout,
    rows: usize,
    width: usize,
    style: Style,
    label: impl Fn(usize, usize, usize) -> &'static str,
    selection: Option<(&str, &PromptSelection)>,
) -> Vec<Line<'static>> {
    let scroll = layout.cursor_row.saturating_sub(rows.saturating_sub(1));
    let mut lines = Vec::new();
    for visible_row in 0..rows {
        let line_index = scroll + visible_row;
        let Some(line) = layout.lines.get(line_index) else {
            break;
        };
        let label = label(line_index, visible_row, scroll);
        let line = sanitize_single_line(line);
        let line_width = display_width(&line);
        let (spans, cursor_width) = if line_index == layout.cursor_row {
            render_prompt_line_with_fake_cursor(&line, layout.cursor_column, style)
        } else {
            (vec![text::span(style, line)], 0)
        };
        let spans = match selection.and_then(|(prompt, selection)| {
            prompt_selection_columns(prompt, layout, selection, line_index)
        }) {
            Some((start, end)) => highlight_selection_columns(text::line(spans), start, end).spans,
            None => spans,
        };
        let padding = width.saturating_sub(display_width(label) + line_width + cursor_width);
        let mut row = Vec::with_capacity(spans.len() + 2);
        if !label.is_empty() {
            row.push(text::span(style, label));
        }
        row.extend(spans);
        row.push(text::span(style, " ".repeat(padding)));
        lines.push(text::line(row));
    }
    lines
}

/// The `line` as spans with the fake cursor block at `cursor_column`.
///
/// Pi renders a reverse-video block cursor so its position remains visible while the terminal
/// hardware cursor stays hidden for the full-screen UI. The returned width is what the cursor
/// occupies: the grapheme it covers, or one blank cell at the end of the line.
fn render_prompt_line_with_fake_cursor(
    line: &str,
    cursor_column: usize,
    style: Style,
) -> (Vec<Span<'static>>, usize) {
    let cursor_style = style.add_modifier(Modifier::REVERSED);
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut column = 0usize;
    let mut cursor_rendered = false;
    for grapheme in line.graphemes(true) {
        if cursor_rendered || column != cursor_column {
            run.push_str(grapheme);
        } else {
            push_run(&mut spans, &mut run, style);
            spans.push(text::span(cursor_style, grapheme.to_owned()));
            cursor_rendered = true;
        }
        column = column.saturating_add(crate::tui::grapheme_width(grapheme));
    }
    push_run(&mut spans, &mut run, style);
    if cursor_rendered || column != cursor_column {
        return (spans, 0);
    }
    spans.push(text::span(cursor_style, " "));
    (spans, 1)
}

fn push_run(spans: &mut Vec<Span<'static>>, run: &mut String, style: Style) {
    if !run.is_empty() {
        spans.push(text::span(style, std::mem::take(run)));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    use crate::tui::{
        AccessPanel, BranchPicker, BranchPickerKind, DurablePanel, DurableTaskDetail,
        InteractionKind, LineEditor, RemoteAccess, RemoteCreatedGrant, RemoteDurableTask,
        RemoteGrantPermission, RemoteSessionGrant, ScopedModelsEditor, SessionId, SessionPicker,
        SettingsPicker, ThemePicker, UiInteractionRequest,
        widgets::{
            equivalence::{assert_same_row, assert_same_rows, test_app},
            init_test_theme,
        },
    };

    #[test]
    fn prompt_rows_paint_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, prompt) in prompt_cases() {
            let cursor_end = prompt.graphemes(true).count();
            for cursor in [0, cursor_end / 2, cursor_end] {
                for width in [40usize, 80, 120] {
                    let layout = crate::tui::layout_prompt_input(&prompt, cursor, width);
                    for rows in [1usize, 3, 8] {
                        assert_same_rows(
                            &format!("prompt {label} cursor {cursor} width {width} rows {rows}"),
                            &prompt_rows(&layout, rows, width, None),
                            &legacy_prompt_rows(&layout, rows, width),
                            width as u16,
                        );
                        cases += 1;
                    }
                }
            }
        }
        assert_eq!(cases, 8 * 3 * 3 * 3);
    }

    #[test]
    fn interaction_rows_paint_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, prompt) in prompt_cases() {
            let cursor_end = prompt.graphemes(true).count();
            for cursor in [0, cursor_end / 2, cursor_end] {
                for width in [40usize, 80, 120] {
                    let layout = crate::tui::layout_prompt_input(&prompt, cursor, width);
                    for rows in [1usize, 3, 8] {
                        assert_same_rows(
                            &format!(
                                "interaction {label} cursor {cursor} width {width} rows {rows}"
                            ),
                            &interaction_rows(&layout, rows, width),
                            &legacy_interaction_rows(&layout, rows, width),
                            width as u16,
                        );
                        cases += 1;
                    }
                }
            }
        }
        assert_eq!(cases, 8 * 3 * 3 * 3);
    }

    #[test]
    fn hint_rows_paint_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, app, paints_hint) in hint_fixtures() {
            let line = hint_row(&app);
            let legacy = legacy_hint_row(&app);
            assert_eq!(
                line.is_some(),
                paints_hint,
                "{label}: the composer hint row appeared or disappeared"
            );
            assert_eq!(
                legacy.is_some(),
                paints_hint,
                "{label}: the legacy hint row disagrees with the composer"
            );
            let (Some(line), Some(legacy)) = (line, legacy) else {
                continue;
            };
            for width in [40u16, 80, 120] {
                assert_same_row(
                    &format!("hint {label} width {width}"),
                    &line,
                    &legacy,
                    width,
                );
                cases += 1;
            }
        }
        // Six states still paint a hint row: the five access-panel cases and the tab hint. An
        // interaction moved its keys to the banner above the editor.
        assert_eq!(cases, 6 * 3);
    }

    #[test]
    fn a_running_editor_keeps_its_prompt_instead_of_a_hint() {
        init_test_theme();
        let mut running = test_app();
        running.state = RunState::Running;
        assert!(
            hint_row(&running).is_none(),
            "the running editor paints the prompt, not the hint row"
        );
        for state in [
            RunState::Connecting,
            RunState::Cancelling,
            RunState::Uncertain,
        ] {
            let mut app = test_app();
            app.state = state;
            assert!(
                hint_row(&app).is_some(),
                "{state:?} keeps the tab hint as its input row"
            );
        }
    }

    #[test]
    fn pending_rows_disappear_when_the_queue_is_empty() {
        init_test_theme();
        let app = test_app();
        assert!(pending_rows(&app, &[], &[], 80).is_empty());
    }

    fn dequeue_key(app: &App) -> String {
        app.keymap
            .current()
            .display_keys(keymap::MESSAGE_DEQUEUE)
            .to_lowercase()
    }

    #[test]
    fn pending_rows_head_the_queue_and_list_steering_before_follow_ups() {
        init_test_theme();
        let app = test_app();
        let steering = vec!["check the logs".to_owned()];
        let follow_up = vec!["summarize".to_owned(), "then stop".to_owned()];
        let rows = pending_rows(&app, &steering, &follow_up, 80);
        let rendered: Vec<String> = rows
            .iter()
            .map(|row| row_text(row).trim_end().to_owned())
            .collect();
        assert_eq!(
            rendered,
            vec![
                String::new(),
                format!(
                    "  Queued · 3 messages waiting for the agent · {} to edit",
                    dequeue_key(&app)
                ),
                "▌ Steering   check the logs".to_owned(),
                "▌ Follow-up  summarize".to_owned(),
                "▌ Follow-up  then stop".to_owned(),
            ]
        );
        // The messages sit on the band the transcript paints the reader's messages on, across the
        // whole row; the heading and the gap above it keep the terminal background.
        let band = theme::bg("userMessageBg").bg;
        assert!(band.is_some(), "the test theme paints the band");
        for row in &rows[2..] {
            assert_eq!(text::line_width(row), 80, "{:?}", row_text(row));
            assert!(row.spans.iter().all(|span| span.style.bg == band));
        }
        for row in &rows[..2] {
            assert!(row.spans.iter().all(|span| span.style.bg != band));
        }
        assert_eq!(
            rows[2].spans[2].style,
            theme::fg("accent").bg(band.expect("band")),
            "the steering tag is accented"
        );
    }

    #[test]
    fn pending_rows_name_a_single_message_once() {
        init_test_theme();
        let app = test_app();
        let rows = pending_rows(&app, &[], &["later".to_owned()], 80);
        assert!(
            row_text(&rows[3]).starts_with("  Queued · 1 message waiting for the agent"),
            "{rows:?}"
        );
        assert!(
            rows[..3].iter().all(|row| row_text(row).is_empty()),
            "a short queue gives its spare rows to the gap above the heading"
        );
        assert_eq!(row_text(&rows[4]).trim_end(), "▌ Follow-up  later");
    }

    #[test]
    fn long_queued_messages_wrap_in_the_document() {
        init_test_theme();
        let app = test_app();
        let steering = vec!["first line\nsecond line".to_owned(), "x".repeat(200)];
        for width in [20usize, 40, 120] {
            let (dock, rows) = pending_layout(&app, &steering, &[], width, 3);
            assert_eq!(dock.len(), 1);
            assert!(row_text(&dock[0]).contains("Queued"));
            for row in &rows {
                let rendered = row_text(row);
                assert!(!rendered.contains('\n'), "{rendered:?}");
                assert!(display_width(&rendered) <= width, "{rendered:?}");
            }
            let rendered = rows.iter().map(row_text).collect::<Vec<_>>().join("\n");
            assert!(rendered.contains("second line"), "{rendered}");
            assert_eq!(rendered.matches('x').count(), 200);
        }
    }

    #[test]
    fn pending_rows_keep_the_dock_stable_for_one_to_three_messages() {
        init_test_theme();
        let app = test_app();
        let short = ["one".to_owned()];
        let full = ["one".to_owned(), "two".to_owned(), "three".to_owned()];
        let heights = [&short[..], &full[..1], &full[..2], &full[..3]]
            .into_iter()
            .map(|messages| pending_rows(&app, messages, &[], 80).len())
            .collect::<Vec<_>>();
        assert_eq!(
            heights,
            vec![PENDING_MESSAGE_ROWS; 4],
            "one to three queued messages take the same dock rows"
        );
    }

    #[test]
    fn every_entry_in_a_long_queue_remains_readable() {
        init_test_theme();
        let app = test_app();
        let long = (1..=6).map(|n| format!("message {n}")).collect::<Vec<_>>();
        for (label, steering, follow_up) in [
            ("steering only", &long[..], &[][..]),
            ("both queues", &long[..2], &long[2..]),
            ("follow-ups only", &[][..], &long[..]),
        ] {
            let (dock, rows) = pending_layout(&app, steering, follow_up, 80, PENDING_MESSAGE_ROWS);
            assert_eq!(dock.len(), 1, "{label}");
            assert!(row_text(&dock[0]).contains("Queued · 6"), "{label}");
            for message in &long {
                assert!(
                    rows.iter().any(|row| row_text(row).contains(message)),
                    "{label}: {message}"
                );
            }
        }
    }

    fn row_text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn prompt_cases() -> Vec<(&'static str, String)> {
        vec![
            ("one line", "hello world".to_owned()),
            (
                "three lines",
                "first line\nsecond line\nthird line".to_owned(),
            ),
            (
                "eight lines",
                (1..=8)
                    .map(|n| format!("line {n}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            (
                "wrapped",
                "the quick brown fox jumps over the lazy dog and keeps running far past the edge"
                    .to_owned(),
            ),
            (
                "cjk",
                "日本語のテキストです。これは折り返す長い行です".to_owned(),
            ),
            ("long word", "x".repeat(150)),
            ("trailing newline", "first\n".to_owned()),
            ("empty", String::new()),
        ]
    }

    /// Fixture states paired with whether the composer still paints a hint row for them.
    ///
    /// The scoped-models editor, the durable panel, the pickers and view-only mode leave their
    /// keys to the status row (`widgets::status::status_line`), so the composer paints no hint
    /// row for them; the question, waiting and editing states paint the input rows instead. An
    /// interaction keeps its keys on a banner row above the editor, so it paints no hint row
    /// either and the editor keeps the row the answer is typed on.
    fn hint_fixtures() -> Vec<(&'static str, App, bool)> {
        let access_panel = |identity: RemoteAccess,
                            created_token: Option<RemoteCreatedGrant>,
                            revoke_confirmation: Option<String>| {
            let mut app = test_app();
            app.state = RunState::Running;
            app.access_panel = Some(AccessPanel {
                identity,
                session_id: "session".to_owned(),
                grants: Vec::new(),
                participants: Vec::new(),
                selected: 0,
                created_token,
                naming: None,
                confirmation: revoke_confirmation.map(AccessConfirmation::Revoke),
                status: String::new(),
            });
            app
        };
        let created_token = RemoteCreatedGrant {
            grant: RemoteSessionGrant {
                grant_id: "grant".to_owned(),
                session_id: "session".to_owned(),
                permission: RemoteGrantPermission::View,
                created_at_ms: 0,
                revoked_at_ms: None,
                expires_at_ms: None,
                participant_name: None,
            },
            bearer_token: "token".to_owned(),
        };
        let view_grant = RemoteAccess::Grant {
            grant_id: "grant".to_owned(),
            session_id: "session".to_owned(),
            permission: RemoteGrantPermission::View,
            expires_at_ms: None,
            participant_name: None,
        };
        let full_grant = RemoteAccess::Grant {
            grant_id: "grant".to_owned(),
            session_id: "session".to_owned(),
            permission: RemoteGrantPermission::Full,
            expires_at_ms: None,
            participant_name: None,
        };

        let mut scoped = test_app();
        scoped.scoped_models_editor = Some(ScopedModelsEditor {
            items: Vec::new(),
            selected: 0,
            enabled_ids: None,
            dirty: false,
        });

        let durable = || DurablePanel {
            tasks: Vec::new(),
            selected: 0,
            loading: false,
            detail: None,
        };
        let mut durable_list = test_app();
        durable_list.durable_panel = Some(durable());
        let mut durable_detail = test_app();
        durable_detail.durable_panel = Some(DurablePanel {
            detail: Some(DurableTaskDetail {
                task: serde_json::from_value::<RemoteDurableTask>(json!({
                    "id": 1,
                    "conversationId": 1,
                    "kind": "sync",
                    "version": 1,
                    "input": {},
                    "state": {},
                }))
                .expect("durable task"),
                entries: Vec::new(),
                next_after: None,
                loading: false,
            }),
            ..durable()
        });

        let mut model_picker = test_app();
        model_picker.model_picker =
            Some(model_picker.model_picker_with(Vec::new(), LineEditor::default(), 0));
        let mut theme_picker = test_app();
        theme_picker.theme_picker = Some(ThemePicker::new(Vec::new(), 0));
        let mut settings_picker = test_app();
        settings_picker.settings_picker = Some(SettingsPicker {
            items: Vec::new(),
            selected: 0,
        });
        let mut session_picker = test_app();
        session_picker.session_picker = Some(SessionPicker::new(Vec::new(), None, None));
        let branch_picker = |kind: BranchPickerKind| {
            let mut app = test_app();
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind,
                items: Vec::new(),
                selected: 0,
                tree: None,
            });
            app
        };

        let mut view_only = test_app();
        view_only.remote_access = Some(view_grant.clone());

        let mut permission = test_app();
        permission.state = RunState::AwaitingInteraction;
        permission
            .pending_interactions
            .push_back(UiInteractionRequest::Remote {
                deferred: false,
                id: 1,
                kind: InteractionKind::Permission {
                    reason: None,
                    prefix_rule: None,
                    tool_name: "bash".to_owned(),
                    input: json!({ "command": "ls" }),
                    requested_by: None,
                    owner_only: false,
                },
            });

        let mut question = test_app();
        question.state = RunState::AwaitingInteraction;
        question
            .pending_interactions
            .push_back(UiInteractionRequest::Remote {
                deferred: false,
                id: 1,
                kind: InteractionKind::Question {
                    question: "Ship it?".to_owned(),
                    choices: vec!["yes".to_owned(), "no".to_owned()],
                    questions: Vec::new(),
                    target: None,
                },
            });

        let mut waiting = test_app();
        waiting.state = RunState::AwaitingInteraction;

        let mut connecting = test_app();
        connecting.state = RunState::Connecting;

        let mut editing = test_app();
        editing.state = RunState::Editing;

        vec![
            (
                "access panel owner",
                access_panel(RemoteAccess::Owner, None, None),
                true,
            ),
            (
                "access panel view grant",
                access_panel(view_grant.clone(), None, None),
                true,
            ),
            (
                "access panel full grant",
                access_panel(full_grant, None, None),
                true,
            ),
            (
                "access panel created token",
                access_panel(RemoteAccess::Owner, Some(created_token), None),
                true,
            ),
            (
                "access panel revoke confirmation",
                access_panel(RemoteAccess::Owner, None, Some("grant".to_owned())),
                true,
            ),
            ("scoped models editor", scoped, false),
            ("durable panel list", durable_list, false),
            ("durable panel detail", durable_detail, false),
            ("model picker", model_picker, false),
            ("theme picker", theme_picker, false),
            ("settings picker", settings_picker, false),
            ("session picker", session_picker, false),
            (
                "branch picker fork",
                branch_picker(BranchPickerKind::Fork),
                false,
            ),
            (
                "branch picker tree",
                branch_picker(BranchPickerKind::Tree),
                false,
            ),
            ("view-only guest", view_only, false),
            ("permission interaction", permission, false),
            ("tab hint", connecting, true),
            ("question interaction", question, false),
            ("waiting without a hint", waiting, false),
            ("editing input", editing, false),
        ]
    }

    fn legacy_prompt_rows(layout: &PromptLayout, rows: usize, width: usize) -> Vec<String> {
        let scroll = layout.cursor_row.saturating_sub(rows.saturating_sub(1));
        let mut lines = Vec::new();
        for visible_row in 0..rows {
            let line_index = scroll + visible_row;
            let Some(line) = layout.lines.get(line_index) else {
                break;
            };
            let label = "";
            let line = sanitize_single_line(line);
            let line_width = display_width(&line);
            let (line, cursor_width) = if line_index == layout.cursor_row {
                legacy_render_prompt_line_with_fake_cursor(&line, layout.cursor_column)
            } else {
                (line, 0)
            };
            let padding = width.saturating_sub(display_width(label) + line_width + cursor_width);
            let content = format!("{label}{line}{}", " ".repeat(padding));
            lines.push(theme::foreground("text", &content));
        }
        lines
    }

    fn legacy_interaction_rows(layout: &PromptLayout, rows: usize, width: usize) -> Vec<String> {
        let scroll = layout.cursor_row.saturating_sub(rows.saturating_sub(1));
        let mut lines = Vec::new();
        for visible_row in 0..rows {
            let line_index = scroll + visible_row;
            let Some(line) = layout.lines.get(line_index) else {
                break;
            };
            let label = if line_index == 0 {
                "? "
            } else if visible_row == 0 && scroll > 0 {
                "↑ "
            } else {
                "  "
            };
            let line = sanitize_single_line(line);
            let line_width = display_width(&line);
            let (line, cursor_width) = if line_index == layout.cursor_row {
                legacy_render_prompt_line_with_fake_cursor(&line, layout.cursor_column)
            } else {
                (line, 0)
            };
            let padding = width.saturating_sub(display_width(label) + line_width + cursor_width);
            lines.push(format!("{label}{line}{}", " ".repeat(padding)));
        }
        lines
    }

    fn legacy_render_prompt_line_with_fake_cursor(
        line: &str,
        cursor_column: usize,
    ) -> (String, usize) {
        let mut rendered = String::with_capacity(line.len() + 16);
        let mut column = 0usize;
        let mut cursor_rendered = false;
        for grapheme in line.graphemes(true) {
            if cursor_rendered || column != cursor_column {
                rendered.push_str(grapheme);
            } else {
                rendered.push_str("\x1b[7m");
                rendered.push_str(grapheme);
                rendered.push_str("\x1b[27m");
                cursor_rendered = true;
            }
            column = column.saturating_add(crate::tui::grapheme_width(grapheme));
        }
        let mut cursor_width = 0;
        if !cursor_rendered && column == cursor_column {
            rendered.push_str("\x1b[7m \x1b[27m");
            cursor_width = 1;
        }
        (rendered, cursor_width)
    }

    fn legacy_hint_row(app: &App) -> Option<String> {
        let keymap_keys = app.keymap.current();
        if let Some(panel) = &app.access_panel {
            Some(legacy_access_panel_controls(panel))
        } else {
            match app.state {
                RunState::Editing | RunState::Running | RunState::AwaitingInteraction => None,
                _ => Some(format!(
                    " {} new · {} switch · {} close · Ctrl+W delete word · Esc/q close ",
                    keymap_keys.display_keys(keymap::TAB_NEW),
                    keymap_keys.display_keys(keymap::TAB_NEXT),
                    keymap_keys.display_keys(keymap::TAB_CLOSE),
                )),
            }
        }
    }

    fn legacy_access_panel_controls(panel: &AccessPanel) -> String {
        if panel.naming.is_some() {
            return " Type optional participant name · Enter create · Esc cancel ".to_owned();
        }
        if matches!(panel.confirmation, Some(AccessConfirmation::Revoke(_))) {
            return " y confirm revoke · n cancel · Esc close ".to_owned();
        }
        if panel.created_token.is_some() {
            return " c dismiss visible token · Esc close ".to_owned();
        }
        match &panel.identity {
            RemoteAccess::Paired { .. } => " Paired LAN device · Esc close ".to_owned(),
            RemoteAccess::Owner => {
                " ↑/↓ select · v view · m message · f full · d revoke · r refresh · Esc close "
                    .to_owned()
            }
            RemoteAccess::Grant {
                permission: RemoteGrantPermission::View,
                ..
            } => " View-only guest · prompts and cancellation disabled · Esc close ".to_owned(),
            RemoteAccess::Grant {
                permission: RemoteGrantPermission::Message,
                ..
            } => " Message-only guest · send messages & answer targeted questions · Esc close "
                .to_owned(),
            RemoteAccess::Grant {
                permission: RemoteGrantPermission::Full,
                ..
            } => " Full-access guest · sharing controls require the owner · Esc close ".to_owned(),
        }
    }
    fn waiting_on(kind: InteractionKind) -> App {
        let mut app = test_app();
        app.state = RunState::AwaitingInteraction;
        app.pending_interactions
            .push_back(UiInteractionRequest::Remote {
                id: 1,
                kind,
                deferred: false,
            });
        app
    }

    fn panel_texts(rows: &[Line<'static>]) -> Vec<String> {
        rows.iter().map(row_text).collect()
    }

    #[test]
    fn a_permission_panel_names_the_call_and_frames_its_answers() {
        init_test_theme();
        let mut app = waiting_on(InteractionKind::Permission {
            reason: None,
            prefix_rule: None,
            tool_name: "bash".to_owned(),
            input: json!({ "command": "cargo test" }),
            requested_by: None,
            owner_only: false,
        });
        let rows = interaction_banner(&app, 80, 40);
        let texts = panel_texts(&rows);
        assert!(
            texts[0].is_empty(),
            "a blank row keeps the panel off the transcript"
        );
        assert!(texts[1].starts_with(" ╭─ ! Allow bash? "), "{texts:?}");
        assert!(
            texts[2].contains("$ cargo test"),
            "the call it would run: {texts:?}"
        );
        let options = texts
            .iter()
            .position(|row| row.contains("Allow once"))
            .expect("the answers row");
        assert!(
            texts[options].contains("Allow for this session") && texts[options].contains("Deny")
        );
        assert!(
            texts[options + 1].contains("enter confirm") && texts[options + 1].contains("╯"),
            "the keys ride on the bottom border: {texts:?}"
        );
        assert!(
            texts.last().is_some_and(String::is_empty),
            "and a blank row closes it"
        );
        for row in &texts[1..texts.len() - 1] {
            assert_eq!(display_width(row), 79, "{row:?} spans the panel");
        }
        let chip = |app: &App| {
            interaction_banner(app, 80, 40)
                .into_iter()
                .flat_map(|line| line.spans)
                .find(|span| span.style.add_modifier.contains(Modifier::REVERSED))
                .map(|span| span.content.to_string())
        };
        assert_eq!(chip(&app).as_deref(), Some(" a Allow once "));
        app.interaction_choice = 2;
        assert_eq!(
            chip(&app).as_deref(),
            Some(" d Deny "),
            "the selected answer is the solid chip"
        );
    }

    #[test]
    fn a_plan_approval_offers_the_three_answers_its_keys_choose() {
        init_test_theme();
        let app = waiting_on(InteractionKind::PlanApproval {
            plan: "1. do it".to_owned(),
        });
        let text = panel_texts(&interaction_banner(&app, 100, 40)).join("\n");
        assert!(text.contains("Approve the plan?"), "{text}");
        for (key, (_, label)) in ["1", "2", "3"]
            .iter()
            .zip(crate::tui::PLAN_APPROVAL_CHOICES)
        {
            assert!(
                text.contains(&format!("{key} {label}")),
                "{key} {label}: {text}"
            );
        }
        assert!(
            !text.contains("Accept edits"),
            "no answer the keys cannot pick: {text}"
        );
    }

    #[test]
    fn a_question_lists_its_choices_and_marks_the_one_enter_sends() {
        init_test_theme();
        let mut app = waiting_on(InteractionKind::Question {
            question: "Which file?".to_owned(),
            choices: vec!["src/main.rs".to_owned(), "src/lib.rs".to_owned()],
            questions: Vec::new(),
            target: None,
        });
        app.interaction_choice = 1;
        let texts = panel_texts(&interaction_banner(&app, 80, 40));
        assert!(texts[1].contains("? Question"), "{texts:?}");
        assert!(texts.iter().any(|row| row.contains("Which file?")));
        assert!(
            texts.iter().any(|row| row.contains("  1 src/main.rs")),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|row| row.contains("❯ 2 src/lib.rs")),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|row| row.contains("  ✎ Type your own answer")),
            "every question offers an answer in the reader's own words: {texts:?}"
        );

        // Words kept while an option is highlighted are added to it.
        app.interaction_input = "and its tests".to_owned();
        let added = panel_texts(&interaction_banner(&app, 80, 40));
        assert!(
            added.iter().any(|row| row.contains("❯ 2 src/lib.rs")),
            "{added:?}"
        );
        assert!(
            added.iter().any(|row| row.contains("  + and its tests")),
            "{added:?}"
        );

        // On the own-answer row the words answer alone.
        app.interaction_choice = 2;
        let typed = panel_texts(&interaction_banner(&app, 80, 40));
        assert!(
            typed.iter().any(|row| row.contains("  2 src/lib.rs")),
            "{typed:?}"
        );
        assert!(
            typed.iter().any(|row| row.contains("❯ ✎ and its tests")),
            "{typed:?}"
        );
    }

    #[test]
    fn a_short_terminal_gets_the_compact_interaction_rows() {
        init_test_theme();
        let app = waiting_on(InteractionKind::Permission {
            reason: None,
            prefix_rule: None,
            tool_name: "bash".to_owned(),
            input: json!({ "command": "ls" }),
            requested_by: None,
            owner_only: false,
        });
        let rows = panel_texts(&interaction_banner(&app, 80, 4));
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0], " ! Allow tool bash?");
        assert!(rows[1].contains("a Allow once"));
    }

    #[test]
    fn a_short_approval_exposes_the_entire_command_and_explanation() {
        init_test_theme();
        let app = waiting_on(InteractionKind::Permission {
            reason: Some(format!("{} Policy end", "Review this reason. ".repeat(20))),
            prefix_rule: Some(vec!["example".to_owned(), "prefix-end".to_owned()]),
            tool_name: "bash".to_owned(),
            input: json!({
                "command": format!("example {}\ncommand-end", "argument ".repeat(40)),
                "justification": "Further explanation\nJustification end",
            }),
            requested_by: None,
            owner_only: false,
        });
        let (controls, details) = interaction_layout(&app, 32, 2);
        assert_eq!(controls.len(), 2);
        let output = panel_texts(&details).join("\n");
        assert_eq!(output.matches("argument").count(), 40);
        for end in [
            "command-end",
            "Policy end",
            "Justification end",
            "prefix-end",
        ] {
            assert!(output.contains(end), "{end} is missing from {output}");
        }
    }

    #[test]
    fn a_short_question_exposes_the_entire_question_and_option_description() {
        init_test_theme();
        let mut question = crate::runtime::AskQuestion::with_choices(
            format!("{}\nQuestion end", "Long question. ".repeat(20)),
            &["Example option".to_owned()],
        );
        question.options[0].description = Some(format!(
            "{}\nDescription end",
            "Long description. ".repeat(20)
        ));
        let app = waiting_on(InteractionKind::Question {
            question: String::new(),
            choices: Vec::new(),
            questions: vec![question],
            target: None,
        });
        let (controls, details) = interaction_layout(&app, 32, 2);
        assert_eq!(controls.len(), 2);
        let output = panel_texts(&details).join("\n");
        assert!(output.contains("Question end"), "{output}");
        assert!(output.contains("Description end"), "{output}");
    }

    #[test]
    fn the_working_row_leaves_a_waiting_tab_to_its_panel() {
        init_test_theme();
        let app = waiting_on(InteractionKind::Question {
            question: "Continue?".to_owned(),
            choices: Vec::new(),
            questions: Vec::new(),
            target: None,
        });
        assert_eq!(crate::tui::widgets::status_line::working_label(&app), None);
    }

    #[test]
    fn multi_user_permission_and_targeted_question_show_read_only_state_for_non_responders() {
        init_test_theme();
        let alice_access = RemoteAccess::Grant {
            grant_id: "alice".to_owned(),
            session_id: "sess-1".to_owned(),
            permission: RemoteGrantPermission::Message,
            expires_at_ms: None,
            participant_name: Some("Alice".to_owned()),
        };
        let bob_access = RemoteAccess::Grant {
            grant_id: "bob".to_owned(),
            session_id: "sess-1".to_owned(),
            permission: RemoteGrantPermission::Message,
            expires_at_ms: None,
            participant_name: Some("Bob".to_owned()),
        };

        // 1. Owner-only permission shows requester and blocks collaborator approval.
        let mut collab_perm = waiting_on(InteractionKind::Permission {
            tool_name: "bash".to_owned(),
            input: json!({ "command": "cargo test" }),
            reason: None,
            prefix_rule: None,
            requested_by: Some(vanora_protocol::MessageAuthor::new(
                "grant:alice",
                "Alice",
                vanora_protocol::ParticipantRole::Message,
            )),
            owner_only: true,
        });
        collab_perm.remote_access = Some(alice_access.clone());
        let collab_text = panel_texts(&interaction_banner(&collab_perm, 90, 40)).join("\n");
        assert!(
            collab_text.contains("Requested by: Alice (message)"),
            "{collab_text}"
        );
        assert!(
            collab_text.contains("Waiting for Host Owner approval"),
            "{collab_text}"
        );
        assert!(!collab_text.contains("Allow once"), "{collab_text}");

        collab_perm.remote_access = Some(RemoteAccess::Owner);
        let owner_text = panel_texts(&interaction_banner(&collab_perm, 90, 40)).join("\n");
        assert!(owner_text.contains("Allow once"), "{owner_text}");

        // 2. Targeted question addressed to Bob is read-only for Alice, answerable by Bob and Owner.
        let mut targeted = waiting_on(InteractionKind::ask_targeted(
            vec![crate::runtime::AskQuestion::with_choices(
                "Which region?",
                &["us-east".to_owned(), "eu-west".to_owned()],
            )],
            Some(vanora_protocol::InteractionTarget {
                participant_id: "grant:bob".to_owned(),
                participant_name: "Bob".to_owned(),
            }),
        ));
        targeted.remote_access = Some(alice_access);
        assert!(!targeted.can_answer_interaction(targeted.current_interaction().unwrap().kind()));
        let alice_q = panel_texts(&interaction_banner(&targeted, 90, 40)).join("\n");
        assert!(alice_q.contains("for Bob"), "{alice_q}");
        assert!(alice_q.contains("Waiting for Bob to answer"), "{alice_q}");

        targeted.remote_access = Some(bob_access);
        assert!(targeted.can_answer_interaction(targeted.current_interaction().unwrap().kind()));
        let bob_q = panel_texts(&interaction_banner(&targeted, 90, 40)).join("\n");
        assert!(bob_q.contains("us-east"), "{bob_q}");

        targeted.remote_access = Some(RemoteAccess::Owner);
        assert!(targeted.can_answer_interaction(targeted.current_interaction().unwrap().kind()));
    }
}
