//! Goal confirmation and editing in the transcript dock.

use super::block::blank_row;
use super::confirm::confirmation_hints;
use super::picker::{PickerBlock, header_row, hint_row, muted_row, select_row};
use crate::tui::widgets::text;
use crate::tui::{App, keymap, sanitize_single_line};

pub(super) fn goal_confirmation_block(app: &App, width: u16) -> PickerBlock {
    if app.state == crate::tui::RunState::AwaitingInteraction {
        return PickerBlock::default();
    }
    let (Some(prompt), Some(goal)) = (&app.goal_confirmation, app.goal_state.current()) else {
        return PickerBlock::default();
    };
    let (title, confirm, description, cancel) = match &prompt.action {
        crate::tui::GoalConfirmationAction::Replace { .. } => (
            "Replace goal?",
            "Replace current goal",
            "reset usage and start the new objective",
            "Keep current goal",
        ),
        crate::tui::GoalConfirmationAction::Resume => (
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
    if let crate::tui::GoalConfirmationAction::Replace { draft } = &prompt.action {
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

pub(super) fn goal_editor_block(app: &App, width: u16, max_rows: usize) -> PickerBlock {
    let Some(editor) = &app.goal_editor else {
        return PickerBlock::default();
    };
    let columns = usize::from(width.max(1));
    let layout = crate::tui::layout_prompt_input(&editor.text.query, editor.text.cursor, columns);
    let visible = layout.lines.len().min(max_rows.saturating_sub(5).max(1));
    let mut block_rows = PickerBlock::new([header_row("Edit goal")]);
    block_rows.extend(crate::tui::widgets::composer::prompt_rows(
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
    block_rows
}
