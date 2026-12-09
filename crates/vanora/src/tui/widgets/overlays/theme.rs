//! Theme picker and descriptions.

#[cfg(test)]
use super::block::block;
use super::picker::{PickerBlock, PickerHint, header_row, hint_row, select_row};
use crate::tui::{App, keymap, theme};
#[cfg(test)]
use ratatui::text::Line;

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
pub(super) fn theme_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(theme_picker_block(app, width).rows)
}

pub(super) fn theme_picker_block(app: &App, width: u16) -> PickerBlock {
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
