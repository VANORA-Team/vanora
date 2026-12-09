//! Session tree rows, navigation hints, and horizontal viewport.

use super::block::blank_row;
use super::picker::{PickerBlock, muted_row, picker_border_row};
use super::rows::{
    RowRun, band_runs, clip_runs, query_line_window, row_run, runs_row, runs_width, slice_runs,
};
use crate::tui::widgets::text;
use crate::tui::{
    App, BranchPicker, BranchPickerRow, LineEditor, display_width, keymap, sanitize_single_line,
    theme,
};
use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;

/// Pi's help-key text: one key per action, compacted when the keys share a modifier prefix, with
/// the arrow names turned into glyphs.
fn tree_key_text(keymap: &keymap::Keymap, actions: &[&str]) -> String {
    let keys = actions
        .iter()
        .filter_map(|action| keymap.action_keys(action).into_iter().next())
        .map(|key| key.to_lowercase())
        .collect::<Vec<_>>();
    if keys.is_empty() {
        return String::new();
    }
    if keys.len() == 1 {
        return tree_key_token(&keys[0]);
    }
    let prefix_of = |key: &str| {
        key.rfind('+')
            .map_or_else(String::new, |index| key[..=index].to_owned())
    };
    let prefix = prefix_of(&keys[0]);
    if !prefix.is_empty() && keys.iter().all(|key| prefix_of(key) == prefix) {
        let suffixes = keys
            .iter()
            .map(|key| tree_key_token(&key[prefix.len()..]))
            .collect::<Vec<_>>();
        format!("{prefix}{}", suffixes.join("/"))
    } else {
        keys.iter()
            .map(|key| tree_key_token(key))
            .collect::<Vec<_>>()
            .join("/")
    }
}

/// The last segment of a key name as pi prints it: `up`/`down`/`left`/`right` become arrows and
/// the page keys become `pgup`/`pgdn`.
fn tree_key_token(key: &str) -> String {
    let (prefix, token) = key
        .rfind('+')
        .map_or(("", key), |index| (&key[..=index], &key[index + 1..]));
    let prefix = if prefix.starts_with("ctrl+shift+") {
        prefix.replacen("ctrl+shift+", "shift+ctrl+", 1)
    } else {
        prefix.to_owned()
    };
    let prefix = prefix.as_str();
    let token = match token {
        "up" => "↑",
        "down" => "↓",
        "left" => "←",
        "right" => "→",
        "pageup" => "pgup",
        "pagedown" => "pgdn",
        other => other,
    };
    format!("{prefix}{token}")
}

/// The tree help items in pi's `{keys} {label}` shape, in pi's order.
fn tree_help_items(app: &App) -> Vec<String> {
    let keymap = app.keymap.current();
    let step = |actions: &[&str], label: &'static str| {
        let keys = tree_key_text(&keymap, actions);
        if keys.is_empty() {
            label.to_owned()
        } else {
            format!("{keys} {label}")
        }
    };
    let filters = tree_key_text(
        &keymap,
        &[
            keymap::TREE_FILTER_DEFAULT,
            keymap::TREE_FILTER_NO_TOOLS,
            keymap::TREE_FILTER_USER_ONLY,
            keymap::TREE_FILTER_LABELED_ONLY,
            keymap::TREE_FILTER_ALL,
        ],
    );
    let cycle = tree_key_text(
        &keymap,
        &[
            keymap::TREE_FILTER_CYCLE_FORWARD,
            keymap::TREE_FILTER_CYCLE_BACKWARD,
        ],
    );
    vec![
        step(&[keymap::SELECT_UP, keymap::SELECT_DOWN], "move"),
        step(
            &[keymap::EDITOR_CURSOR_LEFT, keymap::EDITOR_CURSOR_RIGHT],
            "page",
        ),
        step(
            &[keymap::TREE_FOLD_OR_UP, keymap::TREE_UNFOLD_OR_DOWN],
            "branch",
        ),
        step(&[keymap::MESSAGE_COPY], "copy"),
        step(&[keymap::TREE_EDIT_LABEL], "label"),
        step(&[keymap::TREE_TOGGLE_LABEL_TIMESTAMP], "label time"),
        if filters.is_empty() {
            "filters".to_owned()
        } else {
            format!("filters {filters}")
        },
        if cycle.is_empty() {
            "cycle".to_owned()
        } else {
            format!("cycle {cycle}")
        },
    ]
}

