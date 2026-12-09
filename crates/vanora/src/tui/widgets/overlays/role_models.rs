//! Model picker for agent roles.

use super::picker::{
    PickerBlock, SELECT_CURSOR, SELECT_DESCRIPTION_MIN_WIDTH, header_row, hint_row, muted_row,
    select_item_line,
};
use super::rows::{query_row_runs, runs_row};
use crate::tui::widgets::text;
use crate::tui::{App, display_width, keymap, sanitize_single_line};

pub(super) fn role_model_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.role_model_picker else {
        return PickerBlock::default();
    };
    let choices = picker.choices();
    let role = picker.role_for_model_list();
    let parent = app
        .current_model_value
        .as_deref()
        .unwrap_or(&app.model_label);
    let mut rows = PickerBlock::new([header_row(match role {
        Some(role) => format!("Model for {role}"),
        None => "Subagent role models".to_owned(),
    })]);
    if let Some(role) = role {
        rows.push(muted_row(format!(
            "Current model · {}",
            picker.role_model_label(role, parent)
        )));
    }
    rows.push(runs_row(query_row_runs(&choices.query, width, true)));
    let saved_model = role.map(|role| picker.saved_model(role));
    let gutter_width = display_width(SELECT_CURSOR) + if saved_model.is_some() { 2 } else { 0 };
    let content_width = usize::from(width).saturating_sub(gutter_width);
    // Measure all matches so the second column stays in place as the list scrolls.
    // On narrow terminals give the model label the entire row after the markers.
    let show_description = usize::from(width) > SELECT_DESCRIPTION_MIN_WIDTH;
    let label_width = if show_description {
        let max_label_width = content_width - content_width / 3;
        choices
            .filtered
            .iter()
            .map(|index| display_width(&choices.items[*index].label))
            .max()
            .unwrap_or_default()
            .min(max_label_width)
    } else {
        content_width
    };
    let visible = crate::tui::role_models::VISIBLE_ROWS;
    let start = choices
        .selected
        .saturating_sub(visible / 2)
        .min(choices.filtered.len().saturating_sub(visible));
    for (index, item) in choices
        .filtered
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
    {
        let item = &choices.items[*item];
        let selected = choices.selected == index;
        let cursor = if selected { SELECT_CURSOR } else { "  " };
        let marker = match saved_model {
            Some(saved) if saved == item.value => "✓ ",
            Some(_) => "  ",
            None => "",
        };
        let label = crate::tui::widgets::status_line::truncate_right(&item.label, label_width);
        let mut content = format!("{cursor}{marker}{label}");
        if show_description {
            let description = if role.is_some() {
                sanitize_single_line(&item.description)
            } else {
                picker.role_model_label(&item.value, parent)
            };
            if !description.is_empty() {
                let padding = label_width - display_width(&label) + 2;
                let description_width = content_width.saturating_sub(label_width + 2);
                let description = crate::tui::widgets::status_line::truncate_right(
                    &description,
                    description_width,
                );
                content.push_str(&" ".repeat(padding));
                content.push_str(&description);
            }
        }
        rows.push_item(
            [select_item_line(
                text::clip_text(&content, usize::from(width)),
                selected,
                width,
            )],
            index,
            selected,
        );
    }
    if choices.filtered.is_empty() {
        rows.push(muted_row(if role.is_some() {
            "No matching models"
        } else {
            "No matching roles"
        }));
    }
    rows.push(hint_row(
        app,
        width,
        &[
            (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
            (
                &[keymap::SELECT_CONFIRM],
                if role.is_some() { "apply" } else { "open" },
            ),
            (
                &[keymap::SELECT_CANCEL],
                if role.is_some() { "back" } else { "close" },
            ),
        ],
    ));
    rows
}
