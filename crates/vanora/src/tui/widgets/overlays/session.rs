//! Session picker rows, including search and session metadata.

#[cfg(test)]
use super::block::block;
use super::picker::{
    PickerBlock, hint_steps_text, muted_row, primary_display_keys, select_keys_display,
};
use super::rows::{RowRun, band_runs, clip_runs, query_row_runs, row_run, runs_row, runs_width};
use crate::tui::widgets::text;
use crate::tui::{
    App, SessionPicker, SessionPickerItem, SessionPickerMode, SessionScope, display_width, keymap,
    sanitize_single_line, session_picker_item_label, session_picker_item_stats,
    session_picker_tree_prefixes, theme, unix_now_ms,
};
#[cfg(test)]
use ratatui::text::Line;
use std::path::Path;
use unicode_segmentation::UnicodeSegmentation;

/// The title pi writes over the session list; the scope is named here instead of in the rows.
fn session_picker_title(picker: &SessionPicker) -> &'static str {
    if picker.remote {
        return "Resume Session (Server)";
    }
    match picker.scope {
        SessionScope::Current => "Resume Session (Current Folder)",
        SessionScope::All => "Resume Session (All)",
    }
}

/// The right half of the header: the scope indicator, the name filter, and the sort, each in the
/// accent colour while it is the active choice.
fn session_picker_status_runs(picker: &SessionPicker) -> Vec<RowRun> {
    let active = |text: &str| row_run(Some("accent"), text);
    let inactive = |text: &str| row_run(Some("muted"), text);
    let mut runs = if picker.remote {
        Vec::new()
    } else {
        match picker.scope {
            SessionScope::Current => vec![active("◉ Current Folder"), inactive(" | ○ All")],
            SessionScope::All => vec![inactive("○ Current Folder | "), active("◉ All")],
        }
    };
    let name = if picker.named_only { "Named" } else { "All" };
    if !runs.is_empty() {
        runs.push(row_run(None, "  "));
    }
    runs.push(inactive("Name: "));
    runs.push(active(name));
    runs.push(row_run(None, "  "));
    runs.push(inactive("Sort: "));
    runs.push(active(picker.sort.label()));
    runs
}

/// The picker's first row: pi's title on the left and its status pushed to the right edge.
fn session_picker_header_runs(picker: &SessionPicker, width: u16) -> Vec<RowRun> {
    let width = usize::from(width.max(1));
    let right = clip_runs(session_picker_status_runs(picker), width);
    let right_width = runs_width(&right);
    let title = text::clip_text(
        session_picker_title(picker),
        width.saturating_sub(right_width + 1),
    );
    let spacing = width.saturating_sub(display_width(&title) + right_width);
    let mut title_run = row_run(Some("accent"), title);
    title_run.bold = true;
    let mut runs = vec![title_run];
    if spacing > 0 {
        runs.push(row_run(None, " ".repeat(spacing)));
    }
    runs.extend(right);
    runs
}

/// The session picker's two hint rows, in pi's split: walking and filtering on the first, the
/// actions on the second. A delete confirmation replaces them with the answers it takes.
fn session_picker_hint_runs(app: &App, picker: &SessionPicker, width: u16) -> [Vec<RowRun>; 2] {
    let width = usize::from(width.max(1));
    let keymap = app.keymap.current();
    let keys = |action: &str| primary_display_keys(&keymap, action);
    if picker.pending_delete().is_some() {
        let answers = hint_steps_text([
            (keys(keymap::SELECT_CONFIRM), "confirm"),
            (keys(keymap::SELECT_CANCEL), "cancel"),
        ]);
        return [
            clip_runs(
                [row_run(Some("error"), format!("Delete session? {answers}"))],
                width,
            ),
            Vec::new(),
        ];
    }
    let mut first = vec![(select_keys_display(&keymap), "select")];
    if !picker.remote {
        first.push((keys(keymap::INPUT_TAB), "scope"));
    }
    first.push((keys(keymap::SESSION_TOGGLE_NAMED_FILTER), "named"));
    if !picker.remote {
        first.push((keys(keymap::SESSION_TOGGLE_PATH), "path"));
    }
    first.push((keys(keymap::SESSION_TOGGLE_SORT), "sort"));
    let mut second = vec![(keys(keymap::SELECT_CONFIRM), "open")];
    if picker.can_manage && !picker.mutation_pending {
        first.push((keys(keymap::SESSION_DELETE), "delete"));
        second.push((keys(keymap::SESSION_RENAME), "rename"));
    }
    second.push((keys(keymap::SELECT_CANCEL), "cancel"));
    [
        hint_step_runs(&first, width),
        hint_step_runs(&second, width),
    ]
}

