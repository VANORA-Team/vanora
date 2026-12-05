//! The rows appended after the transcript body.
//!
//! Streamed tool calls, the agent interaction prompt, the pickers and the login panel used to be
//! concatenated into one ANSI string and wrapped together with the cached transcript rows. These
//! builders return the same rows as ratatui lines.
//!
//! Every block keeps the shape its string form had: a separator blank row first, then the content
//! rows, then the blank row its trailing newline left. A blank separator row therefore only has to
//! separate a block from the rows before it, which the previous block's trailing newline already
//! did.

use std::{borrow::Cow, iter, path::Path};

use ratatui::{style::Modifier, text::Line};
use unicode_segmentation::UnicodeSegmentation;

mod mcp;

use crate::{
    App, BranchPicker, BranchPickerKind, BranchPickerRow, LineEditor, MODEL_CATALOG_REFRESH_FAILED,
    ModelScope, ModelThinkingLevelChoice, ModelThinkingStage, PermissionPreset,
    PickerMouseActivate, PickerMouseHits, PickerMousePanel, PickerMouseRow, PickerMouseTarget,
    SCOPED_MODELS_VISIBLE, ScopedModelsEditor, ScopedModelsEditorItem, SessionPicker,
    SessionPickerItem, SessionPickerMode, SessionScope, StreamingToolCall, TRUST_PICKER_OPTIONS,
    ThinkingSelection, ToolCallDetails, display_width, distinct_model_name,
    filtered_scoped_models_indices, keymap, login, model_picker_identity,
    model_thinking_level_choices, model_value_label, model_with_provider,
    permission_preset_description, permission_preset_label, permission_settings_description,
    sanitize_single_line, sanitize_terminal_text, scoped_selection_is_enabled,
    session_picker_item_label, session_picker_item_stats, session_picker_tree_prefixes,
    settings_row_value, streaming_arguments_preview, theme, thinking_selection_label, unix_now_ms,
    widgets::text,
};

/// The rows appended after the transcript body, in the order the ANSI string appended them.
///
/// The document half is cached; the dock half is only present beside a base panel, and that frame
/// already keeps the pickers closed.
pub(crate) fn transcript_overlay(app: &App, width: u16) -> Vec<Line<'static>> {
    let mut lines = transcript_document(app, width);
    push_dock_blocks(&mut lines, app, picker_inner_width(width), usize::MAX);
    lines
}

/// The columns a picker's frame takes around its rows: `│ ` on the left and ` │` on the right.
const PICKER_FRAME_COLUMNS: u16 = 4;

/// The width a docked picker lays its rows out in, inside its frame.
fn picker_inner_width(width: u16) -> u16 {
    width.saturating_sub(PICKER_FRAME_COLUMNS).max(1)
}

/// The rows the transcript document appends after the history: the streamed tool calls and the
/// agent interaction prompt. The pickers and the login panel are not part of the document.
///
/// The rows describe only the current turn's streamed calls and one interaction prompt, so a frame
/// builds them from state like every other overlay.
pub(crate) fn transcript_document(app: &App, width: u16) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    push_document_blocks(&mut rows, app, width);
    rows
}

/// The picker and login rows the dock fixes between the transcript and the editor, so opening a
/// picker does not put it inside the rows the transcript scrolls, with the picker rows a mouse
/// event in the dock can hit.
///
/// The rows are built from the live picker state on every call. The pickers already window their
/// item rows, so a selection change only repaints the visible window instead of invalidating a
/// cache keyed on the selection.
pub(crate) fn transcript_dock(
    app: &App,
    width: u16,
    output_width: usize,
    max_rows: usize,
) -> (Vec<Line<'static>>, DockPickerRows) {
    let mut lines = Vec::new();
    let rows = push_dock_blocks(&mut lines, app, picker_inner_width(width), max_rows);
    wrap_dock_rows(&lines, rows, output_width)
}

/// The dock rows a picker paints and the rows a mouse press selects an item on, in dock rows.
#[derive(Clone, Debug, Default)]
pub(crate) struct DockPickerRows {
    /// The dock row span of every shown picker panel.
    panels: Vec<(std::ops::Range<usize>, PickerMouseTarget)>,
    /// The dock row of every selectable item row, with the picker row it stands for.
    items: Vec<(usize, PickerMouseRow)>,
    login_scroll: Option<login::LoginScroll>,
    pub(crate) host_tasks: Option<std::ops::Range<usize>>,
    pub(crate) feedback: Option<std::ops::Range<usize>>,
}

impl DockPickerRows {
    /// The hits as screen rows, dropping the rows the dock clipped off its bottom.
    ///
    /// `start_row` is the screen row the dock's first row paints on and `rows` the rows it has
    /// room for.
    pub(crate) fn screen_hits(&self, start_row: usize, rows: usize) -> PickerMouseHits {
        let screen_row = |dock_row: usize| {
            if dock_row >= rows {
                return None;
            }
            u16::try_from(start_row.checked_add(dock_row)?).ok()
        };
        let panel = |range: &std::ops::Range<usize>| {
            let last = range.end.checked_sub(1)?.min(rows.checked_sub(1)?);
            if range.start > last {
                return None;
            }
            Some((screen_row(range.start)?, screen_row(last)?))
        };
        PickerMouseHits {
            panels: self
                .panels
                .iter()
                .filter_map(|(range, target)| {
                    let (first, last) = panel(range)?;
                    Some(PickerMousePanel {
                        first,
                        last,
                        target: *target,
                    })
                })
                .collect(),
            items: self
                .items
                .iter()
                .filter_map(|(dock_row, row)| Some((screen_row(*dock_row)?, *row)))
                .collect(),
            login_scroll: self.login_scroll,
        }
    }
}

/// The dock rows as the frame wraps them, with every hit moved to the row it paints on.
///
/// The wrapping is `overlay_lines`: the dock's leading separator row is dropped and every row is
/// wrapped on its own, so a panel taller than the terminal keeps its first rows.
fn wrap_dock_rows(
    lines: &[Line<'static>],
    rows: DockPickerRows,
    output_width: usize,
) -> (Vec<Line<'static>>, DockPickerRows) {
    let (wrapped, starts) = crate::overlay_rows_starts(lines, output_width);
    let wrapped_len = wrapped.len();
    let start_of = |dock_row: usize| starts.get(dock_row).copied();
    let end_of = |dock_row: usize| starts.get(dock_row + 1).copied().unwrap_or(wrapped_len);
    let wrapped_range = |range: &std::ops::Range<usize>| {
        Some(start_of(range.start)?..end_of(range.end.checked_sub(1)?))
    };
    let panels = rows
        .panels
        .iter()
        .filter_map(|(range, target)| {
            let first = start_of(range.start)?;
            let last = end_of(range.end.checked_sub(1)?);
            (first < last).then_some((first..last, *target))
        })
        .collect();
    let items = rows
        .items
        .iter()
        .filter_map(|(dock_row, row)| Some((start_of(*dock_row)?, *row)))
        .collect();
    (
        wrapped,
        DockPickerRows {
            panels,
            items,
            login_scroll: rows.login_scroll,
            host_tasks: rows.host_tasks.as_ref().and_then(wrapped_range),
            feedback: rows.feedback.as_ref().and_then(wrapped_range),
        },
    )
}
/// The fingerprint of every input the dock rows read, one section per picker.
/// Appends the rows that stay in the scrolling document.
fn push_document_blocks(lines: &mut Vec<Line<'static>>, app: &App, width: u16) {
    // An open access or durable panel replaces the transcript body and takes over the rows below
    // it, so the streamed calls and the interaction prompt are not shown with it.
    if app.access_panel.is_none() && app.durable_panel.is_none() {
        push_block(lines, live_bash(app, width));
        push_block(lines, streaming_tool_calls(app, width));
        for (foreground, message) in &app.pending_transcript_notices {
            let message = sanitize_terminal_text(message);
            push_block(
                lines,
                block(message.lines().map(|line| {
                    text::line(vec![text::span(theme::fg(foreground), line.to_owned())])
                })),
            );
        }
        // The interaction itself is painted by the dock: its prompt and key hints sit above the
        // editor, so asking a question or a permission never replaces the row the reader types on,
        // and the transcript keeps the history it scrolled to.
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

/// Appends the rows the dock pins above the editor, recording the rows a mouse event can hit.
fn push_dock_blocks(
    lines: &mut Vec<Line<'static>>,
    app: &App,
    width: u16,
    max_rows: usize,
) -> DockPickerRows {
    let mut rows = DockPickerRows::default();
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Thinking,
        PickerMouseActivate::Select,
        thinking_picker_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::SideQuestions,
        PickerMouseActivate::Select,
        side_question_picker_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::GoalConfirmation,
        PickerMouseActivate::Select,
        goal_confirmation_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::CompactConfirm,
        PickerMouseActivate::Select,
        compact_confirm_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::BugReport,
        PickerMouseActivate::Select,
        bug_report_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Theme,
        PickerMouseActivate::Select,
        theme_picker_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Permissions,
        PickerMouseActivate::Select,
        permissions_picker_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Mcp,
        PickerMouseActivate::Confirm,
        mcp::picker_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Session,
        PickerMouseActivate::Select,
        session_picker_block(app, width),
        width,
        max_rows,
    );
    let branch = match app.branch_picker.as_ref().map(|picker| picker.kind) {
        Some(BranchPickerKind::Fork) => PickerMouseTarget::Fork,
        _ => PickerMouseTarget::Tree,
    };
    // The `Summarize branch?` selector replaces the tree it was opened from, then returns to it
    // on Escape. The tree state stays in `app.branch_picker` and reappears when the selector goes.
    if app.branch_summary_picker.is_none() && app.branch_summary_editor.is_none() {
        push_picker_block(
            lines,
            &mut rows,
            branch,
            PickerMouseActivate::Confirm,
            branch_picker_block(app, width),
            width,
            max_rows,
        );
    }
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Settings,
        PickerMouseActivate::Toggle,
        settings_picker_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Warnings,
        PickerMouseActivate::Toggle,
        warnings_picker_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::ModelThinking,
        PickerMouseActivate::Select,
        model_thinking_picker_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Trust,
        PickerMouseActivate::Select,
        trust_picker_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Model,
        PickerMouseActivate::Select,
        model_picker_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::RoleModels,
        PickerMouseActivate::Select,
        role_model_picker_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::ScopedModels,
        PickerMouseActivate::Toggle,
        scoped_models_editor_block(app, width),
        width,
        max_rows,
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::BranchSummary,
        PickerMouseActivate::Select,
        branch_summary_picker_block(app, width),
        width,
        max_rows,
    );
    push_block(
        lines,
        block(branch_summary_editor_block(app, width).framed(width).rows),
    );
    if let Some(editor) = &app.goal_editor {
        let columns = usize::from(width.max(1));
        let layout = crate::layout_prompt_input(&editor.text.query, editor.text.cursor, columns);
        let visible = layout.lines.len().min(max_rows.saturating_sub(5).max(1));
        let mut block_rows = PickerBlock::new([header_row("Edit goal")]);
        block_rows.extend(crate::widgets::composer::prompt_rows(
            &layout, visible, columns, None,
        ));
        block_rows.push(hint_row(
            app,
            width,
            &[
                (&[keymap::INPUT_SUBMIT], "save"),
                (&[keymap::INPUT_NEW_LINE], "new line"),
                (&[keymap::SELECT_CANCEL], "cancel"),
            ],
        ));
        push_block(lines, block(block_rows.framed(width).rows));
    }
    push_block(
        lines,
        block(undo_dialog_block(app, width).framed(width).rows),
    );
    push_login_panel(lines, &mut rows, app, width, max_rows);
    let panel_rows_left = |lines: &[Line<'static>]| {
        // These renderers include the leading separator that the dock removes.
        dock_rows_left(lines, max_rows).saturating_add(1)
    };
    let hosts = crate::hosts::render_picker(app, width, panel_rows_left(lines));
    let host_start = lines.len().saturating_sub(1);
    rows.feedback = hosts
        .feedback_rows
        .map(|range| host_start + range.start..host_start + range.end);
    if let Some((_, item)) = hosts.mouse_rows.first() {
        rows.panels.push((
            host_start + 1..host_start + hosts.lines.len() - 1,
            item.target,
        ));
    }
    rows.items.extend(
        hosts
            .mouse_rows
            .into_iter()
            .map(|(row, item)| (host_start + row, item)),
    );
    push_block(lines, hosts.lines);
    let host_task_start = lines.len();
    let tasks = crate::host_tasks::render(app, width, panel_rows_left(lines));
    push_block(lines, tasks);
    if lines.len() > host_task_start {
        rows.host_tasks = Some(host_task_start..lines.len());
    }
    let im_setup = crate::im_setup::render_panel(app, width, panel_rows_left(lines));
    push_block(lines, im_setup.unwrap_or_default());
    rows
}

fn dock_rows_left(lines: &[Line<'static>], max_rows: usize) -> usize {
    max_rows.saturating_sub(lines.len().saturating_sub(1))
}

/// One picker's rows and the row each of its selectable items paints on.
#[derive(Debug, Default)]
struct PickerBlock {
    rows: Vec<Line<'static>>,
    /// The `rows` index of every selectable row, with the item it selects.
    items: Vec<(usize, usize)>,
    selected_row: Option<usize>,
}

impl PickerBlock {
    fn new(rows: impl IntoIterator<Item = Line<'static>>) -> Self {
        Self {
            rows: rows.into_iter().collect(),
            items: Vec::new(),
            selected_row: None,
        }
    }

    fn push(&mut self, row: Line<'static>) {
        self.rows.push(row);
    }

    fn extend(&mut self, rows: impl IntoIterator<Item = Line<'static>>) {
        self.rows.extend(rows);
    }

    /// Appends `rows` as the selectable rows of `item`.
    fn push_item(
        &mut self,
        rows: impl IntoIterator<Item = Line<'static>>,
        item: usize,
        selected: bool,
    ) {
        if selected {
            self.selected_row = Some(self.rows.len());
        }
        for row in rows {
            self.items.push((self.rows.len(), item));
            self.rows.push(row);
        }
    }

    /// Fits the item window to the dock before it is framed and its mouse rows are calculated.
    fn fit_height(mut self, dock_rows: usize) -> Self {
        // The frame adds two borders and the dock adds a trailing separator.
        let height = dock_rows.saturating_sub(3).max(1);
        let Some(selected) = self.selected_row.filter(|_| self.rows.len() > height) else {
            return self;
        };
        let Some((&(first, _), &(last, _))) = self.items.first().zip(self.items.last()) else {
            return self;
        };
        let end = last + 1;
        let header = if first + (end - first).min(2) <= height {
            (0..first).collect::<Vec<_>>()
        } else {
            // Keep the rows nearest the list, such as a search field, and the title if it fits.
            let mut prelude = (0..first).filter(|index| text::line_width(&self.rows[*index]) > 0);
            let mut rows = prelude.clone().rev().take(height - 1).collect::<Vec<_>>();
            if rows.len() > 1
                && let Some(title) = prelude.next()
            {
                *rows.last_mut().expect("a nonempty prelude") = title;
            }
            rows.reverse();
            rows
        };
        let count = (height - header.len()).min(end - first);
        let start = selected.saturating_sub(count / 2).clamp(first, end - count);
        let remaining = height - header.len() - count;
        let footer_end = (end + remaining).min(self.rows.len());
        let kept = header
            .into_iter()
            .chain(start..start + count)
            .chain(end..footer_end);
        let mut offsets = vec![None; self.rows.len()];
        for (new, old) in kept.enumerate() {
            offsets[old] = Some(new);
        }
        self.rows = self
            .rows
            .into_iter()
            .zip(&offsets)
            .filter_map(|(row, offset)| offset.map(|_| row))
            .collect();
        self.items.retain_mut(|(row, _)| {
            if let Some(offset) = offsets[*row] {
                *row = offset;
                true
            } else {
                false
            }
        });
        self.selected_row = offsets[selected];
        self
    }

    /// Frames the block in a rounded box whose rows are `width` columns wide: a top border above
    /// the first row, a rail on either side of every row and a bottom border below the last. An
    /// empty block gets no frame, and the top border moves every item offset down by one.
    fn framed(mut self, width: u16) -> Self {
        if self.rows.is_empty() {
            return self;
        }
        let inner = usize::from(width.max(1));
        let border = theme::fg("borderAccent");
        let rail = |row: Line<'static>| {
            let row = text::clip(row, u16::try_from(inner).unwrap_or(u16::MAX));
            let used = text::line_width(&row);
            let mut spans = vec![text::span(border, "│ ")];
            spans.extend(row.spans);
            spans.push(text::plain(" ".repeat(inner.saturating_sub(used))));
            spans.push(text::span(border, " │"));
            text::line(spans)
        };
        let mut rows = Vec::with_capacity(self.rows.len() + 2);
        rows.push(text::line(vec![text::span(
            border,
            format!("╭{}╮", "─".repeat(inner + 2)),
        )]));
        rows.extend(self.rows.into_iter().map(rail));
        rows.push(text::line(vec![text::span(
            border,
            format!("╰{}╯", "─".repeat(inner + 2)),
        )]));
        self.rows = rows;
        for (offset, _) in &mut self.items {
            *offset += 1;
        }
        self.selected_row = self.selected_row.map(|row| row + 1);
        self
    }
}

/// Appends one framed picker block and records the row span of its panel and of its items.
fn push_picker_block(
    lines: &mut Vec<Line<'static>>,
    rows: &mut DockPickerRows,
    target: PickerMouseTarget,
    activate: PickerMouseActivate,
    picker: PickerBlock,
    width: u16,
    max_rows: usize,
) {
    let available = dock_rows_left(lines, max_rows);
    let picker = picker.fit_height(available).framed(width);
    push_dock_picker(lines, rows, target, activate, picker);
}

fn push_dock_picker(
    lines: &mut Vec<Line<'static>>,
    rows: &mut DockPickerRows,
    target: PickerMouseTarget,
    activate: PickerMouseActivate,
    picker: PickerBlock,
) {
    if picker.rows.is_empty() {
        return;
    }
    // `push_block` keeps the first block's leading separator row and drops it for every later
    // block, so the picker's first row lands one row lower in an empty dock.
    let first_row = lines.len() + usize::from(lines.is_empty());
    rows.panels
        .push((first_row..first_row + picker.rows.len(), target));
    rows.items.extend(picker.items.iter().map(|(offset, item)| {
        (
            first_row + offset,
            PickerMouseRow {
                target,
                item: *item,
                activate,
            },
        )
    }));
    push_block(lines, block(picker.rows));
}

/// Appends the rows of one block, leaving out its leading separator blank row once rows are
/// already present.
fn push_block(lines: &mut Vec<Line<'static>>, block: Vec<Line<'static>>) {
    let skip = usize::from(!lines.is_empty());
    lines.extend(block.into_iter().skip(skip));
}

/// `rows` framed by the separator blank row and the blank row of the block's trailing newline.
fn block(rows: impl IntoIterator<Item = Line<'static>>) -> Vec<Line<'static>> {
    let rows = rows.into_iter().collect::<Vec<_>>();
    if rows.is_empty() {
        return Vec::new();
    }
    iter::once(blank_row())
        .chain(rows)
        .chain(iter::once(blank_row()))
        .collect()
}

/// A row that paints nothing, like the empty lines the overlay newlines wrapped into.
fn blank_row() -> Line<'static> {
    text::line(Vec::new())
}

/// A full-width rule in the border colour, the separator a picker draws between its parts.
fn picker_border_row(width: u16) -> Line<'static> {
    text::line(vec![text::span(
        theme::fg("border"),
        "─".repeat(usize::from(width.max(1))),
    )])
}

/// The picker header row over a block title.
fn header_row(title: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("accent"), title)])
}

/// A row in the theme's muted foreground.
fn muted_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("muted"), content)])
}

/// A row in the theme's dim foreground, the color pi paints a picker's description and hint.
fn dim_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("dim"), content)])
}

/// A row in the theme's warning foreground.
fn warning_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("warning"), content)])
}

/// A row in the theme's error foreground.
fn error_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("error"), content)])
}

/// One step of a picker footer hint: the actions that run it and the word that names it.
type PickerHint = (&'static [&'static str], &'static str);

/// The text of one hint row from the key set and the word of every step, ` · `-joined.
fn hint_steps_text(steps: impl IntoIterator<Item = (String, &'static str)>) -> String {
    steps
        .into_iter()
        .map(|(keys, label)| {
            if keys.is_empty() {
                label.to_owned()
            } else {
                format!("{keys} {label}")
            }
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The text of a picker footer row: `  {keys} {label} · …`, with every key set taken from the
/// current keymap so an override reaches the hint without a second string.
fn hint_content(app: &App, hints: &[PickerHint]) -> String {
    let keymap = app.keymap.current();
    let steps = hints.iter().map(|(actions, label)| {
        let keys = actions
            .iter()
            .map(|action| primary_display_keys(&keymap, action))
            .collect::<Vec<_>>()
            .join("/");
        (keys, *label)
    });
    format!("  {}", hint_steps_text(steps))
}

/// One dim picker footer row, clipped to `width` so a narrow terminal never wraps a hint into
/// the rows above it.
fn hint_row(app: &App, width: u16, hints: &[PickerHint]) -> Line<'static> {
    let keymap = app.keymap.current();
    let mut spans = vec![text::span(theme::fg("dim"), "  ")];
    for (index, (actions, label)) in hints.iter().enumerate() {
        if index > 0 {
            spans.push(text::span(theme::fg("dim"), " · "));
        }
        let keys = actions
            .iter()
            .map(|action| primary_display_keys(&keymap, action))
            .collect::<Vec<_>>()
            .join("/");
        if !keys.is_empty() {
            spans.push(text::span(theme::fg("dim"), keys));
            spans.push(text::span(theme::fg("dim"), " "));
        }
        spans.push(text::span(theme::fg("muted"), *label));
    }
    text::clip(text::line(spans), width.max(1))
}

/// The key a footer hint names for `action`: the primary binding, because every alternate stays
/// in `/hotkeys`, where the row has the width for it.
fn primary_display_keys(keymap: &keymap::Keymap, action: &str) -> String {
    keymap
        .display_keys(action)
        .split(" / ")
        .next()
        .unwrap_or_default()
        .to_lowercase()
}

/// The label column pi's select list uses before the description column.
const SELECT_LABEL_WIDTH: usize = 32;
/// Rows wider than this show the description column two spaces after the label column.
const SELECT_DESCRIPTION_MIN_WIDTH: usize = 40;
/// The cursor pi's select lists paint in front of the selected row.
const SELECT_CURSOR: &str = "→ ";

/// The visible text of one select-list row: `{cursor} label` when selected, `  label` otherwise,
/// with the label in a fixed column and the description in a second column for wide rows.
///
/// The label and the finished row are clipped to `width`, so an item always paints one row.
fn select_row_content(
    cursor: &str,
    label: &str,
    description: &str,
    selected: bool,
    width: u16,
) -> String {
    let width = usize::from(width.max(1));
    let prefix = if selected { cursor } else { "  " };
    let label_width = SELECT_LABEL_WIDTH.min(width.saturating_sub(display_width(prefix)));
    let label = text::clip_text(label, label_width);
    let mut content = format!(
        "{prefix}{label}{}",
        " ".repeat(label_width.saturating_sub(display_width(&label)))
    );
    if width > SELECT_DESCRIPTION_MIN_WIDTH && !description.is_empty() {
        content.push_str("  ");
        content.push_str(description);
    }
    text::clip_text(&content, width)
}

/// One picker item row in pi's select-list format.
///
/// The selected background covers the padding up to `width`, because the ANSI builder padded
/// inside the styled segment.
fn select_row(label: &str, description: &str, selected: bool, width: u16) -> Line<'static> {
    select_row_with_cursor(SELECT_CURSOR, label, description, selected, width)
}

/// One picker item row whose list paints a cursor other than the select list's `→ `.
fn select_row_with_cursor(
    cursor: &str,
    label: &str,
    description: &str,
    selected: bool,
    width: u16,
) -> Line<'static> {
    let content = select_row_content(cursor, label, description, selected, width);
    select_item_line(content, selected, width)
}

fn select_item_line(content: String, selected: bool, width: u16) -> Line<'static> {
    let style = if selected {
        theme::style(Some("text"), Some("selectedBg"))
    } else {
        theme::fg("muted")
    };
    let line = text::line(vec![text::span(style, content)]);
    if selected {
        text::pad(line, width.max(1))
    } else {
        line
    }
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
        rows.extend(super::tool_card::render_with_inset(
            &detail,
            app.show_streaming_tool_details,
            false,
            usize::from(width.max(1)),
            app.workspace_root.as_deref(),
            &details_key,
            app.output_pad.min(1),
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
                super::tool_card::format_size(call.arguments.len() as u64)
            ),
        ));
    }
    text::clip(text::line(spans), width.max(1))
}

/// pi's one-line description for a thinking level, shown beside the level in the picker.
fn thinking_level_description(level: &str) -> &'static str {
    match level {
        "off" => "No reasoning",
        "minimal" => "Very brief reasoning (~1k tokens)",
        "low" => "Light reasoning (~2k tokens)",
        "medium" => "Moderate reasoning (~8k tokens)",
        "high" => "Deep reasoning (~16k tokens)",
        "xhigh" => "Extra-high reasoning (~32k tokens)",
        "max" => "Maximum reasoning",
        _ => "",
    }
}

