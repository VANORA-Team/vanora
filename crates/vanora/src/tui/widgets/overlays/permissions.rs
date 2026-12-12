//! Permission preset picker.

use super::picker::{PickerBlock, PickerHint, header_row, hint_row, select_row};
use crate::tui::{
    App, PermissionMode, PermissionPreset, keymap, permission_preset_description,
    permission_preset_label, permission_settings_description, preferences,
};

/// The permission preset picker footer: move, apply, close.
fn permissions_picker_hints(defaults: bool) -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (
            &[keymap::SELECT_CONFIRM],
            if defaults { "save" } else { "apply" },
        ),
        (
            &[keymap::SELECT_CANCEL],
            if defaults { "back" } else { "close" },
        ),
    ]
}

pub(super) fn permissions_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.permission_preset_picker else {
        return PickerBlock::default();
    };
    let defaults = picker.is_default();
    let (title, current) = if defaults {
        (
            "Default permissions for new local sessions",
            preferences::current().default_permissions,
        )
    } else {
        ("Permissions", app.permission_preset)
    };
    let mut rows = PickerBlock::new([header_row(title)]);
    for index in 0..picker.len() {
        let preset = PermissionPreset::ALL.get(index).copied();
        let label = preset.map_or("System default", permission_preset_label);
        let mut description = preset.map_or_else(
            || {
                format!(
                    "use the system policy ({})",
                    PermissionMode::startup_default()
                )
            },
            |preset| permission_preset_description(preset).to_owned(),
        );
        if current == preset {
            description = format!("current · {description}");
            if !defaults && let Some(settings) = &app.permission_settings {
                description.push_str(" · ");
                description.push_str(&permission_settings_description(settings));
            }
        }
        rows.push_item(
            [select_row(
                label,
                &description,
                index == picker.selected,
                width,
            )],
            index,
            index == picker.selected,
        );
    }
    rows.push(hint_row(app, width, &permissions_picker_hints(defaults)));
    rows
}