/// One hint row split into dim key and muted description runs, clipped to `width`.
fn hint_step_runs(steps: &[(String, &'static str)], width: usize) -> Vec<RowRun> {
    let mut runs = Vec::new();
    for (index, (keys, label)) in steps.iter().enumerate() {
        if index > 0 {
            runs.push(row_run(Some("dim"), " · "));
        }
        if !keys.is_empty() {
            runs.push(row_run(Some("dim"), keys.clone()));
            runs.push(row_run(Some("dim"), " "));
        }
        runs.push(row_run(Some("muted"), *label));
    }
    clip_runs(runs, width)
}

/// The message pi prints for an empty list, naming the key that widens the filter.
fn session_picker_empty_runs(app: &App, picker: &SessionPicker, width: u16) -> Vec<RowRun> {
    let keymap = app.keymap.current();
    let message = if picker.named_only {
        format!(
            "  No named sessions found. Press {} to show all.",
            primary_display_keys(&keymap, keymap::SESSION_TOGGLE_NAMED_FILTER)
        )
    } else if picker.scope == SessionScope::Current {
        format!(
            "  No sessions in current folder. Press {} to view all.",
            primary_display_keys(&keymap, keymap::INPUT_TAB)
        )
    } else {
        "  No sessions found".to_owned()
    };
    clip_runs([row_run(Some("muted"), message)], usize::from(width.max(1)))
}

/// The colour pi paints a session row's name: the delete confirmation first, then the session the
/// tab has open, then a name the user set.
fn session_picker_name_color(
    item: &SessionPickerItem,
    picker: &SessionPicker,
) -> Option<&'static str> {
    if picker.pending_delete() == Some(item.id) {
        Some("error")
    } else if picker.current_session == Some(item.id) {
        Some("accent")
    } else if item.is_named() {
        Some("warning")
    } else {
        None
    }
}

/// One session path with the home directory shortened to `~`, like pi's `shortenHomePath`.
fn shorten_session_path(path: &Path, home: Option<&Path>) -> String {
    let path = path.to_string_lossy();
    sanitize_single_line(&crate::tui::shorten_display_path(&path, None, home))
}

/// The prefix pi prints in front of the entry count: the session file while Ctrl+P shows paths,
/// and the working directory while the scope lists every folder.
fn session_picker_item_prefix(item: &SessionPickerItem, picker: &SessionPicker) -> String {
    let home = crate::tui::home_dir();
    let mut prefix = String::new();
    if picker.show_path
        && let Some(path) = item.path.as_deref()
    {
        prefix.push_str(&shorten_session_path(path, home.as_deref()));
        prefix.push(' ');
    }
    if picker.scope == SessionScope::All
        && let Some(cwd) = item.cwd.as_deref()
    {
        prefix.push_str(&shorten_session_path(cwd, home.as_deref()));
        prefix.push(' ');
    }
    prefix
}

/// One session row: pi's `› ` cursor, the tree prefix while the sort threads the sessions, the
/// name in its state colour, and the entry count with the age pushed to the right edge.
fn session_picker_row_runs(
    picker: &SessionPicker,
    item: &SessionPickerItem,
    prefix: &str,
    selected: bool,
    now_ms: u64,
    width: u16,
) -> Vec<RowRun> {
    let width = usize::from(width.max(1));
    let right = format!(
        "{}{}",
        session_picker_item_prefix(item, picker),
        session_picker_item_stats(item, now_ms)
    );
    let right_width = display_width(&right);
    let prefix_width = display_width(prefix);
    let name = text::clip_text(
        &session_picker_item_label(item),
        width
            .saturating_sub(2 + prefix_width + right_width + 2)
            .max(10),
    );
    let spacing = width
        .saturating_sub(2 + prefix_width + display_width(&name) + right_width)
        .max(1);
    let mut name_run = row_run(session_picker_name_color(item, picker), name);
    name_run.bold = selected;
    let cursor = if selected { "› " } else { "  " };
    let right_color = if picker.pending_delete() == Some(item.id) {
        "error"
    } else {
        "dim"
    };
    let mut runs = clip_runs(
        [
            row_run(selected.then_some("accent"), cursor),
            row_run(Some("dim"), prefix),
            name_run,
            row_run(None, " ".repeat(spacing)),
            row_run(Some(right_color), right),
        ],
        width,
    );
    if selected {
        band_runs(&mut runs);
    }
    runs
}

/// The counter row pi prints under a list longer than the visible rows.
fn session_picker_counter_runs(selected: usize, count: usize) -> Vec<RowRun> {
    vec![row_run(
        Some("muted"),
        format!("  ({}/{count})", selected + 1),
    )]
}

#[cfg(test)]
pub(super) fn session_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(session_picker_block(app, width).rows)
}

pub(super) fn session_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.session_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([runs_row(session_picker_header_runs(picker, width))]);
    rows.extend(
        session_picker_hint_runs(app, picker, width)
            .into_iter()
            .map(runs_row),
    );
    rows.push(runs_row(query_row_runs(
        &picker.query,
        width,
        matches!(picker.mode, SessionPickerMode::Browse),
    )));
    if let Some(rename) = picker.rename_editor() {
        let name: &str = &rename.name;
        let (before, after) = name
            .grapheme_indices(true)
            .nth(rename.name.cursor)
            .map_or((name, ""), |(byte, _)| name.split_at(byte));
        rows.push(muted_row(
            "  Rename session · Enter save · esc cancel · Ctrl+U clear",
        ));
        rows.push(text::line(vec![
            text::plain("  "),
            text::plain(sanitize_single_line(before)),
            text::span(theme::fg("accent"), "▏"),
            text::plain(sanitize_single_line(after)),
        ]));
    }
    let filtered = &picker.filtered;
    if filtered.is_empty() {
        rows.push(runs_row(session_picker_empty_runs(app, picker, width)));
    }
    let now_ms = unix_now_ms();
    let prefixes = session_picker_tree_prefixes(&picker.items, filtered, picker.sort);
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
            [runs_row(session_picker_row_runs(
                picker,
                &picker.items[*item_index],
                &prefixes[index],
                index == picker.selected,
                now_ms,
                width,
            ))],
            index,
            index == picker.selected,
        );
    }
    if filtered.len() > VISIBLE_PICKER_ITEMS {
        rows.push(runs_row(session_picker_counter_runs(
            picker.selected,
            filtered.len(),
        )));
    }
    rows
}
