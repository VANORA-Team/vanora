//! Chooses the branch picker for the active navigation mode.

#[cfg(test)]
use super::block::block;
use super::fork::fork_picker_block;
use super::picker::PickerBlock;
use super::tree::tree_picker_block;
use crate::tui::{App, BranchPickerKind};
#[cfg(test)]
use ratatui::text::Line;

#[cfg(test)]
pub(super) fn branch_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(branch_picker_block(app, width).rows)
}

pub(super) fn branch_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.branch_picker else {
        return PickerBlock::default();
    };
    if matches!(picker.kind, BranchPickerKind::Fork) {
        return fork_picker_block(app, picker, width);
    }
    tree_picker_block(app, picker, width)
}