fn thinking_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "apply"),
        (&[keymap::THINKING_SAVE], "default"),
        (&[keymap::SELECT_CANCEL], "cancel"),
    ]
}

#[cfg(test)]
fn thinking_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(thinking_picker_block(app, width).rows)
}

fn thinking_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.thinking_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([header_row("Thinking level")]);
    let current = match app.thinking_selection {
        ThinkingSelection::Unspecified => None,
        selection => Some(thinking_selection_label(selection)),
    };
    for (index, item) in picker.items.iter().enumerate() {
        let description = thinking_level_description(&item.value);
        let description = if current == Some(item.value.as_str()) {
            if description.is_empty() {
                "current".to_owned()
            } else {
                format!("{description} · current")
            }
        } else {
            description.to_owned()
        };
        rows.push_item(
            [select_row(
                &item.value,
                &description,
                index == picker.selected,
                width,
            )],
            index,
            index == picker.selected,
        );
    }
    rows.push(hint_row(app, width, &thinking_picker_hints()));
    rows
}

/// The `/btw` list footer: walk the questions, reopen one, leave.
fn side_question_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "reopen"),
        (&[keymap::SELECT_CANCEL], "close"),
    ]
}

/// The most side questions the `/btw` list shows at once; a longer history scrolls with the
/// selection.
const SIDE_QUESTION_PICKER_ITEMS: usize = 6;

/// How long ago `elapsed_ms` was, the short way a list row says it.
fn side_question_age(elapsed_ms: u64) -> String {
    let minutes = elapsed_ms / 60_000;
    match minutes {
        0 => "just now".to_owned(),
        1..=59 => format!("{minutes}m ago"),
        60..=1_439 => format!("{}h ago", minutes / 60),
        _ => format!("{}d ago", minutes / 1_440),
    }
}

/// One side question's two rows in the `/btw` list: the question with when it was asked, then the
/// start of its answer.
fn side_question_item_rows(
    question: &crate::SideQuestion,
    selected: bool,
    now_ms: u64,
    width: u16,
) -> [Line<'static>; 2] {
    let columns = usize::from(width.max(1));
    let prefix = if selected { SELECT_CURSOR } else { "  " };
    let when = match &question.status {
        crate::SideQuestionStatus::Asking => "answering…".to_owned(),
        crate::SideQuestionStatus::Failed(_) => "failed".to_owned(),
        crate::SideQuestionStatus::Answered { .. } => {
            side_question_age(now_ms.saturating_sub(question.asked_at_ms))
        }
    };
    let room = columns.saturating_sub(display_width(prefix) + display_width(&when) + 2);
    let title = text::clip_text(&question.question, room);
    let gap = " ".repeat(
        columns
            .saturating_sub(display_width(prefix) + display_width(&title) + display_width(&when)),
    );
    let preview = question
        .answer
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(sanitize_single_line)
        .unwrap_or_default();
    let preview = format!(
        "    {}",
        text::clip_text(&preview, columns.saturating_sub(4))
    );
    if selected {
        let row = theme::style(Some("text"), Some("selectedBg"));
        let muted = theme::style(Some("muted"), Some("selectedBg"));
        [
            text::pad(
                text::line(vec![
                    text::span(row.add_modifier(Modifier::BOLD), format!("{prefix}{title}")),
                    text::span(muted, format!("{gap}{when}")),
                ]),
                width.max(1),
            ),
            text::pad(text::line(vec![text::span(muted, preview)]), width.max(1)),
        ]
    } else {
        [
            text::line(vec![
                text::plain(prefix),
                text::span(theme::fg("text"), title),
                text::plain(gap),
                text::span(theme::fg("dim"), when),
            ]),
            text::line(vec![text::span(theme::fg("muted"), preview)]),
        ]
    }
}

/// The `/btw` list: the tab's side questions newest first, a window of them around the selection
/// when there are more than fit.
fn side_question_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.side_question_picker else {
        return PickerBlock::default();
    };
    let total = app.side_questions.len();
    let mut rows = PickerBlock::new([header_row(format!("Side questions · {total}"))]);
    let start = picker
        .selected
        .saturating_sub(SIDE_QUESTION_PICKER_ITEMS / 2)
        .min(total.saturating_sub(SIDE_QUESTION_PICKER_ITEMS));
    let now = unix_now_ms();
    for (index, question) in app
        .side_questions_newest_first()
        .enumerate()
        .skip(start)
        .take(SIDE_QUESTION_PICKER_ITEMS)
    {
        rows.push_item(
            side_question_item_rows(question, index == picker.selected, now, width),
            index,
            index == picker.selected,
        );
    }
    if total > SIDE_QUESTION_PICKER_ITEMS {
        let end = (start + SIDE_QUESTION_PICKER_ITEMS).min(total);
        rows.push(text::line(vec![text::span(
            theme::fg("dim"),
            format!("  {}–{end} of {total}", start + 1),
        )]));
    }
    rows.push(hint_row(app, width, &side_question_picker_hints()));
    rows
}

/// Shared keys for confirming an action or keeping the current state.
fn confirmation_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "confirm"),
        (&[keymap::SELECT_CANCEL], "keep"),
    ]
}

fn goal_confirmation_block(app: &App, width: u16) -> PickerBlock {
    if app.state == crate::RunState::AwaitingInteraction {
        return PickerBlock::default();
    }
    let (Some(prompt), Some(goal)) = (&app.goal_confirmation, app.goal_state.current()) else {
        return PickerBlock::default();
    };
    let (title, confirm, description, cancel) = match &prompt.action {
        crate::GoalConfirmationAction::Replace { .. } => (
            "Replace goal?",
            "Replace current goal",
            "reset usage and start the new objective",
            "Keep current goal",
        ),
        crate::GoalConfirmationAction::Resume => (
            "Resume goal?",
            "Resume goal",
            "continue working on this objective",
            "Resume later",
        ),
    };
    let columns = usize::from(width.max(1));
    let mut rows = PickerBlock::new([
        header_row(title),
        muted_row(text::clip_text(
            &format!(
                "{} · {}",
                goal.status.label(),
                sanitize_single_line(&goal.title)
            ),
            columns,
        )),
    ]);
    if let crate::GoalConfirmationAction::Replace { draft } = &prompt.action {
        rows.push(muted_row(text::clip_text(
            &format!("New · {}", sanitize_single_line(&draft.objective)),
            columns,
        )));
    }
    rows.push(blank_row());
    for (index, (label, detail)) in [(confirm, description), (cancel, "")]
        .into_iter()
        .enumerate()
    {
        let selected = index == prompt.selected;
        rows.push_item(
            [select_row(label, detail, selected, width)],
            index,
            selected,
        );
    }
    rows.push(hint_row(app, width, &confirmation_hints()));
    rows
}

/// The confirmation the status band's compaction icon opens: what compacting does, how full the
/// context is, and the two answers, compacting first.
fn compact_confirm_block(app: &App, width: u16) -> PickerBlock {
    let Some(selected) = app.compact_confirm else {
        return PickerBlock::default();
    };
    let columns = usize::from(width.max(1));
    let used = match (app.context_percent, app.context_window) {
        (Some(percent), Some(window)) => format!(
            "{percent:.0}% of {} tokens in use",
            crate::format_token_count(window)
        ),
        _ => "Context use not reported yet".to_owned(),
    };
    let automatic = if app.auto_compaction_enabled {
        "automatic compaction on"
    } else {
        "automatic compaction off"
    };
    let mut rows = PickerBlock::new([
        header_row("Compact the context?"),
        muted_row(text::clip_text(
            "Summarizes the conversation so far, so the model keeps working with more room.",
            columns,
        )),
        dim_row(text::clip_text(&format!("{used} · {automatic}"), columns)),
        blank_row(),
    ]);
    for (index, (label, description)) in [
        ("Compact now", "summarize the history and continue"),
        ("Not now", "keep the context as it is"),
    ]
    .into_iter()
    .enumerate()
    {
        rows.push_item(
            [select_row(label, description, index == selected, width)],
            index,
            index == selected,
        );
    }
    rows.push(hint_row(app, width, &confirmation_hints()));
    rows
}

fn bug_report_block(app: &App, width: u16) -> PickerBlock {
    let Some(prompt) = &app.bug_report_prompt else {
        return PickerBlock::default();
    };
    let columns = usize::from(width.max(1));
    let mut rows = PickerBlock::new([
        header_row("Send a private report to Vanora support?"),
        muted_row(text::clip_text(
            "Includes the version, platform, and available session and model error metadata.",
            columns,
        )),
        muted_row(text::clip_text(
            "Signed-out reports are anonymous. Including the conversation sends its text and tool output.",
            columns,
        )),
        blank_row(),
    ]);
    if !prompt.description.is_empty() {
        rows.push(muted_row(text::clip_text(
            &sanitize_single_line(&prompt.description),
            columns,
        )));
    }
    for (index, label) in prompt.choices().iter().enumerate() {
        rows.push_item(
            [select_row(label, "", index == prompt.selected, width)],
            index,
            index == prompt.selected,
        );
    }
    rows.push(hint_row(
        app,
        width,
        &[
            (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
            (&[keymap::SELECT_CONFIRM], "confirm"),
            (&[keymap::SELECT_CANCEL], "cancel"),
        ],
    ));
    rows
}

/// The permission preset picker footer: move, apply, close.
fn permissions_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "apply"),
        (&[keymap::SELECT_CANCEL], "close"),
    ]
}

fn permissions_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.permission_preset_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([header_row("Permissions")]);
    for (index, preset) in PermissionPreset::ALL.iter().enumerate() {
        let mut description = permission_preset_description(*preset).to_owned();
        if app.permission_preset == Some(*preset) {
            description = format!("current · {description}");
            if let Some(settings) = &app.permission_settings {
                description.push_str(" · ");
                description.push_str(&permission_settings_description(settings));
            }
        }
        rows.push_item(
            [select_row(
                permission_preset_label(*preset),
                &description,
                index == picker.selected,
                width,
            )],
            index,
            index == picker.selected,
        );
    }
    rows.push(hint_row(app, width, &permissions_picker_hints()));
    rows
}

/// The theme picker footer: preview a theme, save it, leave.
fn theme_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "preview"),
        (&[keymap::SELECT_CONFIRM], "save"),
        (&[keymap::SELECT_CANCEL], "cancel"),
    ]
}

/// pi's theme item: the current theme carries the `✓ ` label prefix and reads `(current)` where a
/// theme's description goes, while every other item names its appearance.
fn theme_picker_item(setting: &str) -> (String, String) {
    let label = theme::setting_label(setting);
    if setting == theme::active_setting() {
        (format!("✓ {label}"), "(current)".to_owned())
    } else {
        (format!("  {label}"), theme::describe_setting(setting))
    }
}

#[cfg(test)]
fn theme_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(theme_picker_block(app, width).rows)
}

fn theme_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.theme_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([header_row("Theme")]);
    for (index, selected) in picker.selection().rows() {
        let (label, description) = theme_picker_item(&picker.items[index]);
        rows.push_item(
            [select_row(&label, &description, selected, width)],
            index,
            selected,
        );
    }
    rows.push(hint_row(app, width, &theme_picker_hints()));
    rows
}

/// One painted run of a picker row: the text and the theme tokens and weight it prints with.
#[derive(Clone)]
struct RowRun {
    text: String,
    foreground: Option<&'static str>,
    background: Option<&'static str>,
    bold: bool,
    /// The reverse-video block that marks a query row's cursor.
    reversed: bool,
}

/// One run in `foreground`, with no band behind it and no bold text.
fn row_run(foreground: Option<&'static str>, text: impl Into<String>) -> RowRun {
    RowRun {
        text: text.into(),
        foreground,
        background: None,
        bold: false,
        reversed: false,
    }
}

/// The columns `runs` paint.
fn runs_width(runs: &[RowRun]) -> usize {
    runs.iter().map(|run| display_width(&run.text)).sum()
}

/// `runs` cut to `width` columns, so one row never wraps into the row below it.
fn clip_runs(runs: impl IntoIterator<Item = RowRun>, width: usize) -> Vec<RowRun> {
    let mut remaining = width;
    let mut clipped = Vec::new();
    for mut run in runs {
        if remaining == 0 {
            break;
        }
        let text = text::clip_text(&run.text, remaining);
        remaining -= display_width(&text);
        run.text = text;
        if !run.text.is_empty() {
            clipped.push(run);
        }
    }
    clipped
}

/// The prompt pi's `Input` puts in front of an editable query line.
const QUERY_PROMPT: &str = "> ";

/// The visible window of a query line: the text before the cursor, the grapheme under it (or the
/// space past the end), and the text after it, panned so the cursor stays inside `width`.
pub(crate) fn query_line_window(line: &LineEditor, width: usize) -> (String, String, String) {
    // Sanitise grapheme by grapheme so the query's grapheme cursor still indexes the painted text.
    let graphemes = line
        .query
        .graphemes(true)
        .map(sanitize_single_line)
        .collect::<Vec<_>>();
    let cursor = line.cursor.min(graphemes.len());
    let total = graphemes
        .iter()
        .map(|grapheme| display_width(grapheme))
        .sum::<usize>();
    let (start, visible_width) = if total < width {
        (0, width)
    } else {
        // Past the end the cursor needs a column of its own, so the text takes one less.
        let scroll_width = if cursor == graphemes.len() {
            width.saturating_sub(1)
        } else {
            width
        };
        let cursor_col = graphemes[..cursor]
            .iter()
            .map(|grapheme| display_width(grapheme))
            .sum::<usize>();
        let cursor_width = graphemes
            .get(cursor)
            .map_or(1, |grapheme| display_width(grapheme).max(1));
        let half = scroll_width / 2;
        let mut start = if scroll_width == 0 || cursor_col < half {
            0
        } else if cursor_col > total.saturating_sub(half) {
            total.saturating_sub(scroll_width)
        } else {
            cursor_col - half
        };
        if cursor < graphemes.len() {
            let cursor_end = cursor_col + cursor_width;
            if cursor_end > start + scroll_width {
                start = cursor_end.saturating_sub(scroll_width);
            }
            if cursor_col < start {
                start = cursor_col;
            }
        }
        (start, scroll_width)
    };
    let end_col = start + visible_width;
    let mut before = String::new();
    let mut at = String::new();
    let mut after = String::new();
    let mut column = 0;
    for (index, grapheme) in graphemes.iter().enumerate() {
        let grapheme_width = display_width(grapheme);
        let next = column + grapheme_width;
        if column < start {
            column = next;
            continue;
        }
        if next > end_col {
            if index == cursor && before.is_empty() && at.is_empty() {
                at.push_str(grapheme);
            }
            break;
        }
        if index == cursor {
            at.push_str(grapheme);
        } else if index < cursor {
            before.push_str(grapheme);
        } else {
            after.push_str(grapheme);
        }
        column = next;
    }
    if at.is_empty() {
        at = " ".to_owned();
    }
    (before, at, after)
}

/// One editable query row: pi's `> ` prompt, the query at its real cursor, and the
/// reverse-video cursor block, panned and clipped to one row.
fn query_row_runs(line: &LineEditor, width: u16, cursor_visible: bool) -> Vec<RowRun> {
    let width = usize::from(width.max(1));
    let prompt = text::clip_text(QUERY_PROMPT, width);
    let available = width.saturating_sub(display_width(&prompt));
    let (before, at, after) = query_line_window(line, available);
    let mut cursor = row_run(None, at);
    cursor.reversed = cursor_visible;
    clip_runs(
        [
            row_run(Some("muted"), prompt),
            row_run(None, before),
            cursor,
            row_run(None, after),
        ],
        width,
    )
}

/// The `selectedBg` band pi paints behind the selected row: every run of the row takes it.
fn band_runs(runs: &mut [RowRun]) {
    for run in runs {
        run.background = Some("selectedBg");
    }
}

/// One session picker row from its runs.
fn runs_row(runs: Vec<RowRun>) -> Line<'static> {
    text::line(
        runs.into_iter()
            .map(|run| {
                let style = theme::style(run.foreground, run.background);
                let style = if run.bold {
                    style.add_modifier(Modifier::BOLD)
                } else {
                    style
                };
                let style = if run.reversed {
                    style.add_modifier(Modifier::REVERSED)
                } else {
                    style
                };
                text::span(style, run.text)
            })
            .collect(),
    )
}

/// The title pi writes over the session list; the scope is named here instead of in the rows.
fn session_picker_title(picker: &SessionPicker) -> &'static str {
    if picker.remote {
        return "Resume Session (Server)";
    }
    match picker.scope {
        SessionScope::Current => "Resume Session (Current Folder)",
        SessionScope::All => "Resume Session (All)",
    }
}

/// The right half of the header: the scope indicator, the name filter, and the sort, each in the
/// accent colour while it is the active choice.
fn session_picker_status_runs(picker: &SessionPicker) -> Vec<RowRun> {
    let active = |text: &str| row_run(Some("accent"), text);
    let inactive = |text: &str| row_run(Some("muted"), text);
    let mut runs = if picker.remote {
        Vec::new()
    } else {
        match picker.scope {
            SessionScope::Current => vec![active("◉ Current Folder"), inactive(" | ○ All")],
            SessionScope::All => vec![inactive("○ Current Folder | "), active("◉ All")],
        }
    };
    let name = if picker.named_only { "Named" } else { "All" };
    if !runs.is_empty() {
        runs.push(row_run(None, "  "));
    }
    runs.push(inactive("Name: "));
    runs.push(active(name));
    runs.push(row_run(None, "  "));
    runs.push(inactive("Sort: "));
    runs.push(active(picker.sort.label()));
    runs
}

/// The picker's first row: pi's title on the left and its status pushed to the right edge.
fn session_picker_header_runs(picker: &SessionPicker, width: u16) -> Vec<RowRun> {
    let width = usize::from(width.max(1));
    let right = clip_runs(session_picker_status_runs(picker), width);
    let right_width = runs_width(&right);
    let title = text::clip_text(
        session_picker_title(picker),
        width.saturating_sub(right_width + 1),
    );
    let spacing = width.saturating_sub(display_width(&title) + right_width);
    let mut title_run = row_run(Some("accent"), title);
    title_run.bold = true;
    let mut runs = vec![title_run];
    if spacing > 0 {
        runs.push(row_run(None, " ".repeat(spacing)));
    }
    runs.extend(right);
    runs
}

/// The key pair that walks the list: pi's hints print the two arrows as `↑↓`, and a keymap that
/// binds the walk to anything else keeps the display keys separated.
fn select_keys_display(keymap: &keymap::Keymap) -> String {
    let up = primary_display_keys(keymap, keymap::SELECT_UP);
    let down = primary_display_keys(keymap, keymap::SELECT_DOWN);
    match (arrow_glyph(&up), arrow_glyph(&down)) {
        (Some(up), Some(down)) => format!("{up}{down}"),
        _ => format!("{up}/{down}"),
    }
}

/// The glyph pi's hints print for an arrow key.
fn arrow_glyph(key: &str) -> Option<&'static str> {
    if key.eq_ignore_ascii_case("up") {
        Some("↑")
    } else if key.eq_ignore_ascii_case("down") {
        Some("↓")
    } else {
        None
    }
}

/// The session picker's two hint rows, in pi's split: walking and filtering on the first, the
/// actions on the second. A delete confirmation replaces them with the answers it takes.
fn session_picker_hint_runs(app: &App, picker: &SessionPicker, width: u16) -> [Vec<RowRun>; 2] {
    let width = usize::from(width.max(1));
    let keymap = app.keymap.current();
    let keys = |action: &str| primary_display_keys(&keymap, action);
    if picker.pending_delete().is_some() {
        let answers = hint_steps_text([
            (keys(keymap::SELECT_CONFIRM), "confirm"),
            (keys(keymap::SELECT_CANCEL), "cancel"),
        ]);
        return [
            clip_runs(
                [row_run(Some("error"), format!("Delete session? {answers}"))],
                width,
            ),
            Vec::new(),
        ];
    }
    let mut first = vec![(select_keys_display(&keymap), "select")];
    if !picker.remote {
        first.push((keys(keymap::INPUT_TAB), "scope"));
    }
    first.push((keys(keymap::SESSION_TOGGLE_NAMED_FILTER), "named"));
    if !picker.remote {
        first.push((keys(keymap::SESSION_TOGGLE_PATH), "path"));
    }
    first.push((keys(keymap::SESSION_TOGGLE_SORT), "sort"));
    let mut second = vec![(keys(keymap::SELECT_CONFIRM), "open")];
    if picker.can_manage && !picker.mutation_pending {
        first.push((keys(keymap::SESSION_DELETE), "delete"));
        second.push((keys(keymap::SESSION_RENAME), "rename"));
    }
    second.push((keys(keymap::SELECT_CANCEL), "cancel"));
    [
        hint_step_runs(&first, width),
        hint_step_runs(&second, width),
    ]
}

/// One hint row split into dim key and muted description runs, clipped to `width`.
fn hint_step_runs(steps: &[(String, &'static str)], width: usize) -> Vec<RowRun> {
    let mut runs = Vec::new();
    for (index, (keys, label)) in steps.iter().enumerate() {
        if index > 0 {
            runs.push(row_run(Some("dim"), " · "));
        }
        if !keys.is_empty() {
            runs.push(row_run(Some("dim"), keys.clone()));
            runs.push(row_run(Some("dim"), " "));
        }
        runs.push(row_run(Some("muted"), *label));
    }
    clip_runs(runs, width)
}

/// The message pi prints for an empty list, naming the key that widens the filter.
fn session_picker_empty_runs(app: &App, picker: &SessionPicker, width: u16) -> Vec<RowRun> {
    let keymap = app.keymap.current();
    let message = if picker.named_only {
        format!(
            "  No named sessions found. Press {} to show all.",
            primary_display_keys(&keymap, keymap::SESSION_TOGGLE_NAMED_FILTER)
        )
    } else if picker.scope == SessionScope::Current {
        format!(
            "  No sessions in current folder. Press {} to view all.",
            primary_display_keys(&keymap, keymap::INPUT_TAB)
        )
    } else {
        "  No sessions found".to_owned()
    };
    clip_runs([row_run(Some("muted"), message)], usize::from(width.max(1)))
}

/// The colour pi paints a session row's name: the delete confirmation first, then the session the
/// tab has open, then a name the user set.
fn session_picker_name_color(
    item: &SessionPickerItem,
    picker: &SessionPicker,
) -> Option<&'static str> {
    if picker.pending_delete() == Some(item.id) {
        Some("error")
    } else if picker.current_session == Some(item.id) {
        Some("accent")
    } else if item.is_named() {
        Some("warning")
    } else {
        None
    }
}

/// One session path with the home directory shortened to `~`, like pi's `shortenHomePath`.
fn shorten_session_path(path: &Path, home: Option<&Path>) -> String {
    let path = path.to_string_lossy();
    sanitize_single_line(&crate::shorten_display_path(&path, None, home))
}

/// The prefix pi prints in front of the entry count: the session file while Ctrl+P shows paths,
/// and the working directory while the scope lists every folder.
fn session_picker_item_prefix(item: &SessionPickerItem, picker: &SessionPicker) -> String {
    let home = crate::home_dir();
    let mut prefix = String::new();
    if picker.show_path
        && let Some(path) = item.path.as_deref()
    {
        prefix.push_str(&shorten_session_path(path, home.as_deref()));
        prefix.push(' ');
    }
    if picker.scope == SessionScope::All
        && let Some(cwd) = item.cwd.as_deref()
    {
        prefix.push_str(&shorten_session_path(cwd, home.as_deref()));
        prefix.push(' ');
    }
    prefix
}

/// One session row: pi's `› ` cursor, the tree prefix while the sort threads the sessions, the
/// name in its state colour, and the entry count with the age pushed to the right edge.
fn session_picker_row_runs(
    picker: &SessionPicker,
    item: &SessionPickerItem,
    prefix: &str,
    selected: bool,
    now_ms: u64,
    width: u16,
) -> Vec<RowRun> {
    let width = usize::from(width.max(1));
    let right = format!(
        "{}{}",
        session_picker_item_prefix(item, picker),
        session_picker_item_stats(item, now_ms)
    );
    let right_width = display_width(&right);
    let prefix_width = display_width(prefix);
    let name = text::clip_text(
        &session_picker_item_label(item),
        width
            .saturating_sub(2 + prefix_width + right_width + 2)
            .max(10),
    );
    let spacing = width
        .saturating_sub(2 + prefix_width + display_width(&name) + right_width)
        .max(1);
    let mut name_run = row_run(session_picker_name_color(item, picker), name);
    name_run.bold = selected;
    let cursor = if selected { "› " } else { "  " };
    let right_color = if picker.pending_delete() == Some(item.id) {
        "error"
    } else {
        "dim"
    };
    let mut runs = clip_runs(
        [
            row_run(selected.then_some("accent"), cursor),
            row_run(Some("dim"), prefix),
            name_run,
            row_run(None, " ".repeat(spacing)),
            row_run(Some(right_color), right),
        ],
        width,
    );
    if selected {
        band_runs(&mut runs);
    }
    runs
}

/// The counter row pi prints under a list longer than the visible rows.
fn session_picker_counter_runs(selected: usize, count: usize) -> Vec<RowRun> {
    vec![row_run(
        Some("muted"),
        format!("  ({}/{count})", selected + 1),
    )]
}

#[cfg(test)]
fn session_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(session_picker_block(app, width).rows)
}

