//! Model selection and catalog refresh status.

#[cfg(test)]
use super::block::block;
use super::picker::{
    PickerBlock, PickerHint, error_row, header_row, hint_row, muted_row, select_row, warning_row,
};
use super::rows::{query_row_runs, runs_row};
use crate::widgets::text;
use crate::{
    App, MODEL_CATALOG_REFRESH_FAILED, ModelScope, distinct_model_name, keymap,
    model_picker_identity, model_value_label, model_with_provider, sanitize_single_line, theme,
};
use ratatui::text::Line;

/// pi's note above the model list when the session has no scoped model list, so the picker can
/// only offer the models the configured providers answered with.
const MODEL_PICKER_NO_SCOPE_WARNING: &str =
    "Only showing models from configured providers. Use /login to add providers.";

/// The scope toggle row, shown only when the session has a scoped model list.
fn model_picker_scope_row(scope: ModelScope) -> Line<'static> {
    let active = theme::fg("accent");
    let inactive = theme::fg("muted");
    text::line(vec![
        text::span(theme::fg("muted"), "Scope: "),
        text::span(
            if scope == ModelScope::All {
                active
            } else {
                inactive
            },
            ModelScope::All.label(),
        ),
        text::span(theme::fg("muted"), " | "),
        text::span(
            if scope == ModelScope::Scoped {
                active
            } else {
                inactive
            },
            ModelScope::Scoped.label(),
        ),
    ])
}

/// One model row: `{✓| } {model_id} ({provider})`, then the catalog name when it says more than
/// the id.
fn model_picker_row_content(
    app: &App,
    item: &crate::PromptAutocompleteItem,
    selected: bool,
    width: u16,
) -> String {
    let cursor = if selected { "→ " } else { "  " };
    let current = if app.current_model_value.as_deref() == Some(item.value.as_str()) {
        "✓"
    } else {
        " "
    };
    let mut content = format!("{cursor}{current} {}", model_value_label(&item.value));
    let name = sanitize_single_line(&item.description);
    if let Some(name) = distinct_model_name(&item.value, &name) {
        content.push_str(&format!(" · {name}"));
    }
    if let Some(label) = &item.model_label {
        content.push_str(&format!(" · {}", sanitize_single_line(label)));
    }
    if app.default_model_value.as_deref() == Some(item.value.as_str()) {
        content.push_str(" · default");
    }
    text::clip_text(&content, usize::from(width.max(1)))
}

fn model_picker_row(
    app: &App,
    item: &crate::PromptAutocompleteItem,
    selected: bool,
    width: u16,
) -> Line<'static> {
    let content = model_picker_row_content(app, item, selected, width);
    let style = if selected {
        theme::style(Some("text"), Some("selectedBg"))
    } else {
        theme::fg("muted")
    };
    let line = text::line(vec![text::span(style, content)]);
    if selected {
        text::pad(line, width.max(1))
    } else {
        line
    }
}

/// The model picker footer: filter the list, switch scope when the session has one, switch the
/// model, or save it as the default.
fn model_picker_hints(app: &App) -> Vec<PickerHint> {
    let mut hints = vec![
        (&[][..], "type filter"),
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
    ];
    if !app.scoped_models.is_empty() {
        hints.push((&[keymap::INPUT_TAB], "scope"));
    }
    hints.push((&[keymap::SELECT_CONFIRM], "switch"));
    hints.push((&[keymap::MODELS_SAVE], "default"));
    hints.push((&[keymap::SELECT_CANCEL], "cancel"));
    hints
}

#[cfg(test)]
pub(super) fn model_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(model_picker_block(app, width).rows)
}

