//! Branch summary choices and instruction editor.

use super::block::blank_row;
use super::picker::{PickerBlock, hint_row};
use super::rows::{RowRun, clip_runs, dialog_title_runs, row_run, runs_row};
use crate::tui::widgets::text;
use crate::tui::{App, keymap, sanitize_single_line, theme};
use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;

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

pub(super) fn branch_summary_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.branch_summary_picker else {
        return PickerBlock::default();
    };
    let width = width.max(1);
    let mut rows = PickerBlock::new([
        runs_row(dialog_title_runs("Summarize branch?")),
        blank_row(),
    ]);
    for (index, label) in crate::tui::BRANCH_SUMMARY_OPTIONS.iter().enumerate() {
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

pub(super) fn branch_summary_editor_block(app: &App, width: u16) -> PickerBlock {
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
        runs_row(dialog_title_runs("Custom summarization instructions")),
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