fn session_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.session_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([runs_row(session_picker_header_runs(picker, width))]);
    rows.extend(
        session_picker_hint_runs(app, picker, width)
            .into_iter()
            .map(runs_row),
    );
    rows.push(runs_row(query_row_runs(
        &picker.query,
        width,
        matches!(picker.mode, SessionPickerMode::Browse),
    )));
    if let Some(rename) = picker.rename_editor() {
        let name: &str = &rename.name;
        let (before, after) = name
            .grapheme_indices(true)
            .nth(rename.name.cursor)
            .map_or((name, ""), |(byte, _)| name.split_at(byte));
        rows.push(muted_row(
            "  Rename session · Enter save · esc cancel · Ctrl+U clear",
        ));
        rows.push(text::line(vec![
            text::plain("  "),
            text::plain(sanitize_single_line(before)),
            text::span(theme::fg("accent"), "▏"),
            text::plain(sanitize_single_line(after)),
        ]));
    }
    let filtered = &picker.filtered;
    if filtered.is_empty() {
        rows.push(runs_row(session_picker_empty_runs(app, picker, width)));
    }
    let now_ms = unix_now_ms();
    let prefixes = session_picker_tree_prefixes(&picker.items, filtered, picker.sort);
    const VISIBLE_PICKER_ITEMS: usize = 10;
    let start = picker
        .selected
        .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
        .min(filtered.len().saturating_sub(VISIBLE_PICKER_ITEMS));
    for (index, item_index) in filtered
        .iter()
        .enumerate()
        .skip(start)
        .take(VISIBLE_PICKER_ITEMS)
    {
        rows.push_item(
            [runs_row(session_picker_row_runs(
                picker,
                &picker.items[*item_index],
                &prefixes[index],
                index == picker.selected,
                now_ms,
                width,
            ))],
            index,
            index == picker.selected,
        );
    }
    if filtered.len() > VISIBLE_PICKER_ITEMS {
        rows.push(runs_row(session_picker_counter_runs(
            picker.selected,
            filtered.len(),
        )));
    }
    rows
}

/// Pi's help-key text: one key per action, compacted when the keys share a modifier prefix, with
/// the arrow names turned into glyphs.
fn tree_key_text(keymap: &keymap::Keymap, actions: &[&str]) -> String {
    let keys = actions
        .iter()
        .filter_map(|action| keymap.action_keys(action).into_iter().next())
        .map(|key| key.to_lowercase())
        .collect::<Vec<_>>();
    if keys.is_empty() {
        return String::new();
    }
    if keys.len() == 1 {
        return tree_key_token(&keys[0]);
    }
    let prefix_of = |key: &str| {
        key.rfind('+')
            .map_or_else(String::new, |index| key[..=index].to_owned())
    };
    let prefix = prefix_of(&keys[0]);
    if !prefix.is_empty() && keys.iter().all(|key| prefix_of(key) == prefix) {
        let suffixes = keys
            .iter()
            .map(|key| tree_key_token(&key[prefix.len()..]))
            .collect::<Vec<_>>();
        format!("{prefix}{}", suffixes.join("/"))
    } else {
        keys.iter()
            .map(|key| tree_key_token(key))
            .collect::<Vec<_>>()
            .join("/")
    }
}

/// The last segment of a key name as pi prints it: `up`/`down`/`left`/`right` become arrows and
/// the page keys become `pgup`/`pgdn`.
fn tree_key_token(key: &str) -> String {
    let (prefix, token) = key
        .rfind('+')
        .map_or(("", key), |index| (&key[..=index], &key[index + 1..]));
    let prefix = if prefix.starts_with("ctrl+shift+") {
        prefix.replacen("ctrl+shift+", "shift+ctrl+", 1)
    } else {
        prefix.to_owned()
    };
    let prefix = prefix.as_str();
    let token = match token {
        "up" => "↑",
        "down" => "↓",
        "left" => "←",
        "right" => "→",
        "pageup" => "pgup",
        "pagedown" => "pgdn",
        other => other,
    };
    format!("{prefix}{token}")
}

/// The tree help items in pi's `{keys} {label}` shape, in pi's order.
fn tree_help_items(app: &App) -> Vec<String> {
    let keymap = app.keymap.current();
    let step = |actions: &[&str], label: &'static str| {
        let keys = tree_key_text(&keymap, actions);
        if keys.is_empty() {
            label.to_owned()
        } else {
            format!("{keys} {label}")
        }
    };
    let filters = tree_key_text(
        &keymap,
        &[
            keymap::TREE_FILTER_DEFAULT,
            keymap::TREE_FILTER_NO_TOOLS,
            keymap::TREE_FILTER_USER_ONLY,
            keymap::TREE_FILTER_LABELED_ONLY,
            keymap::TREE_FILTER_ALL,
        ],
    );
    let cycle = tree_key_text(
        &keymap,
        &[
            keymap::TREE_FILTER_CYCLE_FORWARD,
            keymap::TREE_FILTER_CYCLE_BACKWARD,
        ],
    );
    vec![
        step(&[keymap::SELECT_UP, keymap::SELECT_DOWN], "move"),
        step(
            &[keymap::EDITOR_CURSOR_LEFT, keymap::EDITOR_CURSOR_RIGHT],
            "page",
        ),
        step(
            &[keymap::TREE_FOLD_OR_UP, keymap::TREE_UNFOLD_OR_DOWN],
            "branch",
        ),
        step(&[keymap::MESSAGE_COPY], "copy"),
        step(&[keymap::TREE_EDIT_LABEL], "label"),
        step(&[keymap::TREE_TOGGLE_LABEL_TIMESTAMP], "label time"),
        if filters.is_empty() {
            "filters".to_owned()
        } else {
            format!("filters {filters}")
        },
        if cycle.is_empty() {
            "cycle".to_owned()
        } else {
            format!("cycle {cycle}")
        },
    ]
}

/// pi's help row under the tree title: the items ` · `-joined and wrapped at `width`, every line
/// muted and indented two columns.
fn tree_help_runs(app: &App, width: u16) -> Vec<Vec<RowRun>> {
    let width = usize::from(width.max(1));
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for item in tree_help_items(app) {
        if current.is_empty() {
            current = format!("  {item}");
        } else if display_width(&current) + 3 + display_width(&item) <= width {
            current.push_str(" · ");
            current.push_str(&item);
        } else {
            lines.push(current);
            current = format!("  {item}");
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
        .into_iter()
        .map(|line| vec![row_run(Some("muted"), text::clip_text(&line, width))])
        .collect()
}

/// The title pi prints over the tree, indented two columns and bold in the accent colour.
fn tree_title_runs() -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), "  Session Tree");
    title.bold = true;
    vec![title]
}

/// The tree's query line: the shared editable row, with the cursor reversed only while the tree
/// owns the keys instead of the label editor.
fn tree_search_runs(line: &LineEditor, focused: bool, width: u16) -> Vec<RowRun> {
    let prompt = "  Type to search: ";
    let available = usize::from(width.max(1))
        .saturating_sub(display_width(prompt))
        .max(1);
    let (before, at, after) = query_line_window(line, available);
    let mut cursor = row_run(
        Some("accent"),
        if at.is_empty() { " ".to_owned() } else { at },
    );
    cursor.reversed = focused;
    clip_runs(
        [
            row_run(Some("muted"), prompt),
            row_run(Some("accent"), before),
            cursor,
            row_run(Some("accent"), after),
        ],
        usize::from(width.max(1)),
    )
}

fn tree_search_row(picker: &BranchPicker, focused: bool, width: u16) -> Option<Line<'static>> {
    picker
        .tree
        .as_ref()
        .map(|tree| runs_row(tree_search_runs(&tree.search_query, focused, width)))
}

/// The columns kept in front of the tree body while the row pans: the `› ` cursor.
const TREE_GUTTER_WIDTH: usize = 2;
/// The fewest columns of the selected entry text the viewport keeps after its anchor.
const MIN_VISIBLE_ANCHOR_CONTENT_WIDTH: usize = 4;
/// The most columns of the selected entry text the viewport keeps after its anchor.
const MAX_VISIBLE_ANCHOR_CONTENT_WIDTH: usize = 20;
/// The fewest columns of context the viewport keeps before the selected anchor.
const MIN_ANCHOR_CONTEXT_WIDTH: usize = 2;
/// The most columns of context the viewport keeps before the selected anchor.
const MAX_ANCHOR_CONTEXT_WIDTH: usize = 12;

/// One tree row in the horizontal viewport: the fixed cursor gutter and the body that pans left
/// with the selected row.
struct TreeViewportRow {
    gutter: Vec<RowRun>,
    body: Vec<RowRun>,
    /// The column where the entry text starts, after the indentation and markers.
    anchor: usize,
    body_width: usize,
    selected: bool,
}

/// One tree row from the parts pi paints: the indent is dim, the fold and path markers are
/// accent, the label is warning, the timestamp is muted, and the entry text takes the colour of
/// its kind. The selected row takes pi's `selectedBg` band and bold entry text.
fn tree_viewport_row(tree: &crate::TreeRow, selected: bool) -> TreeViewportRow {
    let mut body = vec![row_run(Some("dim"), tree.prefix.clone())];
    if !tree.fold_marker.is_empty() {
        body.push(row_run(Some("accent"), tree.fold_marker));
    }
    if tree.on_active_path {
        body.push(row_run(Some("accent"), "• "));
    }
    let anchor = runs_width(&body);
    if let Some(label) = &tree.label {
        body.push(row_run(Some("warning"), format!("[{label}] ")));
    }
    if let Some(timestamp) = &tree.label_timestamp {
        body.push(row_run(Some("muted"), format!("{timestamp} ")));
    }
    body.extend(tree.content.iter().map(|run| RowRun {
        text: run.text.clone(),
        foreground: run.foreground,
        background: None,
        bold: selected,
        reversed: false,
    }));
    let body_width = runs_width(&body);
    let mut gutter = if selected {
        vec![row_run(Some("accent"), "› ")]
    } else {
        vec![row_run(None, "  ")]
    };
    if selected {
        band_runs(&mut gutter);
        band_runs(&mut body);
    }
    TreeViewportRow {
        gutter,
        body,
        anchor,
        body_width,
        selected,
    }
}

/// `runs` with the columns before `start` dropped and at most `width` columns kept, each run
/// keeping its style.
fn slice_runs(runs: &[RowRun], start: usize, width: usize) -> Vec<RowRun> {
    let mut sliced = Vec::new();
    let mut column = 0;
    let mut remaining = width;
    for run in runs {
        if remaining == 0 {
            break;
        }
        let mut text = String::new();
        for grapheme in run.text.graphemes(true) {
            let grapheme_width = crate::grapheme_width(grapheme);
            if column < start {
                column += grapheme_width;
                continue;
            }
            if grapheme_width > remaining {
                remaining = 0;
                break;
            }
            text.push_str(grapheme);
            remaining -= grapheme_width;
        }
        if !text.is_empty() {
            let mut sliced_run = run.clone();
            sliced_run.text = text;
            sliced.push(sliced_run);
        }
    }
    sliced
}

/// The visible tree rows in pi's horizontal viewport: the cursor gutter stays in place and the
/// bodies shift left only when the selected row's entry text would otherwise be cut off.
fn tree_viewport_runs(rows: &[TreeViewportRow], width: u16) -> Vec<Vec<RowRun>> {
    let width = usize::from(width.max(1));
    let viewport_width = width.saturating_sub(TREE_GUTTER_WIDTH);
    let max_body_width = rows
        .iter()
        .map(|row| row.body_width)
        .max()
        .unwrap_or_default();
    let max_scroll = max_body_width.saturating_sub(viewport_width);
    let scroll = if max_scroll == 0 {
        0
    } else {
        rows.iter().find(|row| row.selected).map_or(0, |row| {
            let min_visible = MAX_VISIBLE_ANCHOR_CONTENT_WIDTH
                .min(MIN_VISIBLE_ANCHOR_CONTENT_WIDTH.max(viewport_width / 3));
            if row.anchor <= viewport_width.saturating_sub(min_visible) {
                return 0;
            }
            let context =
                MAX_ANCHOR_CONTEXT_WIDTH.min(MIN_ANCHOR_CONTEXT_WIDTH.max(viewport_width / 4));
            max_scroll.min(row.anchor.saturating_sub(context))
        })
    };
    rows.iter()
        .map(|row| {
            let mut runs = row.gutter.clone();
            if scroll > 0 {
                runs.extend(slice_runs(&row.body, scroll, viewport_width));
            } else {
                runs.extend(row.body.iter().cloned());
            }
            clip_runs(runs, width)
        })
        .collect()
}

/// The filter labels pi appends to the entry count.
fn tree_status_labels(picker: &BranchPicker) -> String {
    let Some(tree) = &picker.tree else {
        return String::new();
    };
    let mut labels = tree.filter.status_label().to_owned();
    if tree.show_label_timestamps {
        labels.push_str(" [+label time]");
    }
    labels
}

/// pi's `Summarize branch?` title, bold in the accent colour.
fn branch_summary_title_runs(title: &str) -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), format!("  {title}"));
    title.bold = true;
    vec![title]
}

/// One row of pi's extension selector: the accent cursor and label when selected, two spaces and
/// the plain label otherwise.
fn branch_summary_option_runs(label: &str, selected: bool) -> Vec<RowRun> {
    let cursor = if selected {
        row_run(Some("accent"), "→ ")
    } else {
        row_run(None, "  ")
    };
    vec![cursor, row_run(selected.then_some("accent"), label)]
}

fn branch_summary_hint(app: &App, width: u16) -> Line<'static> {
    hint_row(
        app,
        width,
        &[
            (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "navigate"),
            (&[keymap::SELECT_CONFIRM], "select"),
            (&[keymap::SELECT_CANCEL], "cancel"),
        ],
    )
}

fn undo_dialog_block(app: &App, width: u16) -> PickerBlock {
    let Some(dialog) = &app.undo_dialog else {
        return PickerBlock::default();
    };
    let width = width.max(1);
    let mut rows = PickerBlock::new([runs_row(branch_summary_title_runs(dialog.title()))]);
    let message = runs_row(vec![row_run(None, sanitize_single_line(&dialog.message))]);
    for line in text::wrap_lines(&[message], usize::from(width)) {
        rows.push(line);
    }
    for line in dialog
        .details
        .iter()
        .skip(dialog.offset)
        .take(crate::undo::PREVIEW_ROWS)
    {
        rows.push(runs_row(clip_runs(
            vec![row_run(None, sanitize_single_line(line))],
            usize::from(width),
        )));
    }
    let confirm = if dialog.confirmation.is_some() {
        if dialog.conversation_only {
            "restore conversation"
        } else {
            "apply to worktree"
        }
    } else {
        ""
    };
    let mut hints: Vec<(&[&str], &str)> = vec![(&[keymap::SELECT_CANCEL], "close")];
    if !confirm.is_empty() {
        hints.insert(0, (&[keymap::SELECT_CONFIRM], confirm));
    }
    if dialog.details.len() > crate::undo::PREVIEW_ROWS {
        hints.insert(0, (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "scroll"));
    }
    rows.push(hint_row(app, width, &hints));
    rows
}

fn branch_summary_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.branch_summary_picker else {
        return PickerBlock::default();
    };
    let width = width.max(1);
    let mut rows = PickerBlock::new([
        runs_row(branch_summary_title_runs("Summarize branch?")),
        blank_row(),
    ]);
    for (index, label) in crate::BRANCH_SUMMARY_OPTIONS.iter().enumerate() {
        rows.push_item(
            [runs_row(clip_runs(
                branch_summary_option_runs(label, index == picker.selected),
                usize::from(width),
            ))],
            index,
            index == picker.selected,
        );
    }
    rows.push(blank_row());
    rows.push(branch_summary_hint(app, width));
    rows
}

fn branch_summary_editor_block(app: &App, width: u16) -> PickerBlock {
    let Some(editor) = &app.branch_summary_editor else {
        return PickerBlock::default();
    };
    let frame_width = width.max(1);
    let cursor = editor.cursor.min(editor.text.graphemes(true).count());
    let (before, after) = editor
        .text
        .grapheme_indices(true)
        .nth(cursor)
        .map_or((editor.text.as_str(), ""), |(byte, _)| {
            (&editor.text[..byte], &editor.text[byte..])
        });
    let mut rows = PickerBlock::new([
        runs_row(branch_summary_title_runs(
            "Custom summarization instructions",
        )),
        blank_row(),
        text::line(vec![
            text::plain("  > ["),
            text::plain(sanitize_single_line(before)),
            text::span(theme::fg("accent"), "▏"),
            text::plain(sanitize_single_line(after)),
            text::plain("]"),
        ]),
        blank_row(),
        hint_row(
            app,
            frame_width,
            &[
                (&[keymap::SELECT_CONFIRM], "summarize"),
                (&[keymap::SELECT_CANCEL], "back"),
            ],
        ),
        blank_row(),
    ]);
    rows.rows = rows
        .rows
        .into_iter()
        .map(|row| text::clip(row, frame_width))
        .collect();
    rows
}

#[cfg(test)]
fn branch_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(branch_picker_block(app, width).rows)
}

fn branch_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.branch_picker else {
        return PickerBlock::default();
    };
    if matches!(picker.kind, BranchPickerKind::Fork) {
        return fork_picker_block(app, picker, width);
    }
    tree_picker_block(app, picker, width)
}

/// The trust picker title, bold in the accent colour like pi's `Project trust`.
fn trust_title_runs() -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), "Project trust");
    title.bold = true;
    vec![title]
}

/// The saved project decision in words; `partial` is the Vanora-only state a
/// project plugin hash set falls into when only some hashes match settings.
fn trust_saved_decision_label(picker: &crate::TrustPicker) -> &'static str {
    match picker.saved_decision() {
        crate::TrustSavedDecision::Trusted => "trusted",
        crate::TrustSavedDecision::Untrusted => "untrusted",
        crate::TrustSavedDecision::Partial => "partial",
    }
}

/// One trust option row: the cursor, pi's saved-option check mark, and the label.
fn trust_option_runs(label: &str, selected: bool, saved: bool, width: u16) -> Vec<RowRun> {
    let cursor = if selected {
        row_run(Some("accent"), "→ ")
    } else {
        row_run(None, "  ")
    };
    let marker = saved.then(|| row_run(Some("accent"), "✓ "));
    let label = row_run(if selected { Some("accent") } else { None }, label);
    clip_runs(
        std::iter::once(cursor)
            .chain(marker)
            .chain(std::iter::once(label)),
        usize::from(width.max(1)),
    )
}

/// The trust picker footer: its keys come from the current keymap.
fn trust_hint_runs(app: &App, width: u16) -> Vec<RowRun> {
    let keymap = app.keymap.current();
    let content = format!(
        "  {} select · {} save · {} cancel",
        select_keys_display(&keymap),
        primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
        primary_display_keys(&keymap, keymap::SELECT_CANCEL),
    );
    clip_runs([row_run(Some("muted"), content)], usize::from(width.max(1)))
}

/// The project trust picker: pi's title and path over the saved decision, the
/// open session's trust state, the project plugin hashes, and the two options.
///
/// The list shows the plugin hashes and whether their saved trust matches.
fn trust_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.trust_picker else {
        return PickerBlock::default();
    };
    let columns = usize::from(width.max(1));
    let workspace = sanitize_single_line(&picker.workspace.display().to_string());
    let session = if picker.session_trusted {
        "trusted"
    } else {
        "untrusted"
    };
    let mut rows = PickerBlock::new([
        runs_row(trust_title_runs()),
        muted_row(text::clip_text(&workspace, columns)),
        blank_row(),
        muted_row(text::clip_text(
            &format!(
                "Saved decision: {} ({workspace})",
                trust_saved_decision_label(picker)
            ),
            columns,
        )),
        if app.remote_access.is_some() {
            muted_row("Core plugin trust is checked when plugins load")
        } else {
            muted_row(text::clip_text(
                &format!("Current session: {session}"),
                columns,
            ))
        },
        dim_row(if app.remote_access.is_some() {
            "Restart the Core to refresh startup plugins."
        } else {
            "Changes apply to future sessions."
        }),
        blank_row(),
    ]);
    for plugin in &picker.plugins {
        let mut runs = vec![row_run(Some("muted"), "  ")];
        if plugin.trusted {
            runs.push(row_run(Some("accent"), "✓ "));
        }
        runs.push(row_run(
            Some(if plugin.trusted { "text" } else { "muted" }),
            sanitize_single_line(&plugin.name),
        ));
        use vanora_protocol::PluginSignatureStatus;
        let signature = match picker.signatures.get(&plugin.name) {
            Some(PluginSignatureStatus::Verified { signer }) => {
                format!("Verified · {}", sanitize_single_line(signer))
            }
            Some(PluginSignatureStatus::UnknownSigner { signer }) => {
                format!("Unknown signer · {}", sanitize_single_line(signer))
            }
            Some(PluginSignatureStatus::Invalid) => "Invalid signature".to_owned(),
            Some(PluginSignatureStatus::Unsigned) => "Unsigned".to_owned(),
            None => "Signature unavailable".to_owned(),
        };
        runs.push(row_run(Some("muted"), format!("  ·  {signature}")));
        rows.push(runs_row(clip_runs(runs, columns)));
    }
    rows.push(blank_row());
    for (index, label) in TRUST_PICKER_OPTIONS.iter().enumerate() {
        rows.push_item(
            [runs_row(trust_option_runs(
                label,
                index == picker.selected,
                picker.option_is_saved(index),
                width,
            ))],
            index,
            index == picker.selected,
        );
    }
    rows.push(blank_row());
    rows.push(runs_row(trust_hint_runs(app, width)));
    rows
}

#[cfg(test)]
fn trust_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(trust_picker_block(app, width).rows)
}

/// pi's title over the fork list, bold in the accent colour.
fn fork_title_runs() -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), "Fork from Message");
    title.bold = true;
    vec![title]
}

/// pi's one-line explanation under the fork title.
const FORK_DESCRIPTION: &str =
    "Select a user message to copy the active path up to that point into a new session";

/// The fork list's footer, with every key taken from the current keymap.
fn fork_hint_content(app: &App) -> String {
    let keymap = app.keymap.current();
    format!(
        "  {} select · {} open · {} cancel",
        select_keys_display(&keymap),
        primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
        primary_display_keys(&keymap, keymap::SELECT_CANCEL),
    )
}

/// One message row of the fork list: the cursor and the message, clipped to `width` and bold
/// while selected.
fn fork_message_runs(message: &str, selected: bool, width: u16) -> Vec<RowRun> {
    let cursor = if selected {
        row_run(Some("accent"), "› ")
    } else {
        row_run(None, "  ")
    };
    let first = message.lines().next().unwrap_or_default();
    let mut message_run = row_run(
        None,
        text::clip_text(first, usize::from(width.max(1)).saturating_sub(2)),
    );
    message_run.bold = selected;
    selected_entry_band(vec![cursor, message_run], selected, width)
}

/// Gives the currently selected fork message the document's full width and scrollback.
pub(crate) fn fork_message_details(app: &App, width: u16) -> Vec<Line<'static>> {
    let Some(picker) = app
        .branch_picker
        .as_ref()
        .filter(|picker| matches!(picker.kind, BranchPickerKind::Fork))
    else {
        return Vec::new();
    };
    let Some(BranchPickerRow::Fork(message)) =
        picker.items.get(picker.selected).map(|item| &item.row)
    else {
        return Vec::new();
    };
    let preview_width = usize::from(picker_inner_width(width)).saturating_sub(2);
    if !message.contains('\n') && display_width(message) <= preview_width {
        return Vec::new();
    }
    let mut rows = vec![
        blank_row(),
        header_row(format!(
            "Message {} of {}",
            picker.selected + 1,
            picker.items.len()
        )),
    ];
    rows.extend(message.split('\n').map(|line| Line::from(line.to_owned())));
    rows.push(dim_row("Shift+PgUp/PgDn scroll"));
    rows
}

/// The counter under a fork entry, `Message 2 of 5`, banded with its message when it is selected.
fn fork_counter_runs(index: usize, count: usize, selected: bool, width: u16) -> Vec<RowRun> {
    let counter = row_run(
        Some("muted"),
        text::clip_text(
            &format!("  Message {} of {count}", index + 1),
            usize::from(width.max(1)),
        ),
    );
    selected_entry_band(vec![counter], selected, width)
}

/// `runs` on pi's `selectedBg` band across the whole row when `selected`, the way the session and
/// tree pickers mark theirs, so the selected entry stands apart from the others by its colour and
/// not only by its cursor and weight.
fn selected_entry_band(mut runs: Vec<RowRun>, selected: bool, width: u16) -> Vec<RowRun> {
    if selected {
        let fill = usize::from(width.max(1)).saturating_sub(runs_width(&runs));
        if fill > 0 {
            runs.push(row_run(None, " ".repeat(fill)));
        }
        band_runs(&mut runs);
    }
    runs
}

