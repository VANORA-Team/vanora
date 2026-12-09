//! Session and per-model thinking pickers.

#[cfg(test)]
use super::block::block;
use super::picker::{PickerBlock, PickerHint, header_row, hint_row, muted_row, select_row};
use crate::tui::{
    App, ModelThinkingLevelChoice, ModelThinkingStage, ThinkingSelection, keymap,
    model_thinking_level_choices, thinking_selection_label,
};
#[cfg(test)]
use ratatui::text::Line;

/// pi's one-line description for a thinking level, shown beside the level in the picker.
fn thinking_level_description(level: &str) -> &'static str {
    match level {
        "off" => "No reasoning",
        "minimal" => "Very brief reasoning (~1k tokens)",
        "low" => "Light reasoning (~2k tokens)",
        "medium" => "Moderate reasoning (~8k tokens)",
        "high" => "Deep reasoning (~16k tokens)",
        "xhigh" => "Extra-high reasoning (~32k tokens)",
        "max" => "Maximum reasoning",
        _ => "",
    }
}

fn thinking_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "apply"),
        (&[keymap::THINKING_SAVE], "default"),
        (&[keymap::SELECT_CANCEL], "cancel"),
    ]
}

#[cfg(test)]
pub(super) fn thinking_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(thinking_picker_block(app, width).rows)
}

pub(super) fn thinking_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.thinking_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([header_row("Thinking level")]);
    let current = match app.thinking_selection {
        ThinkingSelection::Unspecified => None,
        selection => Some(thinking_selection_label(selection)),
    };
    for (index, item) in picker.items.iter().enumerate() {
        let description = thinking_level_description(&item.value);
        let description = if current == Some(item.value.as_str()) {
            if description.is_empty() {
                "current".to_owned()
            } else {
                format!("{description} · current")
            }
        } else {
            description.to_owned()
        };
        rows.push_item(
            [select_row(
                &item.value,
                &description,
                index == picker.selected,
                width,
            )],
            index,
            index == picker.selected,
        );
    }
    rows.push(hint_row(app, width, &thinking_picker_hints()));
    rows
}

/// The per-model thinking picker's model-list footer: choose a model or go back.
fn model_thinking_model_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "choose"),
        (&[keymap::SELECT_CANCEL], "back"),
    ]
}

/// The per-model thinking picker's level-list footer: save a level or go back.
fn model_thinking_level_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "save"),
        (&[keymap::SELECT_CANCEL], "back"),
    ]
}

/// The two-stage per-model thinking picker: first a model, then its thinking level.
pub(super) fn model_thinking_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.model_thinking_picker else {
        return PickerBlock::default();
    };
    let levels = match &picker.stage {
        ModelThinkingStage::Models => None,
        ModelThinkingStage::Levels { model } => Some(model),
    };
    let title = match levels {
        Some(model) => format!("Default thinking level for {model}"),
        None => "Default thinking level per model".to_owned(),
    };
    let mut rows = PickerBlock::new([header_row(title)]);
    match levels {
        None => {
            if picker.models.is_empty() {
                rows.push(muted_row("No models available"));
                rows.push(muted_row(
                    "Log in to a provider or configure an API key first",
                ));
            } else {
                for (index, model) in picker.models.iter().enumerate() {
                    let overridden = picker.overrides.get(&model.value).copied();
                    let label = if overridden.is_some() {
                        format!("✓ {}", model.value)
                    } else {
                        format!("  {}", model.value)
                    };
                    let description = match overridden {
                        Some(level) => format!("override {}", thinking_selection_label(level)),
                        None => model.description.clone(),
                    };
                    rows.push_item(
                        [select_row(
                            &label,
                            &description,
                            index == picker.selected,
                            width,
                        )],
                        index,
                        index == picker.selected,
                    );
                }
            }
            rows.push(hint_row(app, width, &model_thinking_model_hints()));
        }
        Some(model) => {
            let current = picker.overrides.get(model).copied();
            for (index, choice) in model_thinking_level_choices(model, &picker.overrides)
                .iter()
                .enumerate()
            {
                let (label, description) = match choice {
                    ModelThinkingLevelChoice::Level(selection) => {
                        let name = thinking_selection_label(*selection);
                        let label = if current == Some(*selection) {
                            format!("✓ {name}")
                        } else {
                            format!("  {name}")
                        };
                        (label, thinking_level_description(name).to_owned())
                    }
                    ModelThinkingLevelChoice::ClearOverride => (
                        "  (clear override)".to_owned(),
                        "Revert to the global default".to_owned(),
                    ),
                };
                rows.push_item(
                    [select_row(
                        &label,
                        &description,
                        index == picker.selected,
                        width,
                    )],
                    index,
                    index == picker.selected,
                );
            }
            rows.push(hint_row(app, width, &model_thinking_level_hints()));
        }
    }
    rows
}
