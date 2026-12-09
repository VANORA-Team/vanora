//! Fork picker and the full text of its selected message.

use super::block::blank_row;
use super::picker::{
    PickerBlock, dim_row, header_row, muted_row, picker_inner_width, primary_display_keys,
    select_keys_display,
};
use super::rows::{RowRun, row_run, runs_row, selected_entry_band};
use crate::tui::widgets::text;
use crate::tui::{App, BranchPicker, BranchPickerKind, BranchPickerRow, display_width, keymap};
use ratatui::text::Line;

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

/// The fork list: pi's title and explanation over two-line message entries, the window counter,
/// and the selection keys.
pub(super) fn fork_picker_block(app: &App, picker: &BranchPicker, width: u16) -> PickerBlock {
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
