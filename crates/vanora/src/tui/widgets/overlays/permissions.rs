//! Permission preset picker.

use super::picker::{PickerBlock, PickerHint, header_row, hint_row, select_row};
use crate::tui::{
    App, PermissionPreset, keymap, permission_preset_description, permission_preset_label,
    permission_settings_description,
};

/// The permission preset picker footer: move, apply, close.
fn permissions_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "apply"),
        (&[keymap::SELECT_CANCEL], "close"),
    ]
}

pub(super) fn permissions_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.permission_preset_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([header_row("Permissions")]);
    for (index, preset) in PermissionPreset::ALL.iter().enumerate() {
        let mut description = permission_preset_description(*preset).to_owned();
        if app.permission_preset == Some(*preset) {
            description = format!("current · {description}");
            if let Some(settings) = &app.permission_settings {
                description.push_str(" · ");
                description.push_str(&permission_settings_description(settings));
            }
        }
        rows.push_item(
            [select_row(
                permission_preset_label(*preset),
                &description,
                index == picker.selected,
                width,
            )],
            index,
            index == picker.selected,
        );
    }
    rows.push(hint_row(app, width, &permissions_picker_hints()));
    rows
}
