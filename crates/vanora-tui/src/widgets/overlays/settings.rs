//! Settings and warnings pickers.

use super::block::blank_row;
#[cfg(test)]
use super::block::block;
use super::picker::{
    PickerBlock, PickerHint, SELECT_CURSOR, dim_row, header_row, hint_row, primary_display_keys,
    select_row,
};
use crate::widgets::text;
use crate::{App, display_width, keymap, settings_row_value, theme};
use ratatui::text::Line;

/// The widest label column the settings list leaves before the value column.
///
/// pi caps the column so a long label cannot push the value off a narrow row.
const SETTINGS_LABEL_MAX_WIDTH: usize = 36;
/// The space between the settings label column and the value column.
const SETTINGS_VALUE_SEPARATOR: &str = "  ";

/// The label column of a settings list: the widest label, capped at
/// [`SETTINGS_LABEL_MAX_WIDTH`].
pub(super) fn settings_label_width<'a>(labels: impl Iterator<Item = &'a str>) -> usize {
    labels
        .map(display_width)
        .max()
        .unwrap_or_default()
        .min(SETTINGS_LABEL_MAX_WIDTH)
}

/// One settings row: the select cursor, the label padded to `label_width`, and the value.
///
/// The settings list aligns every value after its widest label, so it does not use the select
/// list's fixed description column. The finished row is clipped to `width`, so a row always
/// paints one terminal row.
pub(super) fn settings_row_content(
    label: &str,
    value: &str,
    label_width: usize,
    selected: bool,
    width: u16,
) -> String {
    let prefix = if selected { SELECT_CURSOR } else { "  " };
    let label = text::clip_text(label, label_width);
    let content = format!(
        "{prefix}{label}{}{SETTINGS_VALUE_SEPARATOR}{value}",
        " ".repeat(label_width.saturating_sub(display_width(&label)))
    );
    text::clip_text(&content, usize::from(width.max(1)))
}

/// One settings row, the selected row in the accent color and every other row in the muted one.
fn settings_row(
    label: &str,
    value: &str,
    label_width: usize,
    selected: bool,
    width: u16,
) -> Line<'static> {
    let content = settings_row_content(label, value, label_width, selected, width);
    let style = if selected {
        theme::fg("accent")
    } else {
        theme::fg("muted")
    };
    text::line(vec![text::span(style, content)])
}

/// The selected setting's description, wrapped to the `width - 4` pi wraps it to and carrying
/// the two spaces it indents every row with.
pub(super) fn settings_description_lines(description: &str, width: u16) -> Vec<String> {
    let wrap_width = usize::from(width.max(1)).saturating_sub(4).max(1);
    let line = text::line(vec![text::plain(description.to_owned())]);
    text::wrap_lines(&[line], wrap_width)
        .into_iter()
        .map(|line| {
            let wrapped = line
                .spans
                .into_iter()
                .map(|span| span.content.into_owned())
                .collect::<String>();
            format!("  {wrapped}")
        })
        .collect()
}

/// The settings footer: pi names `Space` beside the confirm key because the settings list changes
/// a value on either of them.
fn settings_hint_content(app: &App) -> String {
    let keymap = app.keymap.current();
    if app.compaction_threshold_draft.is_some() {
        return format!(
            "  {}/Space save · {} cancel",
            primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
            primary_display_keys(&keymap, keymap::SELECT_CANCEL),
        );
    }
    format!(
        "  {}/Space to change · {} to cancel",
        primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
        primary_display_keys(&keymap, keymap::SELECT_CANCEL),
    )
}

#[cfg(test)]
pub(super) fn settings_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(settings_picker_block(app, width).rows)
}

pub(super) fn settings_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.settings_picker else {
        return PickerBlock::default();
    };
    // The settings list never shows together with the pickers it opens.
    if app.model_picker.is_some()
        || app.theme_picker.is_some()
        || app.thinking_picker.is_some()
        || app.model_thinking_picker.is_some()
        || app.warnings_picker.is_some()
    {
        return PickerBlock::default();
    }
    if let Some(draft) = &app.frame_margins_draft {
        let mut rows = PickerBlock::new([header_row("TUI margins")]);
        let mut add = |index, label, value: &str| {
            let selected = index == draft.selected;
            rows.push_item(
                [settings_row(label, value, 7, selected, width)],
                index,
                selected,
            );
        };
        add(0, "Enabled", crate::bool_value(draft.margins.enabled));
        for (index, side) in crate::preferences::MarginSide::ALL.into_iter().enumerate() {
            let value = draft
                .margins
                .side(side)
                .map_or_else(|| "Auto".to_owned(), |cells| cells.to_string());
            add(index + 1, side.label(), &value);
        }
        let keymap = app.keymap.current();
        rows.push(dim_row(text::clip_text(
            &format!(
                "  ←/→ adjust · {} save · {} cancel",
                primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
                primary_display_keys(&keymap, keymap::SELECT_CANCEL),
            ),
            usize::from(width.max(1)),
        )));
        return rows;
    }
    let mut rows = PickerBlock::new([header_row("Settings")]);
    let label_width = settings_label_width(picker.items.iter().map(|row| row.label()));
    const VISIBLE_PICKER_ITEMS: usize = 10;
    let start = picker
        .selected
        .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
        .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
    for (index, row) in picker
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(VISIBLE_PICKER_ITEMS)
    {
        rows.push_item(
            [settings_row(
                row.label(),
                &settings_row_value(app, *row),
                label_width,
                index == picker.selected,
                width,
            )],
            index,
            index == picker.selected,
        );
    }
    if picker.items.len() > VISIBLE_PICKER_ITEMS {
        rows.push(dim_row(format!(
            "  ({}/{})",
            picker.selected + 1,
            picker.items.len()
        )));
    }
    if let Some(row) = picker.items.get(picker.selected) {
        rows.push(blank_row());
        let description = row.description_for(app);
        rows.extend(
            settings_description_lines(&description, width)
                .into_iter()
                .map(dim_row),
        );
    }
    if app.compaction_threshold_draft.is_some() {
        rows.items.clear();
        rows.push(dim_row(text::clip_text(
            "  ←/→ 1% · PgUp/PgDn 10% · Home default",
            usize::from(width.max(1)),
        )));
    }
    rows.push(blank_row());
    rows.push(dim_row(text::clip_text(
        &settings_hint_content(app),
        usize::from(width.max(1)),
    )));
    rows
}

/// The `Warnings` submenu footer: toggle the one warning or return to settings.
fn warnings_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_CONFIRM], "toggle"),
        (&[keymap::SELECT_CANCEL], "back"),
    ]
}

pub(super) fn warnings_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.warnings_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([header_row("Warnings")]);
    let label = if app.anthropic_extra_usage_warning {
        "✓ Anthropic extra usage"
    } else {
        "  Anthropic extra usage"
    };
    rows.push_item(
        [select_row(
            label,
            "Warn when Anthropic subscription auth may use paid extra usage",
            picker.selected == 0,
            width,
        )],
        0,
        picker.selected == 0,
    );
    rows.push(hint_row(app, width, &warnings_picker_hints()));
    rows
}
