//! Composes the rows appended to the transcript and docked above the editor.

use crate::{
    App, BranchPickerKind, PickerMouseActivate, PickerMouseHits, PickerMousePanel, PickerMouseRow,
    PickerMouseTarget, login,
};
use block::{block, push_block};
use branch::branch_picker_block;
use branch_summary::{branch_summary_editor_block, branch_summary_picker_block};
use bug_report::bug_report_block;
use checkpoint::checkpoint_block;
use confirm::compact_confirm_block;
use goal::{goal_confirmation_block, goal_editor_block};
use models::model_picker_block;
use permissions::permissions_picker_block;
use picker::{PickerBlock, picker_inner_width};
use ratatui::text::Line;
use role_models::role_model_picker_block;
use scoped_models::scoped_models_editor_block;
use session::session_picker_block;
use settings::{plugin_settings_block, settings_picker_block, warnings_picker_block};
use side_questions::side_question_picker_block;
use std::ops::Range;
use theme::theme_picker_block;
use thinking::{model_thinking_picker_block, thinking_picker_block};
use trust::trust_picker_block;

mod block;
mod branch;
mod branch_summary;
mod bug_report;
mod checkpoint;
mod confirm;
mod fork;
mod goal;
mod mcp;
mod models;
mod permissions;
mod picker;
mod projects;
mod role_models;
mod rows;
mod scoped_models;
mod session;
mod settings;
mod side_questions;
mod theme;
mod thinking;
mod tree;
mod trust;

pub(crate) use fork::fork_message_details;
pub(crate) use models::model_picker_diagnostics;
pub(crate) use picker::primary_display_keys;
pub(crate) use rows::query_line_window;

#[cfg(test)]
mod tests;

/// The dock rows shown over a base panel, in the order the ANSI string appended them.
///
/// The dock half is only present beside a base panel, and that frame already keeps the pickers
/// closed.
pub(crate) fn transcript_overlay(app: &App, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    push_dock_blocks(&mut lines, app, picker_inner_width(width), usize::MAX);
    lines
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
    panels: Vec<(Range<usize>, PickerMouseTarget)>,
    /// The dock row of every selectable item row, with the picker row it stands for.
    items: Vec<(usize, PickerMouseRow)>,
    login_scroll: Option<login::LoginScroll>,
    pub(crate) host_tasks: Option<Range<usize>>,
    pub(crate) feedback: Option<Range<usize>>,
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
        let panel = |range: &Range<usize>| {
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
    let wrapped_range =
        |range: &Range<usize>| Some(start_of(range.start)?..end_of(range.end.checked_sub(1)?));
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
        PickerMouseTarget::Project,
        PickerMouseActivate::Confirm,
        projects::picker_block(app, width),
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
        PickerMouseTarget::PluginSettings,
        PickerMouseActivate::Confirm,
        plugin_settings_block(app, width),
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
    // The preview replaces the picker it was opened from, so only one of the two is docked.
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Checkpoint,
        PickerMouseActivate::Select,
        checkpoint_block(app, width),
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
    push_block(
        lines,
        block(goal_editor_block(app, width, max_rows).framed(width).rows),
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
    if let Some(panel) = crate::im_setup::render_panel(app, width, panel_rows_left(lines)) {
        let start = lines.len().saturating_sub(1);
        if let Some(range) = panel.feedback_rows {
            rows.feedback = Some(start + range.start..start + range.end);
        }
        push_block(lines, panel.lines);
    }
    rows
}

fn dock_rows_left(lines: &[Line<'static>], max_rows: usize) -> usize {
    max_rows.saturating_sub(lines.len().saturating_sub(1))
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
