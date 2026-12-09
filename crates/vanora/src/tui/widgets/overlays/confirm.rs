//! Confirmation dialogs for compaction and undo.

use super::block::blank_row;
use super::picker::{
    PickerBlock, PickerHint, dim_row, header_row, hint_row, muted_row, select_row,
};
use super::rows::{clip_runs, dialog_title_runs, row_run, runs_row};
use crate::tui::widgets::text;
use crate::tui::{App, keymap, sanitize_single_line};

/// Shared keys for confirming an action or keeping the current state.
pub(super) fn confirmation_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "confirm"),
        (&[keymap::SELECT_CANCEL], "keep"),
    ]
}

/// The confirmation the status band's compaction icon opens: what compacting does, how full the
/// context is, and the two answers, compacting first.
pub(super) fn compact_confirm_block(app: &App, width: u16) -> PickerBlock {
    let Some(selected) = app.compact_confirm else {
        return PickerBlock::default();
    };
    let columns = usize::from(width.max(1));
    let used = match (app.context_percent, app.context_window) {
        (Some(percent), Some(window)) => format!(
            "{percent:.0}% of {} tokens in use",
            crate::tui::format_token_count(window)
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

pub(super) fn undo_dialog_block(app: &App, width: u16) -> PickerBlock {
    let Some(dialog) = &app.undo_dialog else {
        return PickerBlock::default();
    };
    let width = width.max(1);
    let mut rows = PickerBlock::new([runs_row(dialog_title_runs(dialog.title()))]);
    let message = runs_row(vec![row_run(None, sanitize_single_line(&dialog.message))]);
    for line in text::wrap_lines(&[message], usize::from(width)) {
        rows.push(line);
    }
    for line in dialog
        .details
        .iter()
        .skip(dialog.offset)
        .take(crate::tui::undo::PREVIEW_ROWS)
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
    if dialog.details.len() > crate::tui::undo::PREVIEW_ROWS {
        hints.insert(0, (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "scroll"));
    }
    rows.push(hint_row(app, width, &hints));
    rows
}