/// pi's help row under the tree title: the items ` · `-joined and wrapped at `width`, every line
/// muted and indented two columns.
fn tree_help_runs(app: &App, width: u16) -> Vec<Vec<RowRun>> {
    let width = usize::from(width.max(1));
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for item in tree_help_items(app) {
        if current.is_empty() {
            current = format!("  {item}");
        } else if display_width(&current) + 3 + display_width(&item) <= width {
            current.push_str(" · ");
            current.push_str(&item);
        } else {
            lines.push(current);
            current = format!("  {item}");
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
        .into_iter()
        .map(|line| vec![row_run(Some("muted"), text::clip_text(&line, width))])
        .collect()
}

/// The title pi prints over the tree, indented two columns and bold in the accent colour.
fn tree_title_runs() -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), "  Session Tree");
    title.bold = true;
    vec![title]
}

/// The tree's query line: the shared editable row, with the cursor reversed only while the tree
/// owns the keys instead of the label editor.
fn tree_search_runs(line: &LineEditor, focused: bool, width: u16) -> Vec<RowRun> {
    let prompt = "  Type to search: ";
    let available = usize::from(width.max(1))
        .saturating_sub(display_width(prompt))
        .max(1);
    let (before, at, after) = query_line_window(line, available);
    let mut cursor = row_run(
        Some("accent"),
        if at.is_empty() { " ".to_owned() } else { at },
    );
    cursor.reversed = focused;
    clip_runs(
        [
            row_run(Some("muted"), prompt),
            row_run(Some("accent"), before),
            cursor,
            row_run(Some("accent"), after),
        ],
        usize::from(width.max(1)),
    )
}

fn tree_search_row(picker: &BranchPicker, focused: bool, width: u16) -> Option<Line<'static>> {
    picker
        .tree
        .as_ref()
        .map(|tree| runs_row(tree_search_runs(&tree.search_query, focused, width)))
}

/// The columns kept in front of the tree body while the row pans: the `› ` cursor.
const TREE_GUTTER_WIDTH: usize = 2;
/// The fewest columns of the selected entry text the viewport keeps after its anchor.
const MIN_VISIBLE_ANCHOR_CONTENT_WIDTH: usize = 4;
/// The most columns of the selected entry text the viewport keeps after its anchor.
const MAX_VISIBLE_ANCHOR_CONTENT_WIDTH: usize = 20;
/// The fewest columns of context the viewport keeps before the selected anchor.
const MIN_ANCHOR_CONTEXT_WIDTH: usize = 2;
/// The most columns of context the viewport keeps before the selected anchor.
const MAX_ANCHOR_CONTEXT_WIDTH: usize = 12;

/// One tree row in the horizontal viewport: the fixed cursor gutter and the body that pans left
/// with the selected row.
struct TreeViewportRow {
    gutter: Vec<RowRun>,
    body: Vec<RowRun>,
    /// The column where the entry text starts, after the indentation and markers.
    anchor: usize,
    body_width: usize,
    selected: bool,
}

/// One tree row from the parts pi paints: the indent is dim, the fold and path markers are
/// accent, the label is warning, the timestamp is muted, and the entry text takes the colour of
/// its kind. The selected row takes pi's `selectedBg` band and bold entry text.
fn tree_viewport_row(tree: &crate::tui::TreeRow, selected: bool) -> TreeViewportRow {
    let mut body = vec![row_run(Some("dim"), tree.prefix.clone())];
    if !tree.fold_marker.is_empty() {
        body.push(row_run(Some("accent"), tree.fold_marker));
    }
    if tree.on_active_path {
        body.push(row_run(Some("accent"), "• "));
    }
    let anchor = runs_width(&body);
    if let Some(label) = &tree.label {
        body.push(row_run(Some("warning"), format!("[{label}] ")));
    }
    if let Some(timestamp) = &tree.label_timestamp {
        body.push(row_run(Some("muted"), format!("{timestamp} ")));
    }
    body.extend(tree.content.iter().map(|run| RowRun {
        text: run.text.clone(),
        foreground: run.foreground,
        background: None,
        bold: selected,
        reversed: false,
    }));
    let body_width = runs_width(&body);
    let mut gutter = if selected {
        vec![row_run(Some("accent"), "› ")]
    } else {
        vec![row_run(None, "  ")]
    };
    if selected {
        band_runs(&mut gutter);
        band_runs(&mut body);
    }
    TreeViewportRow {
        gutter,
        body,
        anchor,
        body_width,
        selected,
    }
}