/// The fork list: pi's title and explanation over two-line message entries, the window counter,
/// and the selection keys.
fn fork_picker_block(app: &App, picker: &BranchPicker, width: u16) -> PickerBlock {
    let width = width.max(1);
    let mut rows = PickerBlock::new([
        runs_row(fork_title_runs()),
        muted_row(text::clip_text(FORK_DESCRIPTION, usize::from(width))),
    ]);
    if picker.items.is_empty() {
        rows.push(muted_row("  No user messages found"));
        rows.push(muted_row(text::clip_text(
            &fork_hint_content(app),
            usize::from(width),
        )));
        return rows;
    }
    const VISIBLE_PICKER_ITEMS: usize = 10;
    let start = picker
        .selected
        .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
        .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
    let end = (start + VISIBLE_PICKER_ITEMS).min(picker.items.len());
    for (index, item) in picker
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(VISIBLE_PICKER_ITEMS)
    {
        let message = match &item.row {
            BranchPickerRow::Fork(message) => message.as_str(),
            BranchPickerRow::Tree(_) => "",
        };
        // The message, its counter and the gap under it are one selectable entry.
        let selected = index == picker.selected;
        rows.push_item(
            [
                runs_row(fork_message_runs(message, selected, width)),
                runs_row(fork_counter_runs(
                    index,
                    picker.items.len(),
                    selected,
                    width,
                )),
                blank_row(),
            ],
            index,
            selected,
        );
    }
    if start > 0 || end < picker.items.len() {
        rows.push(muted_row(format!(
            "  ({}/{})",
            picker.selected + 1,
            picker.items.len()
        )));
    }
    rows.push(muted_row(text::clip_text(
        &fork_hint_content(app),
        usize::from(width),
    )));
    rows
}

/// The tree rows pi keeps visible: half the terminal, at least five.
fn tree_visible_rows() -> usize {
    #[cfg(test)]
    {
        10
    }
    #[cfg(not(test))]
    {
        crossterm::terminal::size()
            .map(|(_, rows)| (usize::from(rows) / 2).max(5))
            .unwrap_or(10)
    }
}

/// The `/tree` picker: pi's title, wrapped help, and search line over the indented rows and the
/// entry count.
fn tree_picker_block(app: &App, picker: &BranchPicker, width: u16) -> PickerBlock {
    let mut rows = PickerBlock::new([runs_row(tree_title_runs())]);
    rows.extend(tree_help_runs(app, width).into_iter().map(runs_row));
    if let Some(row) = tree_search_row(picker, app.tree_label_edit.is_none(), width) {
        rows.push(row);
    }
    rows.push(picker_border_row(width));
    rows.push(blank_row());
    if let Some(editor) = &app.tree_label_edit {
        let cursor = editor.cursor.min(editor.text.graphemes(true).count());
        let (before, after) = editor
            .text
            .grapheme_indices(true)
            .nth(cursor)
            .map_or((editor.text.as_str(), ""), |(byte, _)| {
                (&editor.text[..byte], &editor.text[byte..])
            });
        rows.push(muted_row("  Label (empty to remove):"));
        rows.push(text::line(vec![
            text::plain("  > ["),
            text::plain(sanitize_single_line(before)),
            text::span(theme::fg("accent"), "▏"),
            text::plain(sanitize_single_line(after)),
            text::plain("]"),
        ]));
        rows.push(muted_row("  Enter save  esc cancel"));
    }
    if picker.items.is_empty() {
        rows.push(muted_row("  No entries found"));
        rows.push(muted_row(format!("  (0/0){}", tree_status_labels(picker))));
        rows.push(blank_row());
        return rows;
    }
    // pi sizes the tree list to half the terminal, so a tall window shows the same slice it
    // would. The row fixtures keep a fixed window because they run without a terminal.
    let visible_items = tree_visible_rows();
    let start = picker
        .selected
        .saturating_sub(visible_items / 2)
        .min(picker.items.len().saturating_sub(visible_items));
    let mut window = Vec::new();
    let mut window_items = Vec::new();
    for (index, item) in picker
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_items)
    {
        if let BranchPickerRow::Tree(tree) = &item.row {
            window_items.push(index);
            window.push(tree_viewport_row(tree, index == picker.selected));
        }
    }
    for (item, runs) in window_items.iter().zip(tree_viewport_runs(&window, width)) {
        rows.push_item([runs_row(runs)], *item, *item == picker.selected);
    }
    rows.push(muted_row(format!(
        "  ({}/{}){}",
        picker.selected + 1,
        picker.items.len(),
        tree_status_labels(picker)
    )));
    rows.push(blank_row());
    rows
}

/// The widest label column the settings list leaves before the value column.
///
/// pi caps the column so a long label cannot push the value off a narrow row.
const SETTINGS_LABEL_MAX_WIDTH: usize = 36;
/// The space between the settings label column and the value column.
const SETTINGS_VALUE_SEPARATOR: &str = "  ";

/// The label column of a settings list: the widest label, capped at
/// [`SETTINGS_LABEL_MAX_WIDTH`].
fn settings_label_width<'a>(labels: impl Iterator<Item = &'a str>) -> usize {
    labels
        .map(display_width)
        .max()
        .unwrap_or_default()
        .min(SETTINGS_LABEL_MAX_WIDTH)
}

/// One settings row: the select cursor, the label padded to `label_width`, and the value.
///
/// The settings list aligns every value after its widest label, so it does not use the select
/// list's fixed description column. The finished row is clipped to `width`, so a row always
/// paints one terminal row.
fn settings_row_content(
    label: &str,
    value: &str,
    label_width: usize,
    selected: bool,
    width: u16,
) -> String {
    let prefix = if selected { SELECT_CURSOR } else { "  " };
    let label = text::clip_text(label, label_width);
    let content = format!(
        "{prefix}{label}{}{SETTINGS_VALUE_SEPARATOR}{value}",
        " ".repeat(label_width.saturating_sub(display_width(&label)))
    );
    text::clip_text(&content, usize::from(width.max(1)))
}

/// One settings row, the selected row in the accent color and every other row in the muted one.
fn settings_row(
    label: &str,
    value: &str,
    label_width: usize,
    selected: bool,
    width: u16,
) -> Line<'static> {
    let content = settings_row_content(label, value, label_width, selected, width);
    let style = if selected {
        theme::fg("accent")
    } else {
        theme::fg("muted")
    };
    text::line(vec![text::span(style, content)])
}

/// The selected setting's description, wrapped to the `width - 4` pi wraps it to and carrying
/// the two spaces it indents every row with.
fn settings_description_lines(description: &str, width: u16) -> Vec<String> {
    let wrap_width = usize::from(width.max(1)).saturating_sub(4).max(1);
    let line = text::line(vec![text::plain(description.to_owned())]);
    text::wrap_lines(&[line], wrap_width)
        .into_iter()
        .map(|line| {
            let wrapped = line
                .spans
                .into_iter()
                .map(|span| span.content.into_owned())
                .collect::<String>();
            format!("  {wrapped}")
        })
        .collect()
}

/// The settings footer: pi names `Space` beside the confirm key because the settings list changes
/// a value on either of them.
fn settings_hint_content(app: &App) -> String {
    let keymap = app.keymap.current();
    if app.compaction_threshold_draft.is_some() {
        return format!(
            "  {}/Space save · {} cancel",
            primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
            primary_display_keys(&keymap, keymap::SELECT_CANCEL),
        );
    }
    format!(
        "  {}/Space to change · {} to cancel",
        primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
        primary_display_keys(&keymap, keymap::SELECT_CANCEL),
    )
}

#[cfg(test)]
fn settings_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(settings_picker_block(app, width).rows)
}

fn settings_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.settings_picker else {
        return PickerBlock::default();
    };
    // The settings list never shows together with the pickers it opens.
    if app.model_picker.is_some()
        || app.theme_picker.is_some()
        || app.thinking_picker.is_some()
        || app.model_thinking_picker.is_some()
        || app.warnings_picker.is_some()
    {
        return PickerBlock::default();
    }
    if let Some(draft) = &app.frame_margins_draft {
        let mut rows = PickerBlock::new([header_row("TUI margins")]);
        let mut add = |index, label, value: &str| {
            let selected = index == draft.selected;
            rows.push_item(
                [settings_row(label, value, 7, selected, width)],
                index,
                selected,
            );
        };
        add(0, "Enabled", crate::bool_value(draft.margins.enabled));
        for (index, side) in crate::preferences::MarginSide::ALL.into_iter().enumerate() {
            let value = draft
                .margins
                .side(side)
                .map_or_else(|| "Auto".to_owned(), |cells| cells.to_string());
            add(index + 1, side.label(), &value);
        }
        let keymap = app.keymap.current();
        rows.push(dim_row(text::clip_text(
            &format!(
                "  ←/→ adjust · {} save · {} cancel",
                primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
                primary_display_keys(&keymap, keymap::SELECT_CANCEL),
            ),
            usize::from(width.max(1)),
        )));
        return rows;
    }
    let mut rows = PickerBlock::new([header_row("Settings")]);
    let label_width = settings_label_width(picker.items.iter().map(|row| row.label()));
    const VISIBLE_PICKER_ITEMS: usize = 10;
    let start = picker
        .selected
        .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
        .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
    for (index, row) in picker
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(VISIBLE_PICKER_ITEMS)
    {
        rows.push_item(
            [settings_row(
                row.label(),
                &settings_row_value(app, *row),
                label_width,
                index == picker.selected,
                width,
            )],
            index,
            index == picker.selected,
        );
    }
    if picker.items.len() > VISIBLE_PICKER_ITEMS {
        rows.push(dim_row(format!(
            "  ({}/{})",
            picker.selected + 1,
            picker.items.len()
        )));
    }
    if let Some(row) = picker.items.get(picker.selected) {
        rows.push(blank_row());
        let description = row.description_for(app);
        rows.extend(
            settings_description_lines(&description, width)
                .into_iter()
                .map(dim_row),
        );
    }
    if app.compaction_threshold_draft.is_some() {
        rows.items.clear();
        rows.push(dim_row(text::clip_text(
            "  ←/→ 1% · PgUp/PgDn 10% · Home default",
            usize::from(width.max(1)),
        )));
    }
    rows.push(blank_row());
    rows.push(dim_row(text::clip_text(
        &settings_hint_content(app),
        usize::from(width.max(1)),
    )));
    rows
}

/// The `Warnings` submenu footer: toggle the one warning or return to settings.
fn warnings_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_CONFIRM], "toggle"),
        (&[keymap::SELECT_CANCEL], "back"),
    ]
}

fn warnings_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.warnings_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([header_row("Warnings")]);
    let label = if app.anthropic_extra_usage_warning {
        "✓ Anthropic extra usage"
    } else {
        "  Anthropic extra usage"
    };
    rows.push_item(
        [select_row(
            label,
            "Warn when Anthropic subscription auth may use paid extra usage",
            picker.selected == 0,
            width,
        )],
        0,
        picker.selected == 0,
    );
    rows.push(hint_row(app, width, &warnings_picker_hints()));
    rows
}

/// The per-model thinking picker's model-list footer: choose a model or go back.
fn model_thinking_model_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "choose"),
        (&[keymap::SELECT_CANCEL], "back"),
    ]
}

/// The per-model thinking picker's level-list footer: save a level or go back.
fn model_thinking_level_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "save"),
        (&[keymap::SELECT_CANCEL], "back"),
    ]
}

/// The two-stage per-model thinking picker: first a model, then its thinking level.
fn model_thinking_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.model_thinking_picker else {
        return PickerBlock::default();
    };
    let levels = match &picker.stage {
        ModelThinkingStage::Models => None,
        ModelThinkingStage::Levels { model } => Some(model),
    };
    let title = match levels {
        Some(model) => format!("Default thinking level for {model}"),
        None => "Default thinking level per model".to_owned(),
    };
    let mut rows = PickerBlock::new([header_row(title)]);
    match levels {
        None => {
            if picker.models.is_empty() {
                rows.push(muted_row("No models available"));
                rows.push(muted_row(
                    "Log in to a provider or configure an API key first",
                ));
            } else {
                for (index, model) in picker.models.iter().enumerate() {
                    let overridden = picker.overrides.get(&model.value).copied();
                    let label = if overridden.is_some() {
                        format!("✓ {}", model.value)
                    } else {
                        format!("  {}", model.value)
                    };
                    let description = match overridden {
                        Some(level) => format!("override {}", thinking_selection_label(level)),
                        None => model.description.clone(),
                    };
                    rows.push_item(
                        [select_row(
                            &label,
                            &description,
                            index == picker.selected,
                            width,
                        )],
                        index,
                        index == picker.selected,
                    );
                }
            }
            rows.push(hint_row(app, width, &model_thinking_model_hints()));
        }
        Some(model) => {
            let current = picker.overrides.get(model).copied();
            for (index, choice) in model_thinking_level_choices(model, &picker.overrides)
                .iter()
                .enumerate()
            {
                let (label, description) = match choice {
                    ModelThinkingLevelChoice::Level(selection) => {
                        let name = thinking_selection_label(*selection);
                        let label = if current == Some(*selection) {
                            format!("✓ {name}")
                        } else {
                            format!("  {name}")
                        };
                        (label, thinking_level_description(name).to_owned())
                    }
                    ModelThinkingLevelChoice::ClearOverride => (
                        "  (clear override)".to_owned(),
                        "Revert to the global default".to_owned(),
                    ),
                };
                rows.push_item(
                    [select_row(
                        &label,
                        &description,
                        index == picker.selected,
                        width,
                    )],
                    index,
                    index == picker.selected,
                );
            }
            rows.push(hint_row(app, width, &model_thinking_level_hints()));
        }
    }
    rows
}

/// pi's note above the model list when the session has no scoped model list, so the picker can
/// only offer the models the configured providers answered with.
const MODEL_PICKER_NO_SCOPE_WARNING: &str =
    "Only showing models from configured providers. Use /login to add providers.";

/// The scope toggle row, shown only when the session has a scoped model list.
fn model_picker_scope_row(scope: ModelScope) -> Line<'static> {
    let active = theme::fg("accent");
    let inactive = theme::fg("muted");
    text::line(vec![
        text::span(theme::fg("muted"), "Scope: "),
        text::span(
            if scope == ModelScope::All {
                active
            } else {
                inactive
            },
            ModelScope::All.label(),
        ),
        text::span(theme::fg("muted"), " | "),
        text::span(
            if scope == ModelScope::Scoped {
                active
            } else {
                inactive
            },
            ModelScope::Scoped.label(),
        ),
    ])
}

/// One model row: `{✓| } {model_id} ({provider})`, then the catalog name when it says more than
/// the id.
fn model_picker_row_content(
    app: &App,
    item: &crate::PromptAutocompleteItem,
    selected: bool,
    width: u16,
) -> String {
    let cursor = if selected { "→ " } else { "  " };
    let current = if app.current_model_value.as_deref() == Some(item.value.as_str()) {
        "✓"
    } else {
        " "
    };
    let mut content = format!("{cursor}{current} {}", model_value_label(&item.value));
    let name = sanitize_single_line(&item.description);
    if let Some(name) = distinct_model_name(&item.value, &name) {
        content.push_str(&format!(" · {name}"));
    }
    if app.default_model_value.as_deref() == Some(item.value.as_str()) {
        content.push_str(" · default");
    }
    text::clip_text(&content, usize::from(width.max(1)))
}

fn model_picker_row(
    app: &App,
    item: &crate::PromptAutocompleteItem,
    selected: bool,
    width: u16,
) -> Line<'static> {
    let content = model_picker_row_content(app, item, selected, width);
    let style = if selected {
        theme::style(Some("text"), Some("selectedBg"))
    } else {
        theme::fg("muted")
    };
    let line = text::line(vec![text::span(style, content)]);
    if selected {
        text::pad(line, width.max(1))
    } else {
        line
    }
}

/// The model picker footer: filter the list, switch scope when the session has one, switch the
/// model, or save it as the default.
fn model_picker_hints(app: &App) -> Vec<PickerHint> {
    let mut hints = vec![
        (&[][..], "type filter"),
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
    ];
    if !app.scoped_models.is_empty() {
        hints.push((&[keymap::INPUT_TAB], "scope"));
    }
    hints.push((&[keymap::SELECT_CONFIRM], "switch"));
    hints.push((&[keymap::MODELS_SAVE], "default"));
    hints.push((&[keymap::SELECT_CANCEL], "cancel"));
    hints
}

#[cfg(test)]
fn model_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(model_picker_block(app, width).rows)
}

fn model_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.model_picker else {
        return PickerBlock::default();
    };
    if let Some(speed) = &picker.speed {
        let mut rows = PickerBlock::new([
            header_row("Select speed"),
            muted_row(format!("  {}", sanitize_single_line(&speed.value))),
        ]);
        let (provider, model_id) = model_picker_identity(&speed.value);
        let fast_description = vanora_core::codex_model_fast_description(provider, model_id)
            .unwrap_or("increased usage");
        for (index, (label, description)) in [("Standard", "default"), ("Fast", fast_description)]
            .into_iter()
            .enumerate()
        {
            rows.push_item(
                [select_row(
                    label,
                    description,
                    index == speed.selected,
                    width,
                )],
                index,
                index == speed.selected,
            );
        }
        rows.push(hint_row(
            app,
            width,
            &[
                (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
                (&[keymap::SELECT_CONFIRM], "apply"),
                (&[keymap::SELECT_CANCEL], "back"),
            ],
        ));
        return rows;
    }
    let mut rows = PickerBlock::new([header_row("Select model")]);
    if app.scoped_models.is_empty() {
        rows.push(warning_row(MODEL_PICKER_NO_SCOPE_WARNING));
    } else {
        rows.push(model_picker_scope_row(app.model_picker_scope));
    }
    rows.push(runs_row(query_row_runs(&picker.query, width, true)));
    let filtered = &picker.filtered;
    if filtered.is_empty() {
        rows.push(muted_row("  No matching models"));
    } else {
        const VISIBLE_PICKER_ITEMS: usize = 10;
        let start = picker
            .selected
            .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
            .min(filtered.len().saturating_sub(VISIBLE_PICKER_ITEMS));
        for (index, item_index) in filtered
            .iter()
            .enumerate()
            .skip(start)
            .take(VISIBLE_PICKER_ITEMS)
        {
            rows.push_item(
                [model_picker_row(
                    app,
                    &picker.items[*item_index],
                    index == picker.selected,
                    width,
                )],
                index,
                index == picker.selected,
            );
        }
        if filtered.len() > VISIBLE_PICKER_ITEMS {
            rows.push(muted_row(format!(
                "  ({}/{})",
                picker.selected + 1,
                filtered.len()
            )));
        }
        if let Some(selected_item) = picker
            .filtered_item(picker.selected)
            .or_else(|| filtered.first().and_then(|index| picker.items.get(*index)))
        {
            rows.push(muted_row(format!(
                "  Model Name: {}",
                model_picker_display_name(selected_item)
            )));
        }
    }
    match model_picker_refresh_status(app) {
        Some(ModelPickerRefreshStatus::Refreshing) => {
            rows.push(muted_row("  Refreshing model catalogs…"));
        }
        Some(ModelPickerRefreshStatus::Failed(status)) => {
            rows.push(error_row(sanitize_single_line(status)));
        }
        None => {}
    }
    rows.push(hint_row(app, width, &model_picker_hints(app)));
    rows
}

fn role_model_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.role_model_picker else {
        return PickerBlock::default();
    };
    let choices = picker.choices();
    let role = picker.role_for_model_list();
    let parent = app
        .current_model_value
        .as_deref()
        .unwrap_or(&app.model_label);
    let mut rows = PickerBlock::new([header_row(match role {
        Some(role) => format!("Model for {role}"),
        None => "Subagent role models".to_owned(),
    })]);
    if let Some(role) = role {
        rows.push(muted_row(format!(
            "Current model · {}",
            picker.role_model_label(role, parent)
        )));
    }
    rows.push(runs_row(query_row_runs(&choices.query, width, true)));
    let saved_model = role.map(|role| picker.saved_model(role));
    let gutter_width = display_width(SELECT_CURSOR) + if saved_model.is_some() { 2 } else { 0 };
    let content_width = usize::from(width).saturating_sub(gutter_width);
    // Measure all matches so the second column stays in place as the list scrolls.
    // On narrow terminals give the model label the entire row after the markers.
    let show_description = usize::from(width) > SELECT_DESCRIPTION_MIN_WIDTH;
    let label_width = if show_description {
        let max_label_width = content_width - content_width / 3;
        choices
            .filtered
            .iter()
            .map(|index| display_width(&choices.items[*index].label))
            .max()
            .unwrap_or_default()
            .min(max_label_width)
    } else {
        content_width
    };
    let visible = crate::role_models::VISIBLE_ROWS;
    let start = choices
        .selected
        .saturating_sub(visible / 2)
        .min(choices.filtered.len().saturating_sub(visible));
    for (index, item) in choices
        .filtered
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
    {
        let item = &choices.items[*item];
        let selected = choices.selected == index;
        let cursor = if selected { SELECT_CURSOR } else { "  " };
        let marker = match saved_model {
            Some(saved) if saved == item.value => "✓ ",
            Some(_) => "  ",
            None => "",
        };
        let label = super::status_line::truncate_right(&item.label, label_width);
        let mut content = format!("{cursor}{marker}{label}");
        if show_description {
            let description = if role.is_some() {
                sanitize_single_line(&item.description)
            } else {
                picker.role_model_label(&item.value, parent)
            };
            if !description.is_empty() {
                let padding = label_width - display_width(&label) + 2;
                let description_width = content_width.saturating_sub(label_width + 2);
                let description =
                    super::status_line::truncate_right(&description, description_width);
                content.push_str(&" ".repeat(padding));
                content.push_str(&description);
            }
        }
        rows.push_item(
            [select_item_line(
                text::clip_text(&content, usize::from(width)),
                selected,
                width,
            )],
            index,
            selected,
        );
    }
    if choices.filtered.is_empty() {
        rows.push(muted_row(if role.is_some() {
            "No matching models"
        } else {
            "No matching roles"
        }));
    }
    rows.push(hint_row(
        app,
        width,
        &[
            (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
            (
                &[keymap::SELECT_CONFIRM],
                if role.is_some() { "apply" } else { "open" },
            ),
            (
                &[keymap::SELECT_CANCEL],
                if role.is_some() { "back" } else { "close" },
            ),
        ],
    ));
    rows
}

/// The name the model picker's tail row shows: the catalog name, or the model id when the catalog
/// has none, with the provider it comes from.
fn model_picker_display_name(item: &crate::PromptAutocompleteItem) -> String {
    let (provider, model_id) = model_picker_identity(&item.value);
    let name = sanitize_single_line(&item.description);
    if name.is_empty() {
        model_with_provider(provider, model_id)
    } else {
        model_with_provider(provider, &name)
    }
}

/// The refresh state the model picker paints below the list: the catalog refresh still in flight,
/// or the failure the last one left in the status line.
enum ModelPickerRefreshStatus<'a> {
    Refreshing,
    Failed(&'a str),
}

pub(crate) fn model_picker_diagnostics(app: &App) -> impl Iterator<Item = &str> {
    let shows_models = app
        .model_picker
        .as_ref()
        .is_some_and(|picker| picker.speed.is_none());
    let warning =
        (shows_models && app.scoped_models.is_empty()).then_some(MODEL_PICKER_NO_SCOPE_WARNING);
    let failure = match model_picker_refresh_status(app) {
        Some(ModelPickerRefreshStatus::Failed(message)) if shows_models => Some(message),
        _ => None,
    };
    warning.into_iter().chain(failure)
}

fn model_picker_refresh_status(app: &App) -> Option<ModelPickerRefreshStatus<'_>> {
    if app.model_catalog_refresh.is_some() {
        return Some(ModelPickerRefreshStatus::Refreshing);
    }
    app.status
        .starts_with(MODEL_CATALOG_REFRESH_FAILED)
        .then_some(ModelPickerRefreshStatus::Failed(app.status.as_str()))
}

/// The scoped-models editor's subtitle: what the list edits, without repeating the footer keys.
fn scoped_models_subtitle(app: &App) -> String {
    if !app.can_save_model_scope() {
        return "  Applies to this session.".to_owned();
    }
    format!(
        "  Session-only. {} to save to settings.",
        app.keymap.current().display_keys(keymap::MODELS_SAVE)
    )
}

/// pi's title over the scope editor: the accent colour and bold.
fn scoped_models_title_runs() -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), "Model Configuration");
    title.bold = true;
    vec![title]
}

/// One scoped-models row: the cursor, the check, the id with its provider, and the distinct name.
///
/// The id, the cursor and the check take the accent colour on the selected row; the name and the
/// provider stay muted, the way pi paints the row.
fn scoped_models_row_runs(
    item: &ScopedModelsEditorItem,
    enabled: bool,
    selected: bool,
    width: u16,
) -> Vec<RowRun> {
    let mut runs = Vec::new();
    runs.push(if selected {
        row_run(Some("accent"), SELECT_CURSOR)
    } else {
        row_run(None, "  ")
    });
    runs.push(if enabled {
        row_run(Some("accent"), "✓ ")
    } else {
        row_run(None, "  ")
    });
    let id = sanitize_single_line(&item.model_id);
    runs.push(if selected {
        row_run(Some("accent"), id)
    } else {
        row_run(None, id)
    });
    let provider = sanitize_single_line(&item.provider);
    if !provider.is_empty() {
        runs.push(row_run(Some("muted"), format!(" ({provider})")));
    }
    if let Some(name) = distinct_model_name(&item.key, &item.name) {
        runs.push(row_run(
            Some("muted"),
            format!(" · {}", sanitize_single_line(name)),
        ));
    }
    clip_runs(runs, usize::from(width.max(1)))
}

/// The name the editor's tail row shows: the catalog name, or the model id when it has none, with
/// the provider it comes from.
fn scoped_models_model_name(item: &ScopedModelsEditorItem) -> String {
    let name = if item.name.trim().is_empty() {
        &item.model_id
    } else {
        &item.name
    };
    model_with_provider(&item.provider, name)
}

