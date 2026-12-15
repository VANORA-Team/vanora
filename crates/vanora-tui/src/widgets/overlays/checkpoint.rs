//! The `/checkpoint` restore picker, its scope rows, and the preview that precedes a restore.

use super::block::blank_row;
use super::picker::{PickerBlock, PickerHint, dim_row, hint_row, select_row};
use super::rows::{clip_runs, dialog_title_runs, row_run, runs_row};
use crate::widgets::text;
use crate::{App, checkpoint, keymap, sanitize_single_line};

/// The picker, or the preview that replaces it while a restore is being confirmed.
pub(super) fn checkpoint_block(app: &App, width: u16) -> PickerBlock {
    if app.checkpoint_dialog.is_some() {
        return checkpoint_dialog_block(app, width);
    }
    checkpoint_picker_block(app, width)
}

fn checkpoint_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.checkpoint_picker else {
        return PickerBlock::default();
    };
    let width = width.max(1);
    let columns = usize::from(width);
    let mut rows = PickerBlock::new([
        runs_row(dialog_title_runs(checkpoint::LIST_TITLE)),
        blank_row(),
    ]);
    if picker.points.is_empty() {
        rows.push(dim_row(checkpoint::LIST_EMPTY_ROW));
        rows.push(blank_row());
        rows.push(hint_row(app, width, &[(&[keymap::SELECT_CANCEL], "close")]));
        return rows;
    }
    if picker.scope.is_none() {
        // The session lists the points newest first, so the rows keep the order they arrive in.
        for (index, point) in picker.points.iter().enumerate() {
            let selected = index == picker.selected;
            rows.push_item(
                [select_row(
                    &sanitize_single_line(&point.label),
                    if point.files {
                        "conversation and files"
                    } else {
                        "conversation only"
                    },
                    selected,
                    width,
                )],
                index,
                selected,
            );
        }
        rows.push(blank_row());
        rows.push(hint_row(
            app,
            width,
            &[
                (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
                (&[keymap::SELECT_CONFIRM], "choose scope"),
                (&[keymap::SELECT_CANCEL], "close"),
            ],
        ));
        return rows;
    }
    // The chosen point's scopes replace the list, so the second Enter restores with the one the
    // preview describes.
    let point = picker
        .point()
        .map(|point| sanitize_single_line(&point.label));
    rows.push(dim_row(text::clip_text(
        &format!("Restore “{}”", point.unwrap_or_default()),
        columns,
    )));
    for (index, scope) in picker.choices().iter().enumerate() {
        let selected = index == picker.scope.unwrap_or(0);
        rows.push_item(
            [select_row(
                checkpoint::scope_label(*scope),
                scope_hint(*scope),
                selected,
                width,
            )],
            index,
            selected,
        );
    }
    rows.push(blank_row());
    rows.push(hint_row(
        app,
        width,
        &[
            (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "scope"),
            (&[keymap::SELECT_CONFIRM], "preview"),
            (&[keymap::SELECT_CANCEL], "back"),
        ],
    ));
    rows
}

fn scope_hint(scope: vanora_core::protocol::CheckpointScope) -> &'static str {
    match scope {
        vanora_core::protocol::CheckpointScope::Both => {
            "rewind the conversation and put files back"
        }
        vanora_core::protocol::CheckpointScope::Conversation => "rewind the conversation only",
        vanora_core::protocol::CheckpointScope::Files => "keep the conversation",
    }
}

fn checkpoint_dialog_block(app: &App, width: u16) -> PickerBlock {
    let Some(dialog) = &app.checkpoint_dialog else {
        return PickerBlock::default();
    };
    let width = width.max(1);
    let columns = usize::from(width);
    let mut rows = PickerBlock::new([runs_row(dialog_title_runs(dialog.title()))]);
    let message = runs_row(vec![row_run(None, sanitize_single_line(&dialog.message))]);
    for line in text::wrap_lines(&[message], columns) {
        rows.push(line);
    }
    // A conflict only lists the paths that changed; a preview shows each file's diff under its
    // header, so the list scrolls as the rows it paints.
    for line in dialog
        .details
        .iter()
        .skip(dialog.offset)
        .take(checkpoint::PREVIEW_ROWS)
    {
        let sanitized = sanitize_single_line(line);
        let mut runs = vec![row_run(patch_colour(&sanitized), sanitized)];
        runs[0].text = format!("  {}", runs[0].text);
        rows.push(runs_row(clip_runs(runs, columns)));
    }
    let scrollable = dialog.details.len() > checkpoint::PREVIEW_ROWS;
    let mut hints: Vec<PickerHint> = vec![(&[keymap::SELECT_CANCEL], "cancel")];
    if dialog.confirmation.is_some() {
        hints.insert(0, (&[keymap::SELECT_CONFIRM], "restore"));
    }
    if scrollable {
        hints.insert(0, (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "scroll"));
    }
    rows.push(hint_row(app, width, &hints));
    rows
}

/// The theme token a diff row takes: additions and removals step away from the plain text so a
/// long patch reads as a patch rather than as prose.
fn patch_colour(line: &str) -> Option<&'static str> {
    let body = line.trim_start();
    if body.starts_with('+') {
        Some("toolDiffAdded")
    } else if body.starts_with('-') {
        Some("toolDiffRemoved")
    } else if body.starts_with('@') {
        Some("toolDiffContext")
    } else if body.starts_with("diff ") || body.starts_with("index ") {
        Some("muted")
    } else {
        None
    }
}