pub(super) fn model_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.model_picker else {
        return PickerBlock::default();
    };
    if let Some(speed) = &picker.speed {
        let mut rows = PickerBlock::new([
            header_row("Select speed"),
            muted_row(format!("  {}", sanitize_single_line(&speed.value))),
        ]);
        let description = picker
            .items
            .iter()
            .find(|item| item.value == speed.value)
            .and_then(|item| item.fast_description.as_deref())
            .unwrap_or("increased usage");
        let fast_description = sanitize_single_line(description);
        for (index, (label, description)) in
            [("Standard", "default"), ("Fast", fast_description.as_str())]
                .into_iter()
                .enumerate()
        {
            rows.push_item(
                [select_row(
                    label,
                    description,
                    index == speed.selected,
                    width,
                )],
                index,
                index == speed.selected,
            );
        }
        rows.push(hint_row(
            app,
            width,
            &[
                (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
                (&[keymap::SELECT_CONFIRM], "apply"),
                (&[keymap::SELECT_CANCEL], "back"),
            ],
        ));
        return rows;
    }
    let mut rows = PickerBlock::new([header_row("Select model")]);
    if app.scoped_models.is_empty() {
        rows.push(warning_row(MODEL_PICKER_NO_SCOPE_WARNING));
    } else {
        rows.push(model_picker_scope_row(app.model_picker_scope));
    }
    rows.push(runs_row(query_row_runs(&picker.query, width, true)));
    let filtered = &picker.filtered;
    if filtered.is_empty() {
        rows.push(muted_row("  No matching models"));
    } else {
        const VISIBLE_PICKER_ITEMS: usize = 10;
        let start = picker
            .selected
            .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
            .min(filtered.len().saturating_sub(VISIBLE_PICKER_ITEMS));
        for (index, item_index) in filtered
            .iter()
            .enumerate()
            .skip(start)
            .take(VISIBLE_PICKER_ITEMS)
        {
            rows.push_item(
                [model_picker_row(
                    app,
                    &picker.items[*item_index],
                    index == picker.selected,
                    width,
                )],
                index,
                index == picker.selected,
            );
        }
        if filtered.len() > VISIBLE_PICKER_ITEMS {
            rows.push(muted_row(format!(
                "  ({}/{})",
                picker.selected + 1,
                filtered.len()
            )));
        }
        if let Some(selected_item) = picker
            .filtered_item(picker.selected)
            .or_else(|| filtered.first().and_then(|index| picker.items.get(*index)))
        {
            rows.push(muted_row(format!(
                "  Model Name: {}",
                model_picker_display_name(selected_item)
            )));
        }
    }
    match model_picker_refresh_status(app) {
        Some(ModelPickerRefreshStatus::Refreshing) => {
            rows.push(muted_row("  Refreshing model catalogs…"));
        }
        Some(ModelPickerRefreshStatus::Failed(status)) => {
            rows.push(error_row(sanitize_single_line(status)));
        }
        None => {}
    }
    rows.push(hint_row(app, width, &model_picker_hints(app)));
    rows
}

/// The name the model picker's tail row shows: the catalog name, or the model id when the catalog
/// has none, with the provider it comes from.
fn model_picker_display_name(item: &crate::PromptAutocompleteItem) -> String {
    let (provider, model_id) = model_picker_identity(&item.value);
    let name = sanitize_single_line(&item.description);
    if name.is_empty() {
        model_with_provider(provider, model_id)
    } else {
        model_with_provider(provider, &name)
    }
}

/// The refresh state the model picker paints below the list: the catalog refresh still in flight,
/// or the failure the last one left in the status line.
enum ModelPickerRefreshStatus<'a> {
    Refreshing,
    Failed(&'a str),
}

pub(crate) fn model_picker_diagnostics(app: &App) -> impl Iterator<Item = &str> {
    let shows_models = app
        .model_picker
        .as_ref()
        .is_some_and(|picker| picker.speed.is_none());
    let warning =
        (shows_models && app.scoped_models.is_empty()).then_some(MODEL_PICKER_NO_SCOPE_WARNING);
    let failure = match model_picker_refresh_status(app) {
        Some(ModelPickerRefreshStatus::Failed(message)) if shows_models => Some(message),
        _ => None,
    };
    warning.into_iter().chain(failure)
}

fn model_picker_refresh_status(app: &App) -> Option<ModelPickerRefreshStatus<'_>> {
    if app.model_catalog_refresh.is_some() {
        return Some(ModelPickerRefreshStatus::Refreshing);
    }
    app.status
        .starts_with(MODEL_CATALOG_REFRESH_FAILED)
        .then_some(ModelPickerRefreshStatus::Failed(app.status.as_str()))
}