/// The enabled count the footer ends with; `None` is the implicit all-models scope.
fn scoped_models_enabled_count(editor: &ScopedModelsEditor) -> String {
    let total = editor.items.len();
    let enabled = match editor.enabled_ids.as_deref() {
        None => total,
        Some(ids) => editor
            .items
            .iter()
            .filter(|item| ids.contains(&item.key))
            .count(),
    };
    format!("{enabled}/{total} enabled")
}

/// pi's combined footer row: every scope action, the enabled count, and the unsaved mark.
fn scoped_models_footer_runs(app: &App, editor: &ScopedModelsEditor, width: u16) -> Vec<RowRun> {
    let content = format!(
        "{} · {}",
        hint_content(app, &scoped_models_hints(app.can_save_model_scope())),
        scoped_models_enabled_count(editor)
    );
    let mut runs = vec![row_run(Some("dim"), content)];
    if editor.dirty && app.can_save_model_scope() {
        runs.push(row_run(Some("warning"), " (unsaved)"));
    }
    clip_runs(runs, usize::from(width.max(1)))
}

/// The scoped-models editor footer: toggle rows, bulk-select, reorder, save, and close.
fn scoped_models_hints(can_save: bool) -> Vec<PickerHint> {
    let mut hints: Vec<PickerHint> = vec![
        (&[keymap::SELECT_CONFIRM], "toggle"),
        (&[keymap::MODELS_ENABLE_ALL], "all"),
        (&[keymap::MODELS_CLEAR_ALL], "clear"),
        (&[keymap::MODELS_TOGGLE_PROVIDER], "provider"),
        (
            &[keymap::MODELS_REORDER_UP, keymap::MODELS_REORDER_DOWN],
            "reorder",
        ),
    ];
    if can_save {
        hints.push((&[keymap::MODELS_SAVE], "save"));
    }
    hints.push((&[keymap::SELECT_CANCEL], "close"));
    hints
}

#[cfg(test)]
fn scoped_models_editor(app: &App, width: u16) -> Vec<Line<'static>> {
    block(scoped_models_editor_block(app, width).rows)
}

fn scoped_models_editor_block(app: &App, width: u16) -> PickerBlock {
    let Some(editor) = &app.scoped_models_editor else {
        return PickerBlock::default();
    };
    let filtered = filtered_scoped_models_indices(&editor.items, &app.scoped_models_query);
    let selected = editor.selected.min(filtered.len().saturating_sub(1));
    let mut rows = PickerBlock::new([
        runs_row(scoped_models_title_runs()),
        muted_row(scoped_models_subtitle(app)),
        runs_row(query_row_runs(&app.scoped_models_query, width, true)),
    ]);
    if filtered.is_empty() {
        rows.push(muted_row("  No matching models"));
    } else {
        let start = selected
            .saturating_sub(SCOPED_MODELS_VISIBLE / 2)
            .min(filtered.len().saturating_sub(SCOPED_MODELS_VISIBLE));
        for (position, item_index) in filtered
            .iter()
            .copied()
            .enumerate()
            .skip(start)
            .take(SCOPED_MODELS_VISIBLE)
        {
            let item = &editor.items[item_index];
            let enabled = scoped_selection_is_enabled(editor.enabled_ids.as_deref(), &item.key);
            rows.push_item(
                [runs_row(scoped_models_row_runs(
                    item,
                    enabled,
                    position == selected,
                    width,
                ))],
                position,
                position == selected,
            );
        }
        if filtered.len() > SCOPED_MODELS_VISIBLE {
            rows.push(muted_row(format!(
                "  ({}/{})",
                selected + 1,
                filtered.len()
            )));
        }
        rows.push(muted_row(format!(
            "  Model Name: {}",
            scoped_models_model_name(&editor.items[filtered[selected]])
        )));
    }
    rows.push(runs_row(scoped_models_footer_runs(app, editor, width)));
    rows
}