/// The visible tree rows in pi's horizontal viewport: the cursor gutter stays in place and the
/// bodies shift left only when the selected row's entry text would otherwise be cut off.
fn tree_viewport_runs(rows: &[TreeViewportRow], width: u16) -> Vec<Vec<RowRun>> {
    let width = usize::from(width.max(1));
    let viewport_width = width.saturating_sub(TREE_GUTTER_WIDTH);
    let max_body_width = rows
        .iter()
        .map(|row| row.body_width)
        .max()
        .unwrap_or_default();
    let max_scroll = max_body_width.saturating_sub(viewport_width);
    let scroll = if max_scroll == 0 {
        0
    } else {
        rows.iter().find(|row| row.selected).map_or(0, |row| {
            let min_visible = MAX_VISIBLE_ANCHOR_CONTENT_WIDTH
                .min(MIN_VISIBLE_ANCHOR_CONTENT_WIDTH.max(viewport_width / 3));
            if row.anchor <= viewport_width.saturating_sub(min_visible) {
                return 0;
            }
            let context =
                MAX_ANCHOR_CONTEXT_WIDTH.min(MIN_ANCHOR_CONTEXT_WIDTH.max(viewport_width / 4));
            max_scroll.min(row.anchor.saturating_sub(context))
        })
    };
    rows.iter()
        .map(|row| {
            let mut runs = row.gutter.clone();
            if scroll > 0 {
                runs.extend(slice_runs(&row.body, scroll, viewport_width));
            } else {
                runs.extend(row.body.iter().cloned());
            }
            clip_runs(runs, width)
        })
        .collect()
}

/// The filter labels pi appends to the entry count.
fn tree_status_labels(picker: &BranchPicker) -> String {
    let Some(tree) = &picker.tree else {
        return String::new();
    };
    let mut labels = tree.filter.status_label().to_owned();
    if tree.show_label_timestamps {
        labels.push_str(" [+label time]");
    }
    labels
}

/// The tree rows pi keeps visible: half the terminal, at least five.
fn tree_visible_rows() -> usize {
    #[cfg(test)]
    {
        10
    }
    #[cfg(not(test))]
    {
        crossterm::terminal::size()
            .map(|(_, rows)| (usize::from(rows) / 2).max(5))
            .unwrap_or(10)
    }
}

/// The `/tree` picker: pi's title, wrapped help, and search line over the indented rows and the
/// entry count.
pub(super) fn tree_picker_block(app: &App, picker: &BranchPicker, width: u16) -> PickerBlock {
    let mut rows = PickerBlock::new([runs_row(tree_title_runs())]);
    rows.extend(tree_help_runs(app, width).into_iter().map(runs_row));
    if let Some(row) = tree_search_row(picker, app.tree_label_edit.is_none(), width) {
        rows.push(row);
    }
    rows.push(picker_border_row(width));
    rows.push(blank_row());
    if let Some(editor) = &app.tree_label_edit {
        let cursor = editor.cursor.min(editor.text.graphemes(true).count());
        let (before, after) = editor
            .text
            .grapheme_indices(true)
            .nth(cursor)
            .map_or((editor.text.as_str(), ""), |(byte, _)| {
                (&editor.text[..byte], &editor.text[byte..])
            });
        rows.push(muted_row("  Label (empty to remove):"));
        rows.push(text::line(vec![
            text::plain("  > ["),
            text::plain(sanitize_single_line(before)),
            text::span(theme::fg("accent"), "▏"),
            text::plain(sanitize_single_line(after)),
            text::plain("]"),
        ]));
        rows.push(muted_row("  Enter save  esc cancel"));
    }
    if picker.items.is_empty() {
        rows.push(muted_row("  No entries found"));
        rows.push(muted_row(format!("  (0/0){}", tree_status_labels(picker))));
        rows.push(blank_row());
        return rows;
    }
    // pi sizes the tree list to half the terminal, so a tall window shows the same slice it
    // would. The row fixtures keep a fixed window because they run without a terminal.
    let visible_items = tree_visible_rows();
    let start = picker
        .selected
        .saturating_sub(visible_items / 2)
        .min(picker.items.len().saturating_sub(visible_items));
    let mut window = Vec::new();
    let mut window_items = Vec::new();
    for (index, item) in picker
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(visible_items)
    {
        if let BranchPickerRow::Tree(tree) = &item.row {
            window_items.push(index);
            window.push(tree_viewport_row(tree, index == picker.selected));
        }
    }
    for (item, runs) in window_items.iter().zip(tree_viewport_runs(&window, width)) {
        rows.push_item([runs_row(runs)], *item, *item == picker.selected);
    }
    rows.push(muted_row(format!(
        "  ({}/{}){}",
        picker.selected + 1,
        picker.items.len(),
        tree_status_labels(picker)
    )));
    rows.push(blank_row());
    rows
}
