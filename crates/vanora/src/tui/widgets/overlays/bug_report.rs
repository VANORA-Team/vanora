//! Bug report confirmation in the transcript dock.

use super::block::blank_row;
use super::picker::{PickerBlock, header_row, hint_row, muted_row, select_row};
use crate::tui::widgets::text;
use crate::tui::{App, keymap, sanitize_single_line};

pub(super) fn bug_report_block(app: &App, width: u16) -> PickerBlock {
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