/// Docks the login panel and records its selectable rows or scroll bounds.
fn push_login_panel(
    lines: &mut Vec<Line<'static>>,
    rows: &mut DockPickerRows,
    app: &App,
    width: u16,
    max_rows: usize,
) {
    let available = dock_rows_left(lines, max_rows);
    let Some(panel) = login::render_panel(app, usize::from(width), available) else {
        return;
    };
    let content_rows = panel.lines.len().saturating_sub(2);
    let picker = PickerBlock {
        rows: panel.lines.into_iter().skip(1).take(content_rows).collect(),
        items: panel
            .items
            .into_iter()
            .map(|(row, item)| (row - 1, item))
            .collect(),
        selected_row: panel.selected_row.map(|row| row - 1),
    };
    let picker = if panel.framed {
        picker.fit_height(available).framed(width)
    } else {
        picker
    };
    rows.login_scroll = panel.scroll;
    push_dock_picker(
        lines,
        rows,
        PickerMouseTarget::Login,
        PickerMouseActivate::Confirm,
        picker,
    );
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::ops::Range;
    use std::path::PathBuf;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::text::Line;

    use super::*;
    use crate::widgets::{init_test_theme, text};
    use crate::{
        BranchPicker, BranchPickerItem, BranchPickerKind, BranchSummaryEditor, BranchSummaryPicker,
        EntryId, InteractionKind, ModelCatalogRefreshRequest, ModelScope, ModelThinkingPicker,
        ModelThinkingStage, PermissionPresetPicker, PromptAutocompleteItem, RunState, ScopedModel,
        ScopedModelsEditor, ScopedModelsEditorItem, SessionId, SessionPicker, SessionPickerItem,
        SessionRenameEditor, SessionScope, SessionSort, SessionTreeFilter, SessionTreeState,
        SettingsPicker, SettingsRow, StreamingToolCall, ThemePicker, ThinkingLevel, ThinkingPicker,
        TreeLabelEditor, TreeRow, TreeTextRun, TrustPicker, UiInteractionRequest, overlay_lines,
        scoped_model_key,
    };

    /// The list positions every picker case covers.
    const SELECTIONS: [(&str, usize); 3] = [("first", 0), ("middle", 1), ("last", 2)];

    const WIDTHS: [usize; 3] = [40, 80, 120];

    fn frame_width(width: usize) -> u16 {
        u16::try_from(width).expect("test widths fit a frame width")
    }

    fn test_app() -> App {
        init_test_theme();
        App::new("test-provider", None, "test-model", String::new(), None)
    }

    fn app_with(build: impl FnOnce(&mut App)) -> App {
        let mut app = test_app();
        build(&mut app);
        app
    }

    fn trust_picker_state(plugins: &[(&str, &str)], trusted: &[(&str, &str)]) -> TrustPicker {
        let plugins = plugins
            .iter()
            .map(|(name, hash)| ((*name).to_owned(), (*hash).to_owned()))
            .collect();
        let trusted = trusted
            .iter()
            .map(|(name, hash)| ((*name).to_owned(), (*hash).to_owned()))
            .collect();
        TrustPicker::new(PathBuf::from("/work/vanora"), plugins, &trusted)
    }

    fn model_item(value: &str, description: &str) -> PromptAutocompleteItem {
        PromptAutocompleteItem {
            value: value.to_owned(),
            label: value.to_owned(),
            description: description.to_owned(),
            is_directory: false,
        }
    }

    fn thinking_picker() -> ThinkingPicker {
        ThinkingPicker {
            items: ["low", "medium", "high"]
                .into_iter()
                .map(|level| model_item(level, ""))
                .collect(),
            selected: 0,
        }
    }

    fn session_items(count: usize) -> Vec<SessionPickerItem> {
        (0..count)
            .map(|index| SessionPickerItem {
                id: SessionId::new(),
                name: format!("session {index}"),
                display_name: None,
                entries: index + 3,
                cwd: None,
                last_message_at_ms: None,
                path: None,
                parent_session: None,
            })
            .collect()
    }

    fn session_picker_state(
        items: Vec<SessionPickerItem>,
        selected: usize,
        rename: Option<SessionRenameEditor>,
    ) -> SessionPicker {
        let mut picker = SessionPicker::new(items, None, None);
        picker.selected = selected;
        if let Some(rename) = rename {
            picker.mode = SessionPickerMode::Rename(rename);
        }
        picker
    }

    /// One tree row for the overlay fixtures: the given indentation and the entry text painted
    /// in `foreground`.
    fn tree_item(prefix: &str, text: &str, foreground: Option<&'static str>) -> BranchPickerItem {
        BranchPickerItem {
            entry_id: Some(EntryId::new()),
            row: BranchPickerRow::Tree(TreeRow {
                prefix: prefix.to_owned(),
                fold_marker: "",
                foldable: false,
                on_active_path: false,
                label: None,
                label_timestamp: None,
                content: vec![TreeTextRun {
                    text: text.to_owned(),
                    foreground,
                }],
            }),
        }
    }

    fn tree_items(count: usize) -> Vec<BranchPickerItem> {
        (0..count)
            .map(|index| tree_item("", &format!("turn {index}"), None))
            .collect()
    }

    fn fork_items(count: usize) -> Vec<BranchPickerItem> {
        (0..count)
            .map(|index| BranchPickerItem {
                entry_id: Some(EntryId::new()),
                row: BranchPickerRow::Fork(format!("turn {index}")),
            })
            .collect()
    }

    fn session_tree(
        filter: SessionTreeFilter,
        search_query: &str,
        show_label_timestamps: bool,
    ) -> SessionTreeState {
        SessionTreeState {
            nodes: HashMap::new(),
            roots: Vec::new(),
            active_path: HashSet::new(),
            folded: HashSet::new(),
            leaf: None,
            filter,
            search_query: LineEditor::at_end(search_query),
            show_label_timestamps,
        }
    }

    fn scoped_items(count: usize) -> Vec<ScopedModelsEditorItem> {
        (0..count)
            .map(|index| {
                let provider = "test-provider".to_owned();
                let model_id = format!("model-{index}");
                ScopedModelsEditorItem {
                    key: scoped_model_key(&provider, &model_id),
                    provider,
                    model_id,
                    name: format!("Model {index}"),
                    current: index == 0,
                }
            })
            .collect()
    }

    fn model_items(count: usize) -> Vec<PromptAutocompleteItem> {
        (0..count)
            .map(|index| {
                model_item(
                    &format!("test-provider/model-{index}"),
                    &format!("Model {index}"),
                )
            })
            .collect()
    }

    fn scoped_models(values: &[&str]) -> Vec<ScopedModel> {
        values
            .iter()
            .map(|value| {
                let (provider, model_id) = value
                    .split_once('/')
                    .expect("a scoped test value has a provider and model id");
                ScopedModel {
                    provider: provider.to_owned(),
                    model_id: model_id.to_owned(),
                    thinking_level: None,
                }
            })
            .collect()
    }

    /// A call the model has finished writing.
    fn streaming_call(id: &str, name: &str, arguments: &str) -> StreamingToolCall {
        StreamingToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
            complete: true,
        }
    }

    /// A call the model is still writing.
    fn partial_call(id: &str, name: &str, arguments: &str) -> StreamingToolCall {
        StreamingToolCall {
            complete: false,
            ..streaming_call(id, name, arguments)
        }
    }

    /// Every overlay state the oracle covers, one app per state.
    fn overlay_cases() -> Vec<(String, App)> {
        let mut cases: Vec<(String, App)> = Vec::new();
        let mut push = |label: String, app: App| cases.push((label, app));

        let streamed = |expanded: bool| {
            app_with(|app| {
                app.show_streaming_tool_details = expanded;
                app.streaming_tool_calls.insert(
                    0,
                    streaming_call("call-1", "write_file", "{\n  \"path\": \"src/main.rs\"\n}"),
                );
                app.streaming_tool_calls.insert(
                    1,
                    streaming_call(
                        "call-2",
                        "bash",
                        "{\n  \"command\": \"cargo test --locked\"\n}",
                    ),
                );
            })
        };
        push("streamed tool call collapsed".to_owned(), streamed(false));
        push("streamed tool call expanded".to_owned(), streamed(true));
        push(
            "tool call being written".to_owned(),
            app_with(|app| {
                app.streaming_tool_calls.insert(
                    0,
                    partial_call("call-1", "write_file", "{\"path\":\"src/main.rs\",\"con"),
                );
            }),
        );

        for (label, selected) in SELECTIONS {
            push(
                format!("thinking picker selected {label}"),
                app_with(|app| {
                    app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Medium);
                    app.thinking_picker = Some(ThinkingPicker {
                        selected,
                        ..thinking_picker()
                    });
                }),
            );
        }
        push(
            "thinking picker with no items".to_owned(),
            app_with(|app| {
                app.thinking_picker = Some(ThinkingPicker {
                    items: Vec::new(),
                    selected: 0,
                })
            }),
        );

        for (label, selected) in SELECTIONS {
            push(
                format!("theme picker selected {label}"),
                app_with(|app| {
                    app.theme_picker = Some(ThemePicker::new(
                        vec!["dark".to_owned(), "light".to_owned(), "custom".to_owned()],
                        selected,
                    ));
                }),
            );
        }
        push(
            "theme picker with no items".to_owned(),
            app_with(|app| app.theme_picker = Some(ThemePicker::new(Vec::new(), 0))),
        );

        for (label, selected) in SELECTIONS {
            push(
                format!("session picker selected {label}"),
                app_with(|app| {
                    app.session_picker =
                        Some(session_picker_state(session_items(3), selected, None));
                }),
            );
        }
        push(
            "session picker scrolled".to_owned(),
            app_with(|app| {
                app.session_picker = Some(session_picker_state(session_items(11), 10, None));
            }),
        );
        push(
            "session picker with no items".to_owned(),
            app_with(|app| {
                app.session_picker = Some(session_picker_state(Vec::new(), 0, None));
            }),
        );
        push(
            "session picker filtered and scoped".to_owned(),
            app_with(|app| {
                let mut items = session_items(12);
                for (index, item) in items.iter_mut().enumerate() {
                    item.cwd = Some(PathBuf::from(if index == 0 {
                        "/work/other"
                    } else {
                        "/work/project"
                    }));
                }
                let mut picker = session_picker_state(items, 10, None);
                picker.query = LineEditor::at_end("session");
                picker.refilter();
                picker.scope = SessionScope::Current;
                picker.refilter();
                picker.current_dir = Some(PathBuf::from("/work/project"));
                picker.refilter();
                app.session_picker = Some(picker);
            }),
        );
        push(
            "session picker rename editor".to_owned(),
            app_with(|app| {
                app.session_picker = Some(session_picker_state(
                    session_items(3),
                    1,
                    Some(SessionRenameEditor {
                        session_id: SessionId::new(),
                        name: LineEditor::at("release notes", 7),
                    }),
                ));
            }),
        );
        push(
            "session picker with paths and folders".to_owned(),
            app_with(|app| {
                let mut items = session_items(3);
                for item in &mut items {
                    item.cwd = Some(PathBuf::from("/work/project"));
                    item.path = Some(PathBuf::from("/work/.vanora/sessions/session.jsonl"));
                }
                let mut picker = session_picker_state(items, 1, None);
                picker.show_path = true;
                app.session_picker = Some(picker);
            }),
        );
        push(
            "session picker with no named sessions".to_owned(),
            app_with(|app| {
                let mut picker = session_picker_state(session_items(2), 0, None);
                picker.named_only = true;
                picker.refilter();
                app.session_picker = Some(picker);
            }),
        );
        push(
            "session picker with no sessions in the folder".to_owned(),
            app_with(|app| {
                let mut items = session_items(2);
                for item in &mut items {
                    item.cwd = Some(PathBuf::from("/work/other"));
                }
                let mut picker = session_picker_state(items, 0, None);
                picker.scope = SessionScope::Current;
                picker.refilter();
                picker.current_dir = Some(PathBuf::from("/work/project"));
                picker.refilter();
                app.session_picker = Some(picker);
            }),
        );
        push(
            "session picker with the open session".to_owned(),
            app_with(|app| {
                let mut items = session_items(2);
                items[1].display_name = Some("session 1".to_owned());
                let current = items[0].id;
                let mut picker = session_picker_state(items, 1, None);
                picker.current_session = Some(current);
                app.session_picker = Some(picker);
            }),
        );
        push(
            "session picker confirming a delete".to_owned(),
            app_with(|app| {
                let items = session_items(2);
                let deleted = items[1].id;
                let mut picker = session_picker_state(items, 1, None);
                picker.mode = SessionPickerMode::ConfirmDelete(deleted);
                app.session_picker = Some(picker);
            }),
        );

        for (label, selected) in SELECTIONS {
            push(
                format!("tree picker selected {label}"),
                app_with(|app| {
                    app.branch_picker = Some(BranchPicker {
                        last_selected: None,
                        session_id: SessionId::new(),
                        kind: BranchPickerKind::Tree,
                        items: tree_items(3),
                        selected,
                        tree: Some(session_tree(SessionTreeFilter::Default, "", false)),
                    });
                }),
            );
        }
        push(
            "tree picker filtered with no items".to_owned(),
            app_with(|app| {
                app.branch_picker = Some(BranchPicker {
                    last_selected: None,
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Tree,
                    items: Vec::new(),
                    selected: 0,
                    tree: Some(session_tree(SessionTreeFilter::UserOnly, "fix", true)),
                });
            }),
        );
        push(
            "tree picker scrolled".to_owned(),
            app_with(|app| {
                app.branch_picker = Some(BranchPicker {
                    last_selected: None,
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Tree,
                    items: tree_items(13),
                    selected: 12,
                    tree: Some(session_tree(SessionTreeFilter::All, "", false)),
                });
            }),
        );
        push(
            "tree picker label editor".to_owned(),
            app_with(|app| {
                app.branch_picker = Some(BranchPicker {
                    last_selected: None,
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Tree,
                    items: tree_items(3),
                    selected: 2,
                    tree: Some(session_tree(SessionTreeFilter::LabeledOnly, "", false)),
                });
                app.tree_label_edit = Some(TreeLabelEditor {
                    target: EntryId::new(),
                    text: "checkpoint".to_owned(),
                    cursor: 4,
                });
            }),
        );
        push(
            "fork picker".to_owned(),
            app_with(|app| {
                app.branch_picker = Some(BranchPicker {
                    last_selected: None,
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Fork,
                    items: fork_items(3),
                    selected: 1,
                    tree: None,
                });
            }),
        );

        for (label, selected) in [("first", 0usize), ("middle", 3), ("last", 6)] {
            push(
                format!("settings picker selected {label}"),
                app_with(|app| {
                    app.settings_picker = Some(SettingsPicker {
                        items: vec![
                            SettingsRow::Model,
                            SettingsRow::ThinkingLevel,
                            SettingsRow::Theme,
                            SettingsRow::AutoCompaction,
                            SettingsRow::AutoRetry,
                            SettingsRow::SteeringMode,
                            SettingsRow::FollowUpMode,
                        ],
                        selected,
                    });
                }),
            );
        }
        push(
            "settings picker with no items".to_owned(),
            app_with(|app| {
                app.settings_picker = Some(SettingsPicker {
                    items: Vec::new(),
                    selected: 0,
                })
            }),
        );
        push(
            "settings picker hidden behind the theme picker".to_owned(),
            app_with(|app| {
                app.settings_picker = Some(SettingsPicker {
                    items: vec![SettingsRow::Model, SettingsRow::Theme],
                    selected: 1,
                });
                app.theme_picker = Some(ThemePicker::new(
                    vec!["dark".to_owned(), "light".to_owned()],
                    0,
                ));
            }),
        );

        for (label, selected) in SELECTIONS {
            push(
                format!("model picker selected {label}"),
                app_with(|app| {
                    app.current_model_value = Some("test-provider/model-1".to_owned());
                    app.model_picker = Some(app.model_picker_with(
                        model_items(3),
                        LineEditor::default(),
                        selected,
                    ));
                }),
            );
        }
        push(
            "model picker with no matches".to_owned(),
            app_with(|app| {
                app.model_picker =
                    Some(app.model_picker_with(model_items(3), LineEditor::at_end("zzzz"), 0));
            }),
        );
        push(
            "model picker scrolled".to_owned(),
            app_with(|app| {
                app.model_picker =
                    Some(app.model_picker_with(model_items(11), LineEditor::default(), 10));
            }),
        );
        push(
            "model picker without descriptions".to_owned(),
            app_with(|app| {
                app.model_picker = Some(app.model_picker_with(
                    vec![model_item("test-provider/model-0", "")],
                    LineEditor::default(),
                    0,
                ));
            }),
        );
        push(
            "model picker scoped".to_owned(),
            app_with(|app| {
                app.scoped_models =
                    scoped_models(&["test-provider/model-0", "test-provider/model-2"]);
                app.model_picker_scope = ModelScope::Scoped;
                app.model_picker =
                    Some(app.model_picker_with(model_items(4), LineEditor::default(), 1));
            }),
        );
        push(
            "model picker all beside a scope".to_owned(),
            app_with(|app| {
                app.scoped_models = scoped_models(&["test-provider/model-1"]);
                app.model_picker =
                    Some(app.model_picker_with(model_items(4), LineEditor::at_end("model"), 2));
            }),
        );
        push(
            "model picker with a long filter".to_owned(),
            app_with(|app| {
                app.model_picker = Some(app.model_picker_with(
                    model_items(3),
                    LineEditor::at_end("x".repeat(100)),
                    0,
                ));
            }),
        );

        for (label, selected) in SELECTIONS {
            push(
                format!("scoped models editor selected {label}"),
                app_with(|app| {
                    let items = scoped_items(3);
                    let enabled = items
                        .iter()
                        .filter(|item| item.key.ends_with("model-1"))
                        .map(|item| item.key.clone())
                        .collect();
                    app.scoped_models_editor = Some(ScopedModelsEditor {
                        items,
                        selected,
                        enabled_ids: Some(enabled),
                        dirty: false,
                    });
                }),
            );
        }
        push(
            "scoped models editor with no items".to_owned(),
            app_with(|app| {
                app.scoped_models_editor = Some(ScopedModelsEditor {
                    items: Vec::new(),
                    selected: 0,
                    enabled_ids: None,
                    dirty: false,
                });
            }),
        );
        push(
            "scoped models editor scrolled".to_owned(),
            app_with(|app| {
                app.scoped_models_editor = Some(ScopedModelsEditor {
                    items: scoped_items(11),
                    selected: 10,
                    enabled_ids: None,
                    dirty: true,
                });
            }),
        );

        push(
            "question interaction".to_owned(),
            app_with(|app| {
                app.state = RunState::AwaitingInteraction;
                app.interaction_choice = 1;
                app.interaction_input = "a custom answer\nwith a second line".to_owned();
                app.pending_interactions
                    .push_back(UiInteractionRequest::Remote {
                        deferred: false,
                        id: 1,
                        kind: InteractionKind::Question {
                            question: "Which file should I edit?\nIt has two candidates."
                                .to_owned(),
                            choices: vec!["src/main.rs".to_owned(), "src/lib.rs".to_owned()],
                            questions: Vec::new(),
                            target: None,
                        },
                    });
            }),
        );
        push(
            "question interaction without choices".to_owned(),
            app_with(|app| {
                app.state = RunState::AwaitingInteraction;
                app.pending_interactions
                    .push_back(UiInteractionRequest::Remote {
                        deferred: false,
                        id: 2,
                        kind: InteractionKind::Question {
                            question: "What next?".to_owned(),
                            choices: Vec::new(),
                            questions: Vec::new(),
                            target: None,
                        },
                    });
            }),
        );
        push(
            "permission interaction".to_owned(),
            app_with(|app| {
                app.state = RunState::AwaitingInteraction;
                app.interaction_choice = 2;
                app.pending_interactions
                    .push_back(UiInteractionRequest::Remote {
                        deferred: false,
                        id: 3,
                        kind: InteractionKind::Permission {
                            reason: None,
                            prefix_rule: None,
                            tool_name: "write_file".to_owned(),
                            input: serde_json::json!({
                                "path": "src/main.rs",
                                "content": "fn main() {}\n"
                            }),
                            requested_by: None,
                            owner_only: false,
                        },
                    });
            }),
        );

        push(
            "login panel".to_owned(),
            app_with(login::open_test_auth_type_panel),
        );

        push(
            "every block at once".to_owned(),
            app_with(|app| {
                app.show_streaming_tool_details = true;
                app.streaming_tool_calls.insert(
                    0,
                    streaming_call("call-1", "write_file", "{ \"path\": \"a\" }"),
                );
                app.state = RunState::AwaitingInteraction;
                app.pending_interactions
                    .push_back(UiInteractionRequest::Remote {
                        deferred: false,
                        id: 4,
                        kind: InteractionKind::Question {
                            question: "Continue?".to_owned(),
                            choices: vec!["yes".to_owned(), "no".to_owned()],
                            questions: Vec::new(),
                            target: None,
                        },
                    });
                app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
                app.thinking_picker = Some(thinking_picker());
                app.theme_picker = Some(ThemePicker::new(
                    vec!["dark".to_owned(), "light".to_owned(), "custom".to_owned()],
                    2,
                ));
                app.session_picker = Some(session_picker_state(
                    session_items(12),
                    11,
                    Some(SessionRenameEditor {
                        session_id: SessionId::new(),
                        name: LineEditor::at("renamed", 3),
                    }),
                ));
                app.branch_picker = Some(BranchPicker {
                    last_selected: None,
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Tree,
                    items: tree_items(12),
                    selected: 11,
                    tree: Some(session_tree(SessionTreeFilter::NoTools, "refactor", true)),
                });
                app.tree_label_edit = Some(TreeLabelEditor {
                    target: EntryId::new(),
                    text: "label".to_owned(),
                    cursor: 5,
                });
                app.settings_picker = Some(SettingsPicker {
                    items: vec![SettingsRow::Model, SettingsRow::Theme],
                    selected: 0,
                });
                app.current_model_value = Some("test-provider/model-1".to_owned());
                app.model_picker =
                    Some(app.model_picker_with(model_items(4), LineEditor::at_end("model"), 3));
                app.scoped_models_editor = Some(ScopedModelsEditor {
                    items: scoped_items(12),
                    selected: 11,
                    enabled_ids: Some(Vec::new()),
                    dirty: false,
                });
                login::open_test_auth_type_panel(app);
            }),
        );
        push(
            "settings picker beside the other blocks".to_owned(),
            app_with(|app| {
                app.streaming_tool_calls
                    .insert(0, streaming_call("call-1", "bash", "{}"));
                app.state = RunState::AwaitingInteraction;
                app.pending_interactions
                    .push_back(UiInteractionRequest::Remote {
                        deferred: false,
                        id: 5,
                        kind: InteractionKind::Permission {
                            reason: None,
                            prefix_rule: None,
                            tool_name: "bash".to_owned(),
                            input: serde_json::json!({ "command": "cargo test" }),
                            requested_by: None,
                            owner_only: false,
                        },
                    });
                app.settings_picker = Some(SettingsPicker {
                    items: vec![
                        SettingsRow::Theme,
                        SettingsRow::AutoRetry,
                        SettingsRow::FollowUpMode,
                    ],
                    selected: 2,
                });
                app.session_picker = Some(session_picker_state(session_items(2), 0, None));
                login::open_test_auth_type_panel(app);
            }),
        );

        cases
    }

    #[test]
    fn a_tool_call_shows_its_card_only_once_the_model_has_written_all_of_it() {
        init_test_theme();
        let mut app = app_with(|app| {
            app.streaming_tool_calls.insert(
                0,
                partial_call("call-1", "bash", "{\"command\":\"cargo test --wor"),
            );
        });
        for expanded in [false, true] {
            app.show_streaming_tool_details = expanded;
            let rows = rows_text(&transcript_document(&app, 80));
            assert_eq!(
                rows,
                ["", "◌ bash · writing the call… 28B", ""],
                "a call still being written is one row, expanded or not"
            );
        }
        app.show_streaming_tool_details = false;

        // The provider closes the call with its whole arguments, and the card takes the row's
        // place.
        app.handle_agent_event(vanora_core::AgentEvent::AssistantStream {
            event: vanora_core::AssistantStreamEvent::ToolCallEnd {
                content_index: 0,
                id: "call-1".to_owned(),
                name: "bash".to_owned(),
                arguments: serde_json::json!({"command": "cargo test --workspace"}),
                arguments_error: None,
            },
        });
        let collapsed = rows_text(&transcript_document(&app, 80));
        assert!(
            collapsed
                .iter()
                .any(|row| row.contains("$ cargo test --workspace")),
            "the whole call paints the bash card: {collapsed:?}"
        );
        assert!(
            collapsed
                .iter()
                .all(|row| !row.contains("writing the call")),
            "{collapsed:?}"
        );
        assert!(
            collapsed
                .iter()
                .all(|row| !row.contains("[preparing tool]")),
            "no preparing placeholder remains: {collapsed:?}"
        );

        app.show_streaming_tool_details = true;
        let expanded = rows_text(&transcript_document(&app, 80));
        assert!(
            expanded.iter().any(|row| row.contains("Tool details")),
            "the expanded card opens its details: {expanded:?}"
        );
    }

    fn rows_text(rows: &[Line<'static>]) -> Vec<String> {
        rows.iter().map(row_text).collect()
    }

    #[test]
    fn the_document_rows_are_reused_until_their_inputs_change() {
        init_test_theme();
        let mut app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
            app.show_streaming_tool_details = true;
            app.streaming_tool_calls
                .insert(0, streaming_call("call", "bash", "{}"));
        });

        let first = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
        let second = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
        assert_eq!(first, second, "the same picker state paints the same dock");
        let wider = rows_text(&transcript_dock(&app, 120, 120, usize::MAX).0);
        assert_ne!(first, wider, "a width change changes the wrapped dock rows");

        let first = rows_text(&transcript_document(&app, 80));
        let second = rows_text(&transcript_document(&app, 80));
        assert_eq!(first, second, "the same state paints the same document");

        app.streaming_tool_calls
            .get_mut(&0)
            .expect("the streamed call")
            .arguments
            .push_str("\"command\":\"make\"");
        let changed = rows_text(&transcript_document(&app, 80));
        assert_ne!(first, changed, "a tool-call delta rebuilds the document");

        let before = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
        app.model_picker.as_mut().expect("the picker").selected = 1;
        let after = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
        assert_ne!(before, after, "a selection change repaints the dock");
    }

    #[test]
    fn the_login_panel_rows_follow_the_login_selection() {
        let mut app = app_with(crate::login::open_test_auth_type_panel);
        let first = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
        let second = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
        assert_eq!(first, second, "the same login state paints the same dock");

        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        assert!(crate::login::handle_key(
            &mut app,
            down,
            &PickerMouseHits::default()
        ));
        let changed = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
        assert_ne!(first, changed, "a login selection change repaints the dock");
    }

    #[test]
    fn the_login_panel_is_framed_by_rules_around_a_plain_title() {
        init_test_theme();
        let width = 80u16;
        let border = "─".repeat(usize::from(width));
        let app = app_with(crate::login::open_test_auth_type_panel);
        let (rows, hits) = transcript_dock(&app, width, usize::from(width), usize::MAX);
        let panel = picker_panel_rows(&rows, &hits, Some(PickerMouseTarget::Login), &border);
        let unframed = crate::login::render_panel(&app, usize::from(width), usize::MAX)
            .expect("the fixture opens a login panel");
        assert_eq!(
            rows.len(),
            unframed.lines.len() + 1,
            "the frame adds two borders and the dock drops the leading separator"
        );
        assert_eq!(
            row_text(&rows[panel.start]),
            format!("╭{}╮", "─".repeat(78)),
            "the panel opens with a rounded top border"
        );
        assert_eq!(
            row_text(&rows[panel.end - 1]),
            format!("╰{}╯", "─".repeat(78)),
            "the panel closes with a rounded bottom border"
        );
        assert!(
            rows[panel.start + 1..panel.end - 1]
                .iter()
                .all(|row| row_text(row).starts_with("│ ") && row_text(row).ends_with(" │")),
            "every panel row sits between the rails"
        );
        let title_row = row_text(&rows[panel.start + 1]);
        assert_eq!(
            title_row.trim_end_matches(['│', ' ']),
            "│ Login",
            "the plain title follows the top border"
        );
        assert!(
            !title_row.contains("──"),
            "the title carries no rule of its own: {title_row:?}"
        );

        let closed = test_app();
        assert!(
            transcript_dock(&closed, width, usize::from(width), usize::MAX)
                .0
                .is_empty(),
            "a closed login panel paints no frame"
        );
    }

    #[test]
    fn a_current_model_change_changes_the_dock_rows() {
        let mut app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
            app.current_model_value = Some("test-provider/model-0".to_owned());
        });
        let before = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);

        app.current_model_value = Some("test-provider/model-1".to_owned());
        let after = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
        assert_ne!(before, after, "the check mark follows the current model");
    }

    #[test]
    fn overlay_lines_drops_the_separator_blank_row() {
        let app = app_with(|app| {
            app.thinking_picker = Some(ThinkingPicker {
                items: ["low", "medium", "high"]
                    .into_iter()
                    .map(|level| model_item(level, ""))
                    .collect(),
                selected: 1,
            });
        });

        let overlay = transcript_overlay(&app, 80);
        assert_eq!(
            text::line_width(&overlay[0]),
            0,
            "the overlay opens with the separator blank row"
        );

        let rows = overlay_lines(&overlay, 80);
        assert_eq!(rows.len(), overlay.len() - 1);
        assert_eq!(
            row_text(&rows[0]),
            format!("╭{}╮", "─".repeat(78)),
            "the top border starts the wrapped rows"
        );
        assert_eq!(
            row_text(&rows[1]).trim_end_matches(['│', ' ']),
            "│ Thinking level",
            "the plain title follows the top border"
        );
    }

    #[test]
    fn every_overlay_state_frames_its_panels_inside_the_width() {
        let cases = overlay_cases();
        assert_eq!(cases.len(), 55, "every overlay state stays covered");
        for (label, app) in cases {
            for width in WIDTHS {
                let rows = overlay_lines(&transcript_overlay(&app, frame_width(width)), width);
                let mut inside = false;
                for row in &rows {
                    let text = row_text(row);
                    assert!(
                        text::line_width(row) <= width,
                        "{label} · width {width}: {text:?} overflows"
                    );
                    if text.starts_with('╭') && text.ends_with('╮') {
                        assert!(!inside, "{label}: a panel opens inside another");
                        inside = true;
                    } else if text.starts_with('╰') && text.ends_with('╯') {
                        assert!(inside, "{label}: a panel closes that never opened");
                        inside = false;
                    } else if inside {
                        assert!(
                            text.starts_with("│ ") && text.ends_with(" │"),
                            "{label} · width {width}: {text:?} sits between the rails"
                        );
                        assert_eq!(text::line_width(row), width, "{label}: {text:?}");
                    }
                }
                assert!(!inside, "{label}: every panel closes");
            }
        }
    }

    #[test]
    fn overlay_lines_of_an_empty_overlay_has_no_rows() {
        assert!(overlay_lines(&[], 80).is_empty());
    }

    /// The rows one picker panel covers in the wrapped dock, its top border through its bottom
    /// border.
    fn picker_panel_rows(
        rows: &[Line<'static>],
        hits: &DockPickerRows,
        target: Option<PickerMouseTarget>,
        border: &str,
    ) -> Range<usize> {
        match target {
            Some(target) => hits
                .panels
                .iter()
                .find(|(_, panel_target)| *panel_target == target)
                .map(|(range, _)| range.clone())
                .unwrap_or_else(|| panic!("{target:?} paints no panel")),
            None => {
                let _ = border;
                let first = rows
                    .iter()
                    .position(|row| row_text(row).starts_with('╭'))
                    .expect("the picker paints a top border");
                let last = rows
                    .iter()
                    .rposition(|row| row_text(row).starts_with('╰'))
                    .expect("the picker paints a bottom border");
                first..last + 1
            }
        }
    }

    #[test]
    fn every_picker_paints_a_border_above_and_below_a_plain_title() {
        init_test_theme();
        let width = 80u16;
        let border = String::new();
        let cases = [
            (
                "thinking",
                Some(PickerMouseTarget::Thinking),
                app_with(|app| app.thinking_picker = Some(thinking_picker())),
                "Thinking level",
            ),
            (
                "theme",
                Some(PickerMouseTarget::Theme),
                app_with(|app| {
                    app.theme_picker = Some(ThemePicker::new(
                        vec!["dark".to_owned(), "light".to_owned()],
                        0,
                    ));
                }),
                "Theme",
            ),
            (
                "permissions",
                Some(PickerMouseTarget::Permissions),
                app_with(|app| {
                    app.permission_preset_picker = Some(PermissionPresetPicker {
                        selected: 0,
                        setting_tx: None,
                    });
                }),
                "Permissions",
            ),
            (
                "session",
                Some(PickerMouseTarget::Session),
                app_with(|app| {
                    app.session_picker = Some(session_picker_state(session_items(3), 0, None));
                }),
                "Resume Session (All)",
            ),
            (
                "tree",
                Some(PickerMouseTarget::Tree),
                app_with(|app| {
                    app.branch_picker = Some(BranchPicker {
                        last_selected: None,
                        session_id: SessionId::new(),
                        kind: BranchPickerKind::Tree,
                        items: tree_items(3),
                        selected: 0,
                        tree: Some(session_tree(SessionTreeFilter::Default, "", false)),
                    });
                }),
                "Session Tree",
            ),
            (
                "fork",
                Some(PickerMouseTarget::Fork),
                app_with(|app| {
                    app.branch_picker = Some(BranchPicker {
                        last_selected: None,
                        session_id: SessionId::new(),
                        kind: BranchPickerKind::Fork,
                        items: fork_items(3),
                        selected: 0,
                        tree: None,
                    });
                }),
                "Fork from Message",
            ),
            (
                "settings",
                Some(PickerMouseTarget::Settings),
                app_with(|app| {
                    app.settings_picker = Some(SettingsPicker {
                        items: vec![SettingsRow::Theme, SettingsRow::AutoRetry],
                        selected: 0,
                    });
                }),
                "Settings",
            ),
            (
                "trust",
                Some(PickerMouseTarget::Trust),
                app_with(|app| {
                    app.trust_picker = Some(trust_picker_state(&[("alpha", "hash")], &[]));
                }),
                "Project trust",
            ),
            (
                "model",
                Some(PickerMouseTarget::Model),
                app_with(|app| {
                    app.model_picker =
                        Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
                }),
                "Select model",
            ),
            (
                "scoped models",
                Some(PickerMouseTarget::ScopedModels),
                app_with(|app| {
                    app.scoped_models_editor = Some(ScopedModelsEditor {
                        items: scoped_items(3),
                        selected: 0,
                        enabled_ids: None,
                        dirty: false,
                    });
                }),
                "Model Configuration",
            ),
            (
                "model thinking",
                Some(PickerMouseTarget::ModelThinking),
                app_with(|app| {
                    app.model_thinking_picker = Some(ModelThinkingPicker {
                        settings_path: PathBuf::from("/work/vanora/settings.json"),
                        models: model_items(2),
                        overrides: BTreeMap::new(),
                        stage: ModelThinkingStage::Models,
                        selected: 0,
                    });
                }),
                "Default thinking level per model",
            ),
        ];

        for (label, target, app, title) in cases {
            let (rows, hits) = transcript_dock(&app, width, usize::from(width), usize::MAX);
            let panel = picker_panel_rows(&rows, &hits, target, &border);
            assert_eq!(
                row_text(&rows[panel.start]),
                format!("╭{}╮", "─".repeat(usize::from(width) - 2)),
                "{label}: the panel opens with a rounded top border"
            );
            assert_eq!(
                row_text(&rows[panel.end - 1]),
                format!("╰{}╯", "─".repeat(usize::from(width) - 2)),
                "{label}: the panel closes with a rounded bottom border"
            );
            let inner_rule = format!("│ {} │", "─".repeat(usize::from(width) - 4));
            assert_eq!(
                rows[panel.clone()]
                    .iter()
                    .filter(|row| row_text(row) == inner_rule)
                    .count(),
                usize::from(label == "tree"),
                "{label}: only the tree draws a rule inside its frame, under its search"
            );
            let title_row = row_text(&rows[panel.start + 1]);
            assert!(
                title_row.contains(title),
                "{label}: the plain title follows the top border: {title_row:?}"
            );
            assert!(
                !title_row.contains("──"),
                "{label}: the title carries no rule of its own: {title_row:?}"
            );
        }
    }

    #[test]
    fn select_rows_use_pis_two_column_item_format() {
        init_test_theme();
        assert_eq!(
            row_text(&select_row("dark", "Dark theme", true, 80)),
            format!("→ dark{}Dark theme{}", " ".repeat(30), " ".repeat(34)),
            "the selected row is marked, starts the description column and is padded"
        );
        assert_eq!(
            row_text(&select_row("dark", "Dark theme", false, 80)),
            format!("  dark{}Dark theme", " ".repeat(30)),
            "an unselected row keeps the same label column"
        );
        assert_eq!(
            row_text(&select_row("dark", "Dark theme", false, 40)),
            format!("  dark{}", " ".repeat(28)),
            "a 40-column terminal leaves out the description column"
        );
        let selected = select_row("dark", "Dark theme", true, 40);
        assert_eq!(
            text::line_width(&selected),
            40,
            "the selected row is padded to the full width"
        );
        assert_eq!(
            row_text(&select_row(
                "a-long-label-that-overflows-the-column",
                "detail",
                false,
                20,
            )),
            "  a-long-label-that-",
            "a narrow terminal clips the label column and drops the description"
        );
        let narrow = select_row("dark", "Dark theme", true, 10);
        assert_eq!(text::line_width(&narrow), 10);
        assert_eq!(row_text(&narrow), "→ dark    ");
    }

    /// The theme picker over the settings the initialized theme manager reports, with `selected`
    /// on the row that lists `setting`. Row 0 is the leading blank row and row 1 the title, so the
    /// first item lands on row 2.
    fn theme_picker_rows(selected: usize, width: u16) -> Vec<Line<'static>> {
        let app = app_with(|app| {
            app.theme_picker = Some(ThemePicker::new(theme::available_settings(), selected));
        });
        theme_picker(&app, width)
    }

    /// A selected row's text with the `selectedBg` padding it carries out to `width` columns.
    fn selected_row_text(content: String, width: usize) -> String {
        format!(
            "{content}{}",
            " ".repeat(width.saturating_sub(display_width(&content)))
        )
    }

    #[test]
    fn theme_picker_prefixes_the_current_theme_with_a_check_on_its_label() {
        init_test_theme();
        let rows = theme_picker_rows(2, 120);
        assert_eq!(
            row_text(&rows[4]),
            selected_row_text(format!("→ ✓ dark{}(current)", " ".repeat(28)), 120),
            "the current theme keeps the select cursor and carries the check prefix"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row_text(row).contains('✓'))
                .count(),
            1,
            "only the current theme is checked"
        );
        assert_eq!(
            row_text(&rows[5]),
            format!("    light{}Light appearance", " ".repeat(27)),
            "an unselected theme leaves the check column blank"
        );
    }

    #[test]
    fn theme_picker_lists_the_automatic_entry_for_the_light_dark_setting() {
        init_test_theme();
        assert_eq!(theme::setting_label("light/dark"), "automatic");
        assert!(
            theme::available_settings()
                .iter()
                .any(|setting| setting == "light/dark"),
            "the picker's automatic row carries the persisted light/dark setting"
        );

        let rows = theme_picker_rows(1, 120);
        assert_eq!(
            row_text(&rows[3]),
            selected_row_text(
                format!(
                    "→   automatic{}Use separate themes for light and dark terminal appearance",
                    " ".repeat(23)
                ),
                120
            ),
            "the automatic entry follows the system theme and takes the select cursor"
        );
        assert!(
            rows.iter().all(|row| !row_text(row).contains("light/dark")),
            "the automatic entry is named automatic instead of after its setting value"
        );
    }

    #[test]
    fn theme_picker_describes_the_system_theme_with_the_terminal_colors_text() {
        init_test_theme();
        let rows = theme_picker_rows(2, 120);
        assert_eq!(
            row_text(&rows[2]),
            format!(
                "    system{}Theme created from your terminal's colors",
                " ".repeat(26)
            ),
            "the system theme uses pi's description of a terminal-colored theme"
        );
    }

    #[test]
    fn theme_picker_describes_the_other_themes_by_their_appearance() {
        init_test_theme();
        let rows = theme_picker_rows(2, 120);
        assert_eq!(
            row_text(&rows[5]),
            format!("    light{}Light appearance", " ".repeat(27)),
            "a named theme is described by the appearance its file declares"
        );
    }

    #[test]
    fn theme_picker_clips_its_rows_to_the_terminal_width() {
        init_test_theme();
        let rows = theme_picker_rows(2, 20);
        assert_eq!(
            row_text(&rows[2]),
            "    system          ",
            "a 20-column terminal keeps only the label column"
        );
        assert_eq!(
            row_text(&rows[4]),
            format!("→ ✓ dark{}", " ".repeat(12)),
            "the current row clips its check label to the label column"
        );
        for row in &rows {
            assert!(
                text::line_width(row) <= 20,
                "a narrow terminal clips every theme picker row: {:?}",
                row_text(row)
            );
        }

        let rows = theme_picker_rows(2, 10);
        assert_eq!(row_text(&rows[2]), "    system");
        assert_eq!(row_text(&rows[4]), "→ ✓ dark  ");
    }

    #[test]
    fn settings_rows_show_true_and_false_after_the_label_column() {
        init_test_theme();
        let app = app_with(|app| {
            app.auto_compaction_enabled = true;
            app.auto_retry_enabled = false;
            app.settings_picker = Some(SettingsPicker {
                items: vec![SettingsRow::AutoCompaction, SettingsRow::AutoRetry],
                selected: 0,
            });
        });
        let rows = settings_picker(&app, 80);
        assert_eq!(
            row_text(&rows[2]),
            "→ Auto-compact  true",
            "the selected row puts the cursor before the label and the value after it"
        );
        assert_eq!(
            row_text(&rows[3]),
            "  Auto-retry    false",
            "an unselected row pads the label, not the value, to the column"
        );
        assert_eq!(
            rows[2].spans[0].style,
            theme::fg("accent"),
            "the selected row paints the accent color"
        );
        assert_eq!(
            rows[3].spans[0].style,
            theme::fg("muted"),
            "every other row paints the muted color"
        );
    }

    #[test]
    fn settings_label_column_is_the_widest_label_capped_at_36_columns() {
        init_test_theme();
        assert_eq!(
            settings_label_width(["Auto-compact", "Auto-retry"].into_iter()),
            12,
            "the column is the widest label of the list"
        );
        let long = "x".repeat(40);
        assert_eq!(
            settings_label_width([long.as_str()].into_iter()),
            36,
            "a label wider than 36 columns does not push the value off the row"
        );
        assert_eq!(
            settings_row_content("Auto-compact", "true", 12, true, 80),
            "→ Auto-compact  true",
            "a label at the column width is followed by the two-space separator"
        );
        assert_eq!(
            settings_row_content("Auto-retry", "false", 12, false, 80),
            "  Auto-retry    false",
            "a shorter label is padded out to the column before the separator"
        );
        assert_eq!(
            settings_row_content("Auto-compact", "true", 36, false, 20),
            "  Auto-compact      ",
            "a narrow row clips the value instead of wrapping it"
        );
    }

    #[test]
    fn settings_description_wraps_below_the_list_in_the_dim_color() {
        init_test_theme();
        let app = app_with(|app| {
            app.settings_picker = Some(SettingsPicker {
                items: vec![SettingsRow::FullscreenExitOutput],
                selected: 0,
            });
        });
        let width = 60;
        let rows = settings_picker(&app, width);
        let descriptions =
            settings_description_lines(SettingsRow::FullscreenExitOutput.description(), width);
        assert!(
            descriptions.len() > 1,
            "the description wraps at 56 columns"
        );
        assert_eq!(
            text::line_width(&rows[3]),
            0,
            "the description starts one blank row below the list"
        );
        for (index, description) in descriptions.iter().enumerate() {
            let row = &rows[4 + index];
            assert_eq!(
                row_text(row),
                *description,
                "a wrapped row is the `  ` prefix plus one wrapped line"
            );
            assert!(description.starts_with("  "), "{description:?}");
            assert!(
                text::line_width(row) <= usize::from(width) - 2,
                "the wrapped row stays inside the width-4 column: {description:?}"
            );
            assert_eq!(
                row.spans[0].style,
                theme::fg("dim"),
                "the description paints the dim color"
            );
        }
        assert_eq!(
            descriptions
                .iter()
                .map(|description| description.trim())
                .collect::<Vec<_>>()
                .join(" "),
            SettingsRow::FullscreenExitOutput.description(),
            "the wrapped rows spell out the whole description"
        );
    }

    #[test]
    fn settings_footer_names_the_confirm_and_cancel_keys() {
        init_test_theme();
        let app = app_with(|app| {
            app.settings_picker = Some(SettingsPicker {
                items: vec![SettingsRow::Theme, SettingsRow::AutoCompaction],
                selected: 0,
            });
        });
        let rows = settings_picker(&app, 80);
        let footer = &rows[rows.len() - 2];
        assert_eq!(row_text(footer), "  enter/Space to change · esc to cancel");
        assert_eq!(footer.spans[0].style, theme::fg("dim"));
        assert_eq!(
            text::line_width(&rows[rows.len() - 1]),
            0,
            "the footer sits before the block's trailing blank row"
        );
    }

    #[test]
    fn model_speed_picker_uses_the_selected_codex_models_description() {
        for (value, description) in [
            ("openai-codex/gpt-6.2-sol", "2x speed, increased usage"),
            ("openai-codex/gpt-6.1-terra", "1.5x speed"),
            ("openai-codex/gpt-5.6-sol", "1.5x speed, increased usage"),
            ("openai-codex/future-model", "increased usage"),
            ("openai/gpt-6.2-sol", "increased usage"),
        ] {
            let app = app_with(|app| {
                let mut picker = app.model_picker_with(Vec::new(), LineEditor::default(), 0);
                picker.speed = Some(crate::ModelSpeedPicker {
                    value: value.to_owned(),
                    selected: 0,
                    standalone: false,
                });
                app.model_picker = Some(picker);
            });
            let rows = model_picker(&app, 80);
            let fast_row = rows
                .iter()
                .map(row_text)
                .find(|row| row.trim_start().starts_with("Fast"))
                .expect("the speed picker displays a Fast row");
            assert_eq!(
                fast_row.trim_start().strip_prefix("Fast").unwrap().trim(),
                description,
                "{value}"
            );
        }
    }

    #[test]
    fn model_picker_marks_the_default_model() {
        init_test_theme();
        let app = app_with(|app| {
            app.default_model_value = Some("test-provider/model-1".to_owned());
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        let default_row = rows
            .iter()
            .find(|row| row_text(row).contains("model-1 (test-provider)"))
            .expect("the default model row is visible");
        assert!(
            row_text(default_row).trim_end().ends_with("· default"),
            "the default marker trails the row: {:?}",
            row_text(default_row)
        );
        let other_row = rows
            .iter()
            .find(|row| row_text(row).contains("model-0 (test-provider)"))
            .expect("the other model row is visible");
        assert!(
            !row_text(other_row).contains("default"),
            "only the default model carries the marker: {:?}",
            row_text(other_row)
        );

        let app = app_with(|app| {
            app.default_model_value = Some("test-provider/model-0".to_owned());
            app.model_picker = Some(app.model_picker_with(
                vec![model_item("test-provider/model-0", "")],
                LineEditor::default(),
                0,
            ));
        });
        let rows = model_picker(&app, 80);
        assert!(
            row_text(&rows[4])
                .trim_end()
                .ends_with("model-0 (test-provider) · default"),
            "an empty name adds nothing between the provider and the default marker: {:?}",
            row_text(&rows[4])
        );
    }

    #[test]
    fn model_picker_rows_use_model_id_name_provider_and_default_marker() {
        init_test_theme();
        let app = app_with(|app| {
            app.current_model_value = Some("test-provider/model-0".to_owned());
            app.default_model_value = Some("test-provider/model-1".to_owned());
            app.model_picker = Some(app.model_picker_with(
                vec![
                    model_item("test-provider/model-0", "Model 0"),
                    model_item("test-provider/model-1", "Fancy Model"),
                    model_item("test-provider/org/model-2", "Org Model 2"),
                ],
                LineEditor::default(),
                1,
            ));
        });
        let rows = model_picker(&app, 80);

        assert_eq!(
            row_text(&rows[4]),
            "  ✓ model-0 (test-provider)",
            "the current model leads with its provider in parentheses, and a name that only \
             restates its id is left out"
        );
        assert_eq!(
            row_text(&rows[5]).trim_end(),
            "→   model-1 (test-provider) · Fancy Model · default",
            "a distinct name follows the provider and the default marker trails the row"
        );
        assert_eq!(
            row_text(&rows[6]),
            "    org/model-2 (test-provider)",
            "the model id is everything after the first slash, whose name restates it"
        );
    }

    #[test]
    fn model_picker_tail_rows_show_the_selected_model_name() {
        init_test_theme();
        let app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::default(), 1));
        });
        let rows = model_picker(&app, 80);
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        let name_row = body
            .iter()
            .position(|row| row.starts_with("  Model Name: "))
            .expect("the tail carries the selected model name");
        assert_eq!(body[name_row], "  Model Name: Model 1 (test-provider)");
        assert_eq!(
            rows[name_row].spans[0].style,
            theme::fg("muted"),
            "the model name row is muted"
        );
        assert!(
            body[name_row + 1].starts_with("  type filter")
                && body[name_row + 1].ends_with("cancel"),
            "the model name row sits above the footer: {:?}",
            body[name_row + 1]
        );

        let app = app_with(|app| {
            app.model_picker = Some(app.model_picker_with(Vec::new(), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        assert!(
            !body.iter().any(|row| row.contains("Model Name:")),
            "an empty list has no model name row: {body:?}"
        );
        assert!(
            body.iter().any(|row| row == "  No matching models"),
            "the empty list keeps its own row: {body:?}"
        );
    }

    #[test]
    fn model_picker_tail_rows_show_the_catalog_refresh_state() {
        init_test_theme();
        let app = app_with(|app| {
            app.model_catalog_refresh = Some(ModelCatalogRefreshRequest {
                request_id: 1,
                provider: "test-provider".to_owned(),
            });
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        let refreshing = body
            .iter()
            .position(|row| row == "  Refreshing model catalogs…")
            .expect("the refresh in flight is listed");
        assert_eq!(
            rows[refreshing].spans[0].style,
            theme::fg("muted"),
            "the refresh row is muted"
        );

        let app = app_with(|app| {
            app.status = "Model catalog refresh failed: network unavailable".to_owned();
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        let failed = rows
            .iter()
            .find(|row| row_text(row).starts_with("Model catalog refresh failed"))
            .expect("the failure is listed");
        assert_eq!(
            row_text(failed),
            "Model catalog refresh failed: network unavailable"
        );
        assert_eq!(
            failed.spans[0].style,
            theme::fg("error"),
            "the failure row is painted in the error color"
        );
    }

    #[test]
    fn model_picker_warns_without_a_scoped_model_list() {
        init_test_theme();
        let app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 120);
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        assert_eq!(
            body[2], "Only showing models from configured providers. Use /login to add providers.",
            "the picker warns above the query when the session has no scoped list"
        );
        assert_eq!(
            rows[2].spans[0].style,
            theme::fg("warning"),
            "the warning is painted in the warning color"
        );
        assert!(
            !body.iter().any(|row| row.contains("Scope:")),
            "a session without a scoped list shows no scope row: {body:?}"
        );
    }

    #[test]
    fn model_picker_scope_row_has_no_indent() {
        init_test_theme();
        let app = app_with(|app| {
            app.scoped_models = scoped_models(&["test-provider/model-0", "test-provider/model-1"]);
            app.model_picker_scope = ModelScope::All;
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        assert_eq!(row_text(&rows[2]), "Scope: all | scoped");
        assert!(
            !rows
                .iter()
                .any(|row| row_text(row).contains("configured providers")),
            "a session with a scoped list keeps the scope row instead of the warning"
        );
    }

    #[test]
    fn model_picker_filter_row_renders_a_block_cursor_and_clips_to_width() {
        init_test_theme();
        let app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::at_end("mod"), 0));
        });
        let rows = model_picker(&app, 80);
        let row = query_row(&rows);
        assert_eq!(row_text(row), "> mod ");
        let cursor = row.spans.last().expect("the cursor space is a span");
        assert_eq!(cursor.content.as_ref(), " ");
        assert!(
            cursor.style.add_modifier.contains(Modifier::REVERSED),
            "the cursor space is reverse video: {:?}",
            cursor.style
        );

        let app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::at_end("x".repeat(100)), 0));
        });
        let rows = model_picker(&app, 20);
        let row = query_row(&rows);
        assert_eq!(
            text::line_width(row),
            20,
            "the input stays on one row and clips to the width"
        );
        assert!(
            row.spans
                .last()
                .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
            "the clipped input still ends with the cursor"
        );
    }

    /// The query row of a picker: the first row whose text opens with the shared `> ` prompt.
    fn query_row<'a>(rows: &'a [Line<'a>]) -> &'a Line<'a> {
        rows.iter()
            .find(|row| row_text(row).starts_with("> "))
            .expect("the picker paints a query row")
    }

    /// The tree's query row: pi's `  Type to search: ` prefix instead of the shared `> `.
    fn tree_query_row<'a>(rows: &'a [Line<'a>]) -> &'a Line<'a> {
        rows.iter()
            .find(|row| row_text(row).starts_with("  Type to search: "))
            .expect("the tree paints its search row")
    }

    #[test]
    fn picker_query_rows_paint_the_cursor_at_the_cursor() {
        init_test_theme();

        let model = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::at("abc", 1), 0));
        });
        let rows = model_picker(&model, 40);
        let row = query_row(&rows);
        assert_eq!(row_text(row), "> abc");
        assert_eq!(row.spans[2].content.as_ref(), "b");
        assert!(
            row.spans[2].style.add_modifier.contains(Modifier::REVERSED),
            "the grapheme under the cursor is the block: {row:?}"
        );

        let session = app_with(|app| {
            let mut picker = session_picker_state(session_items(2), 0, None);
            picker.query = LineEditor::at("abc", 1);
            picker.refilter();
            app.session_picker = Some(picker);
        });
        let rows = session_picker(&session, 40);
        let row = query_row(&rows);
        assert_eq!(row_text(row), "> abc");
        assert_eq!(row.spans[2].content.as_ref(), "b");
        assert!(
            row.spans[2].style.add_modifier.contains(Modifier::REVERSED),
            "the session query cursor splits the text at its index: {row:?}"
        );

        let mut tree_state = session_tree(SessionTreeFilter::Default, "abc", false);
        tree_state.search_query = LineEditor::at("abc", 1);
        let tree = tree_picker_app(tree_items(2), 0, tree_state);
        let rows = branch_picker(&tree, 40);
        let row = tree_query_row(&rows);
        assert_eq!(row_text(row), "  Type to search: abc");
        assert_eq!(row.spans[2].content.as_ref(), "b");
        assert!(
            row.spans[2].style.add_modifier.contains(Modifier::REVERSED),
            "the tree query cursor splits the text at its index: {row:?}"
        );
    }

    #[test]
    fn picker_query_rows_pan_long_queries_to_keep_the_cursor_visible() {
        init_test_theme();
        let long = "0123456789".repeat(6);

        let model = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::at_end(long.clone()), 0));
        });
        let rows = model_picker(&model, 20);
        let row = query_row(&rows);
        assert_eq!(text::line_width(row), 20, "the query row stays on one row");
        assert!(
            !row_text(row).starts_with("> 0123"),
            "the head of the query scrolls out to keep the cursor visible: {:?}",
            row_text(row)
        );
        assert!(
            row.spans
                .last()
                .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
            "the cursor stays at the end of the scrolled row"
        );

        let model = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::at(long.clone(), 0), 0));
        });
        let rows = model_picker(&model, 20);
        let row = query_row(&rows);
        assert_eq!(text::line_width(row), 20);
        assert!(
            row_text(row).starts_with("> 0123456789"),
            "the cursor at the start keeps the head of the query: {:?}",
            row_text(row)
        );

        let session = app_with(|app| {
            let mut picker = session_picker_state(session_items(2), 0, None);
            picker.query = LineEditor::at_end(long.clone());
            picker.refilter();
            app.session_picker = Some(picker);
        });
        let rows = session_picker(&session, 20);
        let row = query_row(&rows);
        assert_eq!(text::line_width(row), 20);
        assert!(
            !row_text(row).starts_with("> 0123"),
            "the session query pan keeps the cursor visible: {:?}",
            row_text(row)
        );

        let mut tree_state = session_tree(SessionTreeFilter::Default, "", false);
        tree_state.search_query = LineEditor::at_end(long);
        let tree = tree_picker_app(tree_items(2), 0, tree_state);
        let rows = branch_picker(&tree, 20);
        let row = tree_query_row(&rows);
        assert!(
            text::line_width(row) <= 20,
            "the tree search row stays inside the width"
        );
        assert!(
            !row_text(row).starts_with("  Type to search: 0123"),
            "the tree query pan keeps the cursor visible: {:?}",
            row_text(row)
        );
    }

    #[test]
    fn model_picker_scope_lists_only_scoped_models() {
        init_test_theme();
        let app = app_with(|app| {
            app.scoped_models = scoped_models(&["test-provider/model-0", "test-provider/model-2"]);
            app.model_picker_scope = ModelScope::Scoped;
            app.model_picker =
                Some(app.model_picker_with(model_items(4), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        assert_eq!(row_text(&rows[2]), "Scope: all | scoped");
        assert_eq!(row_text(&rows[3]), ">  ");
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        assert!(
            body.iter()
                .any(|row| row.contains("model-0 (test-provider)"))
                && body
                    .iter()
                    .any(|row| row.contains("model-2 (test-provider)")),
            "the scoped models stay listed: {body:?}"
        );
        assert!(
            !body
                .iter()
                .any(|row| row.contains("model-1") || row.contains("model-3")),
            "models outside the scope are hidden: {body:?}"
        );
    }

    #[test]
    fn session_picker_query_and_scope_filter_the_rows() {
        init_test_theme();
        let mut items = session_items(3);
        items[0].cwd = Some(PathBuf::from("/work/other"));
        for item in items.iter_mut().skip(1) {
            item.cwd = Some(PathBuf::from("/work/project"));
        }
        let mut picker = session_picker_state(items, 0, None);
        picker.query = LineEditor::at_end("SESSION 2");
        picker.refilter();
        picker.scope = SessionScope::Current;
        picker.refilter();
        picker.current_dir = Some(PathBuf::from("/work/project"));
        picker.refilter();
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 80);
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        assert!(
            body[5].starts_with("› session 2"),
            "the filtered match is the selected row: {:?}",
            body[5]
        );
        assert!(
            !body
                .iter()
                .any(|row| row.contains("session 0") || row.contains("session 1")),
            "the scope and query hide the other sessions: {body:?}"
        );
    }

    #[test]
    fn session_picker_header_keeps_the_title_on_the_left_and_the_status_on_the_right() {
        init_test_theme();
        let mut picker = session_picker_state(session_items(1), 0, None);
        picker.scope = SessionScope::Current;
        picker.refilter();
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 100);
        let title = "Resume Session (Current Folder)";
        let status = "◉ Current Folder | ○ All  Name: All  Sort: Threaded";
        let header = row_text(&rows[1]);
        assert_eq!(
            header,
            format!(
                "{title}{}{status}",
                " ".repeat(100 - display_width(title) - display_width(status))
            ),
            "the title opens the row and the status fills its right edge"
        );
        assert_eq!(
            text::line_width(&rows[1]),
            100,
            "the status ends at the terminal's right edge"
        );
        assert_eq!(rows[1].spans[0].content.as_ref(), title);
        assert!(
            rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD),
            "pi bolds the title"
        );
        assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
        assert!(
            header.ends_with("Name: All  Sort: Threaded"),
            "the header names the name filter and the sort: {header:?}"
        );
    }

    #[test]
    fn session_picker_header_names_the_active_scope_name_filter_and_sort() {
        init_test_theme();
        let mut picker = session_picker_state(session_items(1), 0, None);
        picker.sort = SessionSort::Name;
        picker.refilter();
        picker.named_only = true;
        picker.refilter();
        let app = app_with(|app| app.session_picker = Some(picker));
        let header = row_text(&session_picker(&app, 120)[1]);
        assert!(
            header.starts_with("Resume Session (All)")
                && header.ends_with("○ Current Folder | ◉ All  Name: Named  Sort: Name"),
            "the scope title and the status follow the picker's state: {header:?}"
        );
    }

    #[test]
    fn session_picker_hint_rows_name_the_keymap_keys() {
        init_test_theme();
        let picker = session_picker_state(session_items(1), 0, None);
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 100);
        assert_eq!(
            row_text(&rows[2]),
            "↑↓ select · tab scope · ctrl+n named · ctrl+p path · ctrl+s sort · ctrl+d delete",
            "the first hint row walks and filters the list"
        );
        assert_eq!(
            row_text(&rows[3]),
            "enter open · ctrl+r rename · esc cancel",
            "the second hint row carries the actions"
        );
        assert_eq!(rows[3].spans[0].style.fg, theme::fg("dim").fg);
    }

    /// Two picker items: the open session with a file and an age of a minute, and an older
    /// session without a display name or a file.
    fn aged_session_items(current: SessionId) -> Vec<SessionPickerItem> {
        let now_ms = unix_now_ms();
        vec![
            SessionPickerItem {
                id: current,
                name: "current session".to_owned(),
                display_name: Some("current session".to_owned()),
                entries: 5,
                cwd: None,
                last_message_at_ms: Some(now_ms - 90_000),
                path: Some(PathBuf::from("/work/.vanora/sessions/current.jsonl")),
                parent_session: None,
            },
            SessionPickerItem {
                id: SessionId::new(),
                name: "older session".to_owned(),
                display_name: None,
                entries: 2,
                cwd: None,
                last_message_at_ms: Some(now_ms - 30 * 60_000),
                path: None,
                parent_session: None,
            },
        ]
    }

    #[test]
    fn session_picker_rows_put_the_cursor_first_and_the_stats_last() {
        init_test_theme();
        let current = SessionId::new();
        let mut picker = session_picker_state(aged_session_items(current), 0, None);
        picker.current_session = Some(current);
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 80);
        let selected = row_text(&rows[5]);
        assert_eq!(
            selected,
            format!("› current session{}5 1m", " ".repeat(80 - 2 - 15 - 4)),
            "the selected row opens with the cursor and ends with its stats"
        );
        let other = row_text(&rows[6]);
        assert_eq!(
            other,
            format!("  older session{}2 30m", " ".repeat(80 - 2 - 13 - 5)),
            "an unselected row keeps the two-column cursor gap"
        );
        assert_eq!(
            rows[6].spans.len(),
            4,
            "the unselected row paints the cursor gap, the name, the spacing, and the stats"
        );
        assert!(
            !other.contains('›'),
            "the open-session marker is a colour, not a character: {other:?}"
        );
    }

    #[test]
    fn session_picker_rows_colour_the_name_by_its_state() {
        init_test_theme();
        let current = SessionId::new();
        let mut items = aged_session_items(current);
        items.push(SessionPickerItem {
            id: SessionId::new(),
            name: "named session".to_owned(),
            display_name: Some("named session".to_owned()),
            entries: 1,
            cwd: None,
            last_message_at_ms: None,
            path: None,
            parent_session: None,
        });
        let mut picker = session_picker_state(items, 0, None);
        picker.current_session = Some(current);
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 80);
        let selected = &rows[5];
        assert_eq!(
            selected.spans[0].style.fg,
            theme::fg("accent").fg,
            "the cursor takes the accent colour"
        );
        assert_eq!(
            selected.spans[1].style.fg,
            theme::fg("accent").fg,
            "the open session's name takes the accent colour"
        );
        assert!(
            selected.spans[1]
                .style
                .add_modifier
                .contains(Modifier::BOLD),
            "the selected row bolds its name"
        );
        assert!(
            selected
                .spans
                .iter()
                .all(|span| span.style.bg == theme::bg("selectedBg").bg),
            "the selected band covers every span of the row"
        );
        assert_eq!(
            selected.spans.last().map(|span| span.style.fg),
            Some(theme::fg("dim").fg),
            "the stats take the dim colour"
        );
        let other = &rows[6];
        assert_eq!(
            other.spans[0].style.fg,
            theme::style(None, None).fg,
            "an unselected row paints no cursor"
        );
        assert_eq!(
            other.spans[0].style.bg,
            theme::style(None, None).bg,
            "an unselected row paints no band"
        );
        let named = rows[7].spans[1].clone();
        assert_eq!(
            named.style.fg,
            theme::fg("warning").fg,
            "a name the user set takes the warning colour"
        );
        assert!(
            !named.style.add_modifier.contains(Modifier::BOLD),
            "the unselected name keeps its weight"
        );
    }

    #[test]
    fn session_picker_threaded_rows_put_the_tree_prefix_before_the_name() {
        init_test_theme();
        let parent = SessionId::new();
        let first_child = SessionId::new();
        let last_child = SessionId::new();
        let grandchild = SessionId::new();
        let child_item = |id: SessionId, name: &str, parent: SessionId| SessionPickerItem {
            id,
            name: name.to_owned(),
            display_name: None,
            entries: 1,
            cwd: None,
            last_message_at_ms: None,
            path: None,
            parent_session: Some(parent.to_string()),
        };
        let mut parent_item = session_items(1).remove(0);
        parent_item.id = parent;
        parent_item.name = "parent".to_owned();
        let items = vec![
            child_item(first_child, "first child", parent),
            child_item(grandchild, "grandchild", first_child),
            child_item(last_child, "last child", parent),
            parent_item,
        ];
        let app = app_with(|app| {
            app.session_picker = Some(session_picker_state(items, 0, None));
        });

        let rows = session_picker(&app, 80);
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        assert!(
            body[5].starts_with("› parent"),
            "a root starts at the cursor: {:?}",
            body[5]
        );
        assert!(
            body[6].starts_with("     ├─ first child"),
            "the first child gets the branch under a continuing root: {:?}",
            body[6]
        );
        assert!(
            body[7].starts_with("     │  └─ grandchild"),
            "the grandchild keeps the parent's line above it: {:?}",
            body[7]
        );
        assert!(
            body[8].starts_with("     └─ last child"),
            "the last child closes the branch: {:?}",
            body[8]
        );
        assert_eq!(
            rows[6].spans[1].content.as_ref(),
            "   ├─ ",
            "the prefix is its own run in front of the name"
        );
        assert_eq!(
            rows[6].spans[1].style.fg,
            theme::fg("dim").fg,
            "pi paints the tree prefix dim"
        );
        assert_eq!(
            rows[6].spans[2].content.as_ref(),
            "first child",
            "the name follows the prefix"
        );
    }

    #[test]
    fn session_picker_all_scope_prefixes_the_working_directory() {
        init_test_theme();
        let mut items = aged_session_items(SessionId::new());
        items[1].cwd = Some(PathBuf::from("/work/project"));
        let picker = session_picker_state(items, 0, None);
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 120);
        assert!(
            row_text(&rows[6]).ends_with("/work/project 2 30m"),
            "the all scope shows the folder in front of the stats: {:?}",
            row_text(&rows[5])
        );
        assert!(
            !row_text(&rows[6]).contains("/work/project /work/project"),
            "a row without a folder keeps the stats alone: {:?}",
            row_text(&rows[5])
        );
    }

    #[test]
    fn session_picker_path_toggle_prefixes_the_session_file() {
        init_test_theme();
        let mut picker = session_picker_state(aged_session_items(SessionId::new()), 0, None);
        picker.show_path = true;
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 120);
        let current_row = row_text(&rows[5]);
        assert!(
            current_row.ends_with("/work/.vanora/sessions/current.jsonl 5 1m"),
            "the path leads the stats instead of replacing the age: {current_row:?}"
        );
        assert!(
            row_text(&rows[6]).ends_with("2 30m"),
            "a session without a file keeps the stats: {:?}",
            row_text(&rows[5])
        );
    }

    #[test]
    fn session_picker_empty_states_name_the_key_that_widens_the_list() {
        init_test_theme();
        let mut picker = session_picker_state(session_items(2), 0, None);
        picker.named_only = true;
        picker.refilter();
        let app = app_with(|app| app.session_picker = Some(picker));
        assert_eq!(
            row_text(&session_picker(&app, 80)[5]),
            "  No named sessions found. Press ctrl+n to show all.",
            "the named filter names the key that drops it"
        );

        let mut picker = session_picker_state(session_items(2), 0, None);
        picker.scope = SessionScope::Current;
        picker.refilter();
        picker.current_dir = Some(PathBuf::from("/work/project"));
        picker.refilter();
        let app = app_with(|app| app.session_picker = Some(picker));
        assert_eq!(
            row_text(&session_picker(&app, 80)[5]),
            "  No sessions in current folder. Press tab to view all.",
            "the current scope names the key that widens it"
        );

        let app =
            app_with(|app| app.session_picker = Some(session_picker_state(Vec::new(), 0, None)));
        assert_eq!(
            row_text(&session_picker(&app, 80)[5]),
            "  No sessions found",
            "an empty all-scope list only says it is empty"
        );
    }

    #[test]
    fn session_picker_delete_confirmation_colours_the_row_and_asks() {
        init_test_theme();
        let items = aged_session_items(SessionId::new());
        let id = items[1].id;
        let mut picker = session_picker_state(items, 1, None);
        picker.mode = SessionPickerMode::ConfirmDelete(id);
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 120);
        assert!(
            row_text(&rows[1]).starts_with("Resume Session (All)"),
            "the header keeps naming the scope: {:?}",
            row_text(&rows[1])
        );
        assert_eq!(
            row_text(&rows[2]),
            "Delete session? enter confirm · esc cancel",
            "the first hint row asks for the confirmation"
        );
        assert_eq!(rows[2].spans[0].style.fg, theme::fg("error").fg);
        assert_eq!(row_text(&rows[3]), "", "the second hint row is empty");
        let pending = &rows[6];
        assert_eq!(
            pending.spans[1].style.fg,
            theme::fg("error").fg,
            "the pending session's name takes the error colour"
        );
        assert_eq!(
            pending.spans.last().map(|span| span.style.fg),
            Some(theme::fg("error").fg),
            "the pending session's stats take the error colour"
        );
    }

    /// An app with the tree picker open over `items` and `tree`.
    fn tree_picker_app(
        items: Vec<BranchPickerItem>,
        selected: usize,
        tree: SessionTreeState,
    ) -> App {
        app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Tree,
                items,
                selected,
                tree: Some(tree),
            });
        })
    }

    /// The index of the tree's selected row.
    fn tree_first_item_index(rows: &[Line<'_>]) -> usize {
        rows.iter()
            .position(|row| row_text(row).starts_with("› "))
            .expect("the tree paints a selected row")
    }

    #[test]
    fn tree_header_renders_the_title_help_and_search_line() {
        init_test_theme();
        let app = tree_picker_app(
            tree_items(3),
            0,
            session_tree(SessionTreeFilter::Default, "", false),
        );
        let rows = branch_picker(&app, 240);

        assert_eq!(
            row_text(&rows[1]),
            "  Session Tree",
            "pi's title sits over the tree instead of a bordered header"
        );
        assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
        assert!(
            rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD),
            "the title is bold"
        );

        assert_eq!(
            row_text(&rows[2]),
            "  ↑/↓ move · ←/→ page · ctrl+←/→ branch · ctrl+x copy · shift+l label · shift+t label time · filters ctrl+d/t/u/l/a · cycle ctrl+o/shift+ctrl+o",
            "the help row carries pi's tree keys and wording"
        );
        assert_eq!(rows[2].spans[0].style.fg, theme::fg("muted").fg);

        assert_eq!(
            row_text(&rows[3]),
            "  Type to search:  ",
            "pi's search line names the tree query and ends with the reversed cursor"
        );
        assert!(
            rows[3]
                .spans
                .last()
                .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
            "the search line paints the reversed cursor while the tree has the focus"
        );

        let app = tree_picker_app(
            tree_items(3),
            0,
            session_tree(SessionTreeFilter::Default, "fix", false),
        );
        let rows = branch_picker(&app, 240);
        assert_eq!(row_text(&rows[3]), "  Type to search: fix ");
        assert_eq!(
            rows[3].spans[1].content.as_ref(),
            "fix",
            "the query follows the prompt"
        );

        let app = app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Tree,
                items: tree_items(3),
                selected: 0,
                tree: Some(session_tree(SessionTreeFilter::Default, "", false)),
            });
            app.tree_label_edit = Some(TreeLabelEditor {
                target: EntryId::new(),
                text: "checkpoint".to_owned(),
                cursor: 4,
            });
        });
        let rows = branch_picker(&app, 240);
        assert!(
            !rows[3]
                .spans
                .last()
                .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
            "the label editor takes the focus away from the search line"
        );
    }

    #[test]
    fn tree_help_wraps_instead_of_clipping_a_narrow_terminal() {
        init_test_theme();
        let app = tree_picker_app(
            tree_items(3),
            0,
            session_tree(SessionTreeFilter::Default, "", false),
        );
        let rows = branch_picker(&app, 60);
        let help = rows
            .iter()
            .map(row_text)
            .filter(|row| row.contains("move") || row.contains("branch") || row.contains("cycle"))
            .collect::<Vec<_>>();
        assert!(
            help.len() > 1,
            "the help wraps instead of clipping: {help:?}"
        );
        for row in &help {
            assert!(
                display_width(row) <= 60,
                "a wrapped help row stays inside the width: {row:?}"
            );
            assert!(row.starts_with("  "), "every help row keeps the indent");
        }
        let joined = rows.iter().map(row_text).collect::<Vec<_>>().join(" ");
        for expected in [
            "↑/↓ move",
            "ctrl+←/→ branch",
            "shift+t label time",
            "cycle ctrl+o/shift+ctrl+o",
        ] {
            assert!(joined.contains(expected), "the help carries {expected:?}");
        }
    }

    #[test]
    fn tree_rows_paint_the_gutter_connector_fold_and_active_path() {
        init_test_theme();
        let mut deep = tree_item("│   ├⊟ ", "", None);
        let BranchPickerRow::Tree(row) = &mut deep.row else {
            panic!("the fixture is a tree row");
        };
        row.on_active_path = true;
        row.label = Some("checkpoint".to_owned());
        row.label_timestamp = Some("12:34".to_owned());
        row.content = vec![
            TreeTextRun {
                text: "assistant: ".to_owned(),
                foreground: Some("success"),
            },
            TreeTextRun {
                text: "done".to_owned(),
                foreground: None,
            },
        ];
        let mut folded_root = tree_item("", "user: hello", Some("accent"));
        let BranchPickerRow::Tree(root_row) = &mut folded_root.row else {
            panic!("the fixture is a tree row");
        };
        root_row.fold_marker = "⊞ ";
        root_row.on_active_path = true;
        let app = tree_picker_app(
            vec![deep, folded_root],
            0,
            session_tree(SessionTreeFilter::Default, "", false),
        );

        let rows = branch_picker(&app, 120);
        let first = tree_first_item_index(&rows);
        assert_eq!(
            row_text(&rows[first]),
            "› │   ├⊟ • [checkpoint] 12:34 assistant: done",
            "the row keeps pi's gutter, connector, fold marker, path marker, label, and timestamp"
        );
        assert_eq!(
            rows[first].spans[0].style.fg,
            theme::fg("accent").fg,
            "the cursor takes the accent colour"
        );
        assert_eq!(
            rows[first].spans[1].style.fg,
            theme::fg("dim").fg,
            "the indentation takes the dim colour"
        );
        assert_eq!(
            row_text(&rows[first + 1]),
            "  ⊞ • user: hello",
            "a folded root carries its fold marker without a connector"
        );
    }

    #[test]
    fn tree_selected_row_takes_the_selected_background_and_bold_entry_text() {
        init_test_theme();
        let app = tree_picker_app(
            vec![
                tree_item("├─ ", "user: hello", Some("accent")),
                tree_item("└─ ", "second entry", None),
            ],
            0,
            session_tree(SessionTreeFilter::Default, "", false),
        );
        let rows = branch_picker(&app, 80);
        let first = tree_first_item_index(&rows);

        assert!(
            rows[first]
                .spans
                .iter()
                .all(|span| span.style.bg == theme::bg("selectedBg").bg),
            "every span of the selected row takes pi's selected background"
        );
        assert!(
            rows[first]
                .spans
                .last()
                .is_some_and(|span| span.style.add_modifier.contains(Modifier::BOLD)),
            "the selected entry text is bold"
        );
        assert!(
            text::line_width(&rows[first]) < 80,
            "pi bands the selected row's text instead of padding it to the width"
        );
        assert!(
            rows[first + 1]
                .spans
                .iter()
                .all(|span| span.style.bg != theme::bg("selectedBg").bg),
            "an unselected row keeps the terminal background"
        );
        assert_eq!(row_text(&rows[first + 1]), "  └─ second entry");
    }

    #[test]
    fn tree_rows_pan_horizontally_instead_of_clipping_the_entry_text() {
        init_test_theme();
        let prefix = format!("{}├─ ", "│   ".repeat(12));
        let deep = tree_item(&prefix, "deep entry", None);
        let shallow = tree_item("", "shallow entry", None);
        let app = tree_picker_app(
            vec![shallow, deep],
            1,
            session_tree(SessionTreeFilter::Default, "", false),
        );

        let rows = branch_picker(&app, 40);
        let deep_row = &rows[tree_first_item_index(&rows)];
        assert!(
            row_text(deep_row).starts_with("› "),
            "the fixed gutter stays visible while the body pans"
        );
        assert!(
            row_text(deep_row).contains("deep entry"),
            "the panned row keeps the entry text: {:?}",
            row_text(deep_row)
        );
        assert!(
            !row_text(deep_row).contains(&prefix),
            "the body panned left instead of clipping the entry text"
        );
        assert!(
            display_width(&row_text(deep_row)) <= 40,
            "the panned row stays inside the width"
        );

        let app = tree_picker_app(
            vec![tree_item("", "shallow entry", None)],
            0,
            session_tree(SessionTreeFilter::Default, "", false),
        );
        let rows = branch_picker(&app, 40);
        let first = tree_first_item_index(&rows);
        assert_eq!(
            row_text(&rows[first]),
            "› shallow entry",
            "a selected row whose body fits keeps the whole body"
        );
    }

    #[test]
    fn tree_counter_and_empty_state_carry_the_filter_labels() {
        init_test_theme();
        let app = tree_picker_app(
            tree_items(3),
            1,
            session_tree(SessionTreeFilter::NoTools, "", false),
        );
        let rows = branch_picker(&app, 80);
        assert_eq!(
            row_text(&rows[rows.len() - 3]),
            "  (2/3) [no-tools]",
            "the count row carries the filter instead of the title"
        );
        assert!(
            !row_text(&rows[1]).contains("no-tools"),
            "the title only names the panel"
        );

        let app = tree_picker_app(
            tree_items(3),
            0,
            session_tree(SessionTreeFilter::LabeledOnly, "", true),
        );
        let rows = branch_picker(&app, 80);
        assert_eq!(
            row_text(&rows[rows.len() - 3]),
            "  (1/3) [labeled] [+label time]"
        );

        let app = tree_picker_app(
            Vec::new(),
            0,
            session_tree(SessionTreeFilter::UserOnly, "fix", false),
        );
        let rows = branch_picker(&app, 80);
        assert_eq!(
            row_text(&rows[rows.len() - 4]),
            "  No entries found",
            "the empty state uses pi's wording"
        );
        assert_eq!(row_text(&rows[rows.len() - 3]), "  (0/0) [user]");
    }

    /// Asserts the second-to-last row of a picker block is its footer hint and that every
    /// expected key or step is on it, with the block's trailing blank row still after it.
    fn assert_panel_hint(label: &str, rows: &[Line<'_>], expected: &[&str]) {
        assert!(
            rows.len() >= 2,
            "{label}: a panel paints a footer row before its trailing blank row"
        );
        let footer = row_text(&rows[rows.len() - 2]);
        for hint in expected {
            assert!(
                footer.contains(hint),
                "{label}: the footer {footer:?} carries {hint:?}"
            );
        }
        assert_eq!(
            text::line_width(&rows[rows.len() - 1]),
            0,
            "{label}: the footer sits before the block's trailing blank row"
        );
    }

    #[test]
    fn every_picker_names_its_keys() {
        init_test_theme();

        let thinking = app_with(|app| app.thinking_picker = Some(thinking_picker()));
        let rows = super::thinking_picker(&thinking, 240);
        assert_panel_hint(
            "thinking",
            &rows,
            &[
                "up/down select",
                "enter apply",
                "ctrl+s default",
                "esc cancel",
            ],
        );
        assert!(
            row_text(&rows[2]).starts_with("→ "),
            "the thinking list keeps the select cursor: {:?}",
            row_text(&rows[2])
        );

        let theme = app_with(|app| {
            app.theme_picker = Some(ThemePicker::new(
                vec!["dark".to_owned(), "light".to_owned()],
                0,
            ));
        });
        let rows = theme_picker(&theme, 240);
        assert_panel_hint(
            "theme",
            &rows,
            &["up/down preview", "enter save", "esc cancel"],
        );
        assert!(
            row_text(&rows[2]).starts_with("→ "),
            "the theme list keeps the select cursor: {:?}",
            row_text(&rows[2])
        );

        // The session picker is the one panel whose keys sit in the header's hint rows, the way
        // pi writes them, instead of in a footer.
        let session = app_with(|app| {
            app.session_picker = Some(session_picker_state(session_items(3), 0, None));
        });
        let rows = session_picker(&session, 240);
        assert_eq!(
            row_text(&rows[2]),
            "↑↓ select · tab scope · ctrl+n named · ctrl+p path · ctrl+s sort · ctrl+d delete",
            "the first hint row carries the walk and the filters"
        );
        assert_eq!(
            row_text(&rows[3]),
            "enter open · ctrl+r rename · esc cancel",
            "the second hint row carries the actions"
        );
        assert!(
            row_text(&rows[5]).starts_with("› "),
            "the session list paints the thread cursor: {:?}",
            row_text(&rows[5])
        );

        let tree = app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Tree,
                items: tree_items(3),
                selected: 0,
                tree: Some(session_tree(SessionTreeFilter::Default, "", false)),
            });
        });
        let rows = branch_picker(&tree, 240);
        // The tree is the one panel whose keys sit under its title, the way pi's `TreeHelp`
        // prints them, instead of in a footer.
        assert_eq!(row_text(&rows[1]), "  Session Tree");
        let help = row_text(&rows[2]);
        for hint in [
            "↑/↓ move",
            "ctrl+←/→ branch",
            "ctrl+x copy",
            "shift+l label",
            "filters ctrl+d/t/u/l/a",
            "cycle ctrl+o/shift+ctrl+o",
        ] {
            assert!(
                help.contains(hint),
                "the tree help {help:?} carries {hint:?}"
            );
        }
        assert!(
            row_text(&rows[3]).starts_with("  Type to search: "),
            "the tree prints its query line under the help: {:?}",
            row_text(&rows[3])
        );
        let first = tree_first_item_index(&rows);
        assert!(
            row_text(&rows[first]).starts_with("› "),
            "the tree paints the thread cursor: {:?}",
            row_text(&rows[first])
        );

        let fork = app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Fork,
                items: fork_items(3),
                selected: 1,
                tree: None,
            });
        });
        let rows = branch_picker(&fork, 240);
        assert_panel_hint("fork", &rows, &["↑↓ select", "enter open", "esc cancel"]);
        assert_eq!(
            row_text(&rows[6]).trim_end(),
            "› turn 1",
            "the fork list paints the selected message with pi's cursor"
        );

        let settings = app_with(|app| {
            app.settings_picker = Some(SettingsPicker {
                items: vec![SettingsRow::Theme, SettingsRow::AutoCompaction],
                selected: 0,
            });
        });
        let rows = settings_picker(&settings, 240);
        assert_panel_hint(
            "settings",
            &rows,
            &["enter/Space to change", "esc to cancel"],
        );
        assert!(
            row_text(&rows[2]).starts_with("→ "),
            "the settings list keeps the select cursor: {:?}",
            row_text(&rows[2])
        );

        let model = app_with(|app| {
            app.scoped_models = scoped_models(&["test-provider/model-0"]);
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
        });
        let rows = model_picker(&model, 240);
        assert_panel_hint(
            "model",
            &rows,
            &[
                "type filter",
                "up/down select",
                "tab scope",
                "enter switch",
                "ctrl+s default",
                "esc cancel",
            ],
        );
        assert!(
            row_text(&rows[4]).starts_with("→ "),
            "the model list keeps the select cursor: {:?}",
            row_text(&rows[4])
        );

        let scoped = app_with(|app| {
            app.scoped_models_editor = Some(ScopedModelsEditor {
                items: scoped_items(3),
                selected: 0,
                enabled_ids: None,
                dirty: false,
            });
        });
        let rows = scoped_models_editor(&scoped, 240);
        assert_panel_hint(
            "scoped models",
            &rows,
            &[
                "enter toggle",
                "ctrl+a all",
                "ctrl+x clear",
                "ctrl+p provider",
                "alt+up/alt+down reorder",
                "ctrl+s save",
                "esc close",
            ],
        );
        assert!(
            row_text(&rows[4]).starts_with("→ "),
            "the scoped-models list keeps the select cursor: {:?}",
            row_text(&rows[4])
        );
        assert_eq!(row_text(&rows[1]), "Model Configuration");
        assert!(
            row_text(&rows[3]).starts_with("> "),
            "the search row sits between the title and the list: {:?}",
            row_text(&rows[3])
        );
        assert!(
            rows.iter()
                .any(|row| row_text(row) == "  Model Name: Model 0 (test-provider)"),
            "the list tail names the selected model"
        );

        for (label, panel) in [
            ("thinking", super::thinking_picker(&thinking, 20)),
            ("theme", theme_picker(&theme, 20)),
            ("session", session_picker(&session, 20)),
            ("tree", branch_picker(&tree, 20)),
            ("fork", branch_picker(&fork, 20)),
            ("settings", settings_picker(&settings, 20)),
            ("model", model_picker(&model, 20)),
            ("scoped models", scoped_models_editor(&scoped, 20)),
        ] {
            let footer = panel
                .get(panel.len() - 2)
                .expect("a panel paints a footer row before its trailing blank row");
            assert!(
                text::line_width(footer) <= 20,
                "{label}: a narrow terminal clips the footer instead of wrapping it"
            );
        }
    }

    #[test]
    fn trust_picker_renders_partial_decisions_plugin_rows_and_options() {
        init_test_theme();
        let app = app_with(|app| {
            app.trust_picker = Some(trust_picker_state(
                &[("alpha", "sha256:alpha"), ("beta", "sha256:beta")],
                &[("alpha", "sha256:alpha")],
            ));
        });
        let rows = trust_picker(&app, 120);

        assert_eq!(row_text(&rows[1]), "Project trust");
        assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
        assert!(rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(row_text(&rows[2]), "/work/vanora");
        assert_eq!(rows[2].spans[0].style.fg, theme::fg("muted").fg);
        assert_eq!(row_text(&rows[4]), "Saved decision: partial (/work/vanora)");
        assert_eq!(row_text(&rows[5]), "Current session: untrusted");
        assert_eq!(row_text(&rows[6]), "Changes apply to future sessions.");
        assert_eq!(row_text(&rows[8]), "  ✓ alpha  ·  Signature unavailable");
        assert_eq!(rows[8].spans[1].style.fg, theme::fg("accent").fg);
        assert_eq!(row_text(&rows[9]), "  beta  ·  Signature unavailable");
        assert_eq!(rows[9].spans[1].style.fg, theme::fg("muted").fg);
        assert_eq!(row_text(&rows[11]), "→ Trust verified plugins");
        assert_eq!(rows[11].spans[0].style.fg, theme::fg("accent").fg);
        assert_eq!(row_text(&rows[12]), "  Revoke project plugin trust");
        assert_eq!(row_text(&rows[14]), "  ↑↓ select · enter save · esc cancel");
    }

    #[test]
    fn trust_picker_marks_a_fully_trusted_project_and_its_saved_option() {
        init_test_theme();
        let app = app_with(|app| {
            app.trust_picker = Some(trust_picker_state(
                &[("alpha", "sha256:alpha")],
                &[("alpha", "sha256:alpha")],
            ));
        });
        let rows = trust_picker(&app, 120);

        assert_eq!(row_text(&rows[4]), "Saved decision: trusted (/work/vanora)");
        assert_eq!(row_text(&rows[5]), "Current session: trusted");
        assert_eq!(row_text(&rows[8]), "  ✓ alpha  ·  Signature unavailable");
        assert_eq!(row_text(&rows[10]), "→ ✓ Trust verified plugins");
        assert_eq!(row_text(&rows[11]), "  Revoke project plugin trust");
    }

    #[test]
    fn fork_picker_renders_pi_title_description_and_two_line_messages() {
        init_test_theme();
        let app = app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Fork,
                items: fork_items(3),
                selected: 1,
                tree: None,
            });
        });
        let rows = branch_picker(&app, 240);

        assert_eq!(row_text(&rows[1]), "Fork from Message");
        assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
        assert!(rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(
            row_text(&rows[2]),
            "Select a user message to copy the active path up to that point into a new session"
        );
        assert_eq!(rows[2].spans[0].style.fg, theme::fg("muted").fg);
        assert!(
            !rows
                .iter()
                .any(|row| row_text(row).contains("Fork session")),
            "the fork picker no longer paints the generic branch header"
        );

        assert_eq!(row_text(&rows[3]), "  turn 0");
        assert_eq!(row_text(&rows[4]), "  Message 1 of 3");
        assert_eq!(row_text(&rows[6]).trim_end(), "› turn 1");
        assert_eq!(row_text(&rows[7]).trim_end(), "  Message 2 of 3");
        // The selected entry, its message and its counter, is on the selection band across the
        // width; the others are not.
        let selection = theme::bg("selectedBg").bg;
        for row in [6, 7] {
            assert_eq!(text::line_width(&rows[row]), 240, "row {row}");
            assert!(
                rows[row]
                    .spans
                    .iter()
                    .all(|span| span.style.bg == selection),
                "row {row}"
            );
        }
        for row in [3, 4, 9, 10] {
            assert!(
                rows[row]
                    .spans
                    .iter()
                    .all(|span| span.style.bg != selection),
                "row {row}"
            );
        }
        assert_eq!(row_text(&rows[9]), "  turn 2");
        assert_eq!(row_text(&rows[10]), "  Message 3 of 3");
        for blank in [5, 8] {
            assert_eq!(
                text::line_width(&rows[blank]),
                0,
                "entries are separated by a blank row"
            );
        }
        assert_eq!(rows[6].spans[0].content.as_ref(), "› ");
        assert_eq!(rows[6].spans[0].style.fg, theme::fg("accent").fg);
        assert!(rows[6].spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert!(!rows[3].spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(
            row_text(&rows[12]),
            "  ↑↓ select · enter open · esc cancel",
            "the footer carries pi's keys under the list"
        );
    }

    #[test]
    fn fork_picker_keeps_the_full_selected_message_available() {
        init_test_theme();
        let app = app_with(|app| {
            let mut items = fork_items(13);
            if let BranchPickerRow::Fork(message) = &mut items[12].row {
                *message = "x".repeat(200);
            }
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Fork,
                items,
                selected: 12,
                tree: None,
            });
        });
        let rows = branch_picker(&app, 40);

        assert_eq!(
            row_text(&rows[3]),
            "  turn 3",
            "the window starts at the selected message"
        );
        let selected = rows
            .iter()
            .position(|row| row_text(row).starts_with("› "))
            .expect("the fork list paints its selected message");
        assert!(row_text(&rows[selected]).starts_with("› xxx"));
        assert_eq!(
            text::line_width(&rows[selected]),
            40,
            "the selection row fits the picker"
        );
        let details = fork_message_details(&app, 40);
        let full = details.iter().map(row_text).collect::<Vec<_>>().join("\n");
        assert!(full.contains(&"x".repeat(200)), "{full}");
        assert!(
            rows.iter().any(|row| row_text(row) == "  (13/13)"),
            "the window counter follows the messages"
        );
        assert!(
            rows.iter()
                .any(|row| row_text(row) == "  ↑↓ select · enter open · esc cancel"),
            "the footer stays after the counter"
        );
    }

    #[test]
    fn fork_picker_empty_state_names_no_user_messages() {
        init_test_theme();
        let app = app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind: BranchPickerKind::Fork,
                items: Vec::new(),
                selected: 0,
                tree: None,
            });
        });
        let rows = branch_picker(&app, 240);

        assert_eq!(row_text(&rows[1]), "Fork from Message");
        assert_eq!(row_text(&rows[3]), "  No user messages found");
        assert_eq!(rows[3].spans[0].style.fg, theme::fg("muted").fg);
        assert_panel_hint(
            "fork empty",
            &rows,
            &["↑↓ select", "enter open", "esc cancel"],
        );
    }

    fn row_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn branch_summary_selector_renders_pis_three_answers() {
        init_test_theme();
        let mut app = test_app();
        app.branch_summary_picker = Some(BranchSummaryPicker {
            target: EntryId::new(),
            selected: 1,
        });
        let rendered = block(branch_summary_picker_block(&app, 60).rows)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Summarize branch?"), "{rendered}");
        assert!(rendered.contains("→ Summarize"), "{rendered}");
        assert!(rendered.contains("  No summary"), "{rendered}");
        assert!(
            rendered.contains("Summarize with custom prompt"),
            "{rendered}"
        );
    }

    #[test]
    fn branch_summary_editor_shows_the_instructions_cursor() {
        init_test_theme();
        let mut app = test_app();
        app.branch_summary_editor = Some(BranchSummaryEditor {
            target: EntryId::new(),
            text: "focus tests".to_owned(),
            cursor: "focus tests".graphemes(true).count(),
        });
        let rendered = block(branch_summary_editor_block(&app, 60).rows)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("Custom summarization instructions"),
            "{rendered}"
        );
        assert!(rendered.contains("[focus tests▏]"), "{rendered}");
        assert!(rendered.contains("summarize"), "{rendered}");
        assert!(rendered.contains("back"), "{rendered}");
    }

    #[test]
    fn model_picker_block_falls_back_when_selected_index_is_out_of_bounds() {
        init_test_theme();
        let mut app = test_app();
        let mut picker = app.model_picker_with(model_items(2), LineEditor::default(), 0);
        picker.selected = 99;
        app.model_picker = Some(picker);
        let rendered = block(model_picker_block(&app, 60).rows)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Model Name:"), "{rendered}");
    }

    #[test]
    fn warnings_model_thinking_and_branch_summary_pickers_register_mouse_hits() {
        init_test_theme();

        let mut warnings_app = test_app();
        warnings_app.warnings_picker = Some(crate::WarningsPicker {
            settings_path: PathBuf::from("/work/vanora/settings.json"),
            selected: 0,
        });
        let (_, hits) = transcript_dock(&warnings_app, 60, 60, usize::MAX);
        assert!(
            hits.items
                .iter()
                .any(|(_, row)| row.target == PickerMouseTarget::Warnings && row.item == 0),
            "warnings picker must expose clickable item rows"
        );

        let mut thinking_app = test_app();
        thinking_app.model_thinking_picker = Some(ModelThinkingPicker {
            settings_path: PathBuf::from("/work/vanora/settings.json"),
            models: model_items(2),
            overrides: BTreeMap::new(),
            stage: ModelThinkingStage::Models,
            selected: 0,
        });
        let (_, hits) = transcript_dock(&thinking_app, 60, 60, usize::MAX);
        assert!(
            hits.items
                .iter()
                .any(|(_, row)| row.target == PickerMouseTarget::ModelThinking && row.item == 1),
            "model thinking picker must expose clickable item rows"
        );

        let mut summary_app = test_app();
        summary_app.branch_summary_picker = Some(BranchSummaryPicker {
            target: EntryId::new(),
            selected: 0,
        });
        let (_, hits) = transcript_dock(&summary_app, 60, 60, usize::MAX);
        assert!(
            hits.items
                .iter()
                .any(|(_, row)| row.target == PickerMouseTarget::BranchSummary && row.item == 2),
            "branch summary picker must expose clickable item rows"
        );
    }

    #[test]
    fn query_line_window_keeps_wide_cjk_queries_and_cursor_within_width() {
        let mut line = LineEditor::default();
        line.query = "你好世界测试".to_owned();
        let count = line.query.graphemes(true).count();
        for width in [3, 4, 5, 6] {
            for cursor in 0..=count {
                line.cursor = cursor;
                let (before, at, after) = query_line_window(&line, width);
                let rendered_width =
                    display_width(&before) + display_width(&at) + display_width(&after);
                assert!(
                    rendered_width <= width,
                    "width={width} cursor={cursor} overflowed ({rendered_width}): ({before:?}, {at:?}, {after:?})"
                );
                if cursor < count {
                    let expected = line.query.graphemes(true).nth(cursor).unwrap();
                    assert_eq!(
                        at, expected,
                        "width={width} cursor={cursor} must keep cursor grapheme visible"
                    );
                } else {
                    assert_eq!(at, " ");
                }
            }
        }
    }
}
