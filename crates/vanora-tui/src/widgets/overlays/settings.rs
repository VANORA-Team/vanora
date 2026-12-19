//! Settings and warnings pickers.

use super::block::blank_row;
use super::picker::{
    PickerBlock, PickerHint, SELECT_CURSOR, dim_row, header_row, hint_row, primary_display_keys,
    select_row,
};
use super::rows::{query_row_runs, runs_row};
use crate::widgets::text;
use crate::{
    App, SETTINGS_PAGE_SIZE, SettingsRow, display_width, keymap, settings_row_value, theme,
    tui_plugins::{self, SettingsControl},
};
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

fn settings_hint_content(app: &App, query_empty: bool) -> String {
    let keymap = app.keymap.current();
    let confirm = primary_display_keys(&keymap, keymap::SELECT_CONFIRM);
    let cancel = primary_display_keys(&keymap, keymap::SELECT_CANCEL);
    if app.compaction_threshold_draft.is_some() {
        return format!("  {confirm}/Space save · {cancel} cancel");
    }
    let space = if query_empty { "/Space" } else { "" };
    format!("  Type to search · {confirm}{space} to change · {cancel} to cancel")
}

pub(super) fn settings_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.settings_picker else {
        return PickerBlock::default();
    };
    // The settings list never shows together with the pickers it opens.
    if tui_plugins::is_open(app)
        || app.model_picker.is_some()
        || app.theme_picker.is_some()
        || app.thinking_picker.is_some()
        || app.model_thinking_picker.is_some()
        || app.warnings_picker.is_some()
        || app.permission_preset_picker.is_some()
    {
        return PickerBlock::default();
    }
    if let Some(draft) = &app.frame_margins_draft {
        let mut rows = PickerBlock::new([
            header_row("TUI margins"),
            settings_row("Size", &draft.size_label(), 4, true, width),
        ]);
        let keymap = app.keymap.current();
        rows.push(dim_row(text::clip_text(
            &format!(
                "  ←/→ preview · {} save · {} cancel",
                primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
                primary_display_keys(&keymap, keymap::SELECT_CANCEL),
            ),
            usize::from(width.max(1)),
        )));
        return rows;
    }
    let mut rows = PickerBlock::new([header_row("Settings")]);
    if app.compaction_threshold_draft.is_none() {
        rows.push(runs_row(query_row_runs(&picker.query, width, true)));
    }
    let filtered = &picker.filtered;
    if filtered.is_empty() {
        rows.push(dim_row("  No matching settings"));
    }
    let label_width = settings_label_width(picker.items.iter().map(|&row| picker.label(row)));
    push_settings_list(
        &mut rows,
        filtered,
        picker.selected,
        label_width,
        width,
        |index, &row| (index, picker.label(row), settings_row_value(app, row)),
    );
    if let Some(row) = filtered.get(picker.selected).copied() {
        match row {
            SettingsRow::Plugin(index) => {
                push_description(&mut rows, &picker.contributions[index].description, width)
            }
            _ => push_description(&mut rows, &row.description_for(app), width),
        }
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
        &settings_hint_content(app, picker.query.is_empty()),
        usize::from(width.max(1)),
    )));
    rows
}

fn push_settings_list<'a, T, V: AsRef<str>>(
    rows: &mut PickerBlock,
    filtered: &'a [T],
    selected: usize,
    label_width: usize,
    width: u16,
    item: impl Fn(usize, &'a T) -> (usize, &'a str, V),
) {
    let start = selected
        .saturating_sub(SETTINGS_PAGE_SIZE / 2)
        .min(filtered.len().saturating_sub(SETTINGS_PAGE_SIZE));
    for (index, entry) in filtered
        .iter()
        .enumerate()
        .skip(start)
        .take(SETTINGS_PAGE_SIZE)
    {
        let (hit, label, value) = item(index, entry);
        rows.push_item(
            [settings_row(
                label,
                value.as_ref(),
                label_width,
                index == selected,
                width,
            )],
            hit,
            index == selected,
        );
    }
    if filtered.len() > SETTINGS_PAGE_SIZE {
        rows.push(dim_row(format!("  ({}/{})", selected + 1, filtered.len())));
    }
}

fn push_description(rows: &mut PickerBlock, description: &str, width: u16) {
    if !description.is_empty() {
        rows.push(blank_row());
        rows.extend(
            settings_description_lines(description, width)
                .into_iter()
                .map(dim_row),
        );
    }
}

pub(super) fn plugin_settings_block(app: &App, width: u16) -> PickerBlock {
    tui_plugins::with_settings_page(app, |title, controls, focus| {
        let mut rows = PickerBlock::new([header_row(crate::sanitize_single_line(title))]);
        let mut searchable = false;
        let mut query_empty = false;
        let mut description = None;
        for control in controls {
            let focused = focus.is_some() && control.id() == focus;
            match control {
                SettingsControl::Text(text) => {
                    for line in text.lines() {
                        rows.extend(text::wrap_lines(
                            &[dim_row(line.to_owned())],
                            usize::from(width.max(1)),
                        ));
                    }
                }
                SettingsControl::Input { label, editor, .. } if focused => {
                    if !label.is_empty() {
                        rows.push(dim_row(label.clone()));
                    }
                    rows.push_item(
                        [runs_row(query_row_runs(editor, width, true))],
                        usize::MAX,
                        true,
                    );
                }
                SettingsControl::Input { label, editor, .. } => {
                    rows.push(settings_row(
                        label,
                        editor,
                        display_width(label).min(SETTINGS_LABEL_MAX_WIDTH),
                        false,
                        width,
                    ));
                }
                SettingsControl::List(list) if focused => {
                    searchable = true;
                    query_empty = list.query.is_empty();
                    let query = runs_row(query_row_runs(&list.query, width, true));
                    if list.filtered.is_empty() {
                        rows.push_item([query], usize::MAX, true);
                        rows.push(dim_row("  No matching settings"));
                    } else {
                        rows.push(query);
                        let label_width =
                            settings_label_width(list.items.iter().map(|item| item.label.as_str()));
                        push_settings_list(
                            &mut rows,
                            &list.filtered,
                            list.selected,
                            label_width,
                            width,
                            |_, &index| {
                                let item = &list.items[index];
                                (
                                    index,
                                    &item.label,
                                    item.value.as_deref().unwrap_or_default(),
                                )
                            },
                        );
                        description = list.items[list.filtered[list.selected]]
                            .description
                            .as_deref();
                    }
                }
                SettingsControl::List(_) => {}
            }
        }
        if let Some(description) = description {
            push_description(&mut rows, description, width);
        }
        let keymap = app.keymap.current();
        let confirm = primary_display_keys(&keymap, keymap::SELECT_CONFIRM);
        let cancel = primary_display_keys(&keymap, keymap::SELECT_CANCEL);
        let mut hints = Vec::new();
        if searchable {
            hints.push("Type to search".to_owned());
        }
        if focus.is_some() {
            let space = if query_empty { "/Space" } else { "" };
            hints.push(format!("{confirm}{space} select"));
        }
        if controls
            .iter()
            .filter(|control| control.id().is_some())
            .count()
            > 1
        {
            hints.push("Tab next field".to_owned());
        }
        hints.push(format!("{cancel} back"));
        rows.push(blank_row());
        rows.push(dim_row(format!("  {}", hints.join(" · "))));
        rows
    })
    .unwrap_or_default()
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
