//! Confirmation dialogs for compaction.

use super::block::blank_row;
use super::picker::{
    PickerBlock, PickerHint, dim_row, header_row, hint_row, muted_row, select_row,
};
use crate::widgets::text;
use crate::{App, keymap};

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
