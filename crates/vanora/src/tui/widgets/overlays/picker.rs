//! Shared picker framing, selection rows, and key hints.

use crate::tui::widgets::text;
use crate::tui::{App, display_width, keymap, theme};
use ratatui::text::Line;
use std::borrow::Cow;

/// The columns a picker's frame takes around its rows: `│ ` on the left and ` │` on the right.
const PICKER_FRAME_COLUMNS: u16 = 4;

/// The width a docked picker lays its rows out in, inside its frame.
pub(super) fn picker_inner_width(width: u16) -> u16 {
    width.saturating_sub(PICKER_FRAME_COLUMNS).max(1)
}

/// One picker's rows and the row each of its selectable items paints on.
#[derive(Debug, Default)]
pub(super) struct PickerBlock {
    pub(super) rows: Vec<Line<'static>>,
    /// The `rows` index of every selectable row, with the item it selects.
    pub(super) items: Vec<(usize, usize)>,
    pub(super) selected_row: Option<usize>,
}

impl PickerBlock {
    pub(super) fn new(rows: impl IntoIterator<Item = Line<'static>>) -> Self {
        Self {
            rows: rows.into_iter().collect(),
            items: Vec::new(),
            selected_row: None,
        }
    }

    pub(super) fn push(&mut self, row: Line<'static>) {
        self.rows.push(row);
    }

    pub(super) fn extend(&mut self, rows: impl IntoIterator<Item = Line<'static>>) {
        self.rows.extend(rows);
    }

    /// Appends `rows` as the selectable rows of `item`.
    pub(super) fn push_item(
        &mut self,
        rows: impl IntoIterator<Item = Line<'static>>,
        item: usize,
        selected: bool,
    ) {
        if selected {
            self.selected_row = Some(self.rows.len());
        }
        for row in rows {
            self.items.push((self.rows.len(), item));
            self.rows.push(row);
        }
    }

    /// Fits the item window to the dock before it is framed and its mouse rows are calculated.
    pub(super) fn fit_height(mut self, dock_rows: usize) -> Self {
        // The frame adds two borders and the dock adds a trailing separator.
        let height = dock_rows.saturating_sub(3).max(1);
        let Some(selected) = self.selected_row.filter(|_| self.rows.len() > height) else {
            return self;
        };
        let Some((&(first, _), &(last, _))) = self.items.first().zip(self.items.last()) else {
            return self;
        };
        let end = last + 1;
        let header = if first + (end - first).min(2) <= height {
            (0..first).collect::<Vec<_>>()
        } else {
            // Keep the rows nearest the list, such as a search field, and the title if it fits.
            let mut prelude = (0..first).filter(|index| text::line_width(&self.rows[*index]) > 0);
            let mut rows = prelude.clone().rev().take(height - 1).collect::<Vec<_>>();
            if rows.len() > 1
                && let Some(title) = prelude.next()
            {
                *rows.last_mut().expect("a nonempty prelude") = title;
            }
            rows.reverse();
            rows
        };
        let count = (height - header.len()).min(end - first);
        let start = selected.saturating_sub(count / 2).clamp(first, end - count);
        let remaining = height - header.len() - count;
        let footer_end = (end + remaining).min(self.rows.len());
        let kept = header
            .into_iter()
            .chain(start..start + count)
            .chain(end..footer_end);
        let mut offsets = vec![None; self.rows.len()];
        for (new, old) in kept.enumerate() {
            offsets[old] = Some(new);
        }
        self.rows = self
            .rows
            .into_iter()
            .zip(&offsets)
            .filter_map(|(row, offset)| offset.map(|_| row))
            .collect();
        self.items.retain_mut(|(row, _)| {
            if let Some(offset) = offsets[*row] {
                *row = offset;
                true
            } else {
                false
            }
        });
        self.selected_row = offsets[selected];
        self
    }

    /// Frames the block in a rounded box whose rows are `width` columns wide: a top border above
    /// the first row, a rail on either side of every row and a bottom border below the last. An
    /// empty block gets no frame, and the top border moves every item offset down by one.
    pub(super) fn framed(mut self, width: u16) -> Self {
        if self.rows.is_empty() {
            return self;
        }
        let inner = usize::from(width.max(1));
        let border = theme::fg("borderAccent");
        let rail = |row: Line<'static>| {
            let row = text::clip(row, u16::try_from(inner).unwrap_or(u16::MAX));
            let used = text::line_width(&row);
            let mut spans = vec![text::span(border, "│ ")];
            spans.extend(row.spans);
            spans.push(text::plain(" ".repeat(inner.saturating_sub(used))));
            spans.push(text::span(border, " │"));
            text::line(spans)
        };
        let mut rows = Vec::with_capacity(self.rows.len() + 2);
        rows.push(text::line(vec![text::span(
            border,
            format!("╭{}╮", "─".repeat(inner + 2)),
        )]));
        rows.extend(self.rows.into_iter().map(rail));
        rows.push(text::line(vec![text::span(
            border,
            format!("╰{}╯", "─".repeat(inner + 2)),
        )]));
        self.rows = rows;
        for (offset, _) in &mut self.items {
            *offset += 1;
        }
        self.selected_row = self.selected_row.map(|row| row + 1);
        self
    }
}

/// A full-width rule in the border colour, the separator a picker draws between its parts.
pub(super) fn picker_border_row(width: u16) -> Line<'static> {
    text::line(vec![text::span(
        theme::fg("border"),
        "─".repeat(usize::from(width.max(1))),
    )])
}

/// The picker header row over a block title.
pub(super) fn header_row(title: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("accent"), title)])
}

/// A row in the theme's muted foreground.
pub(super) fn muted_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("muted"), content)])
}

/// A row in the theme's dim foreground, the color pi paints a picker's description and hint.
pub(super) fn dim_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("dim"), content)])
}

/// A row in the theme's warning foreground.
pub(super) fn warning_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("warning"), content)])
}

/// A row in the theme's error foreground.
pub(super) fn error_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("error"), content)])
}

/// One step of a picker footer hint: the actions that run it and the word that names it.
pub(super) type PickerHint = (&'static [&'static str], &'static str);

/// The text of one hint row from the key set and the word of every step, ` · `-joined.
pub(super) fn hint_steps_text(steps: impl IntoIterator<Item = (String, &'static str)>) -> String {
    steps
        .into_iter()
        .map(|(keys, label)| {
            if keys.is_empty() {
                label.to_owned()
            } else {
                format!("{keys} {label}")
            }
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The text of a picker footer row: `  {keys} {label} · …`, with every key set taken from the
/// current keymap so an override reaches the hint without a second string.
pub(super) fn hint_content(app: &App, hints: &[PickerHint]) -> String {
    let keymap = app.keymap.current();
    let steps = hints.iter().map(|(actions, label)| {
        let keys = actions
            .iter()
            .map(|action| primary_display_keys(&keymap, action))
            .collect::<Vec<_>>()
            .join("/");
        (keys, *label)
    });
    format!("  {}", hint_steps_text(steps))
}

/// One dim picker footer row, clipped to `width` so a narrow terminal never wraps a hint into
/// the rows above it.
pub(super) fn hint_row(app: &App, width: u16, hints: &[PickerHint]) -> Line<'static> {
    let keymap = app.keymap.current();
    let mut spans = vec![text::span(theme::fg("dim"), "  ")];
    for (index, (actions, label)) in hints.iter().enumerate() {
        if index > 0 {
            spans.push(text::span(theme::fg("dim"), " · "));
        }
        let keys = actions
            .iter()
            .map(|action| primary_display_keys(&keymap, action))
            .collect::<Vec<_>>()
            .join("/");
        if !keys.is_empty() {
            spans.push(text::span(theme::fg("dim"), keys));
            spans.push(text::span(theme::fg("dim"), " "));
        }
        spans.push(text::span(theme::fg("muted"), *label));
    }
    text::clip(text::line(spans), width.max(1))
}

/// The key a footer hint names for `action`: the primary binding, because every alternate stays
/// in `/hotkeys`, where the row has the width for it.
pub(super) fn primary_display_keys(keymap: &keymap::Keymap, action: &str) -> String {
    keymap
        .display_keys(action)
        .split(" / ")
        .next()
        .unwrap_or_default()
        .to_lowercase()
}

/// The key pair that walks the list: pi's hints print the two arrows as `↑↓`, and a keymap that
/// binds the walk to anything else keeps the display keys separated.
pub(super) fn select_keys_display(keymap: &keymap::Keymap) -> String {
    let up = primary_display_keys(keymap, keymap::SELECT_UP);
    let down = primary_display_keys(keymap, keymap::SELECT_DOWN);
    match (arrow_glyph(&up), arrow_glyph(&down)) {
        (Some(up), Some(down)) => format!("{up}{down}"),
        _ => format!("{up}/{down}"),
    }
}

/// The glyph pi's hints print for an arrow key.
fn arrow_glyph(key: &str) -> Option<&'static str> {
    if key.eq_ignore_ascii_case("up") {
        Some("↑")
    } else if key.eq_ignore_ascii_case("down") {
        Some("↓")
    } else {
        None
    }
}

/// The label column pi's select list uses before the description column.
const SELECT_LABEL_WIDTH: usize = 32;
/// Rows wider than this show the description column two spaces after the label column.
pub(super) const SELECT_DESCRIPTION_MIN_WIDTH: usize = 40;
/// The cursor pi's select lists paint in front of the selected row.
pub(super) const SELECT_CURSOR: &str = "→ ";

/// The visible text of one select-list row: `{cursor} label` when selected, `  label` otherwise,
/// with the label in a fixed column and the description in a second column for wide rows.
///
/// The label and the finished row are clipped to `width`, so an item always paints one row.
fn select_row_content(
    cursor: &str,
    label: &str,
    description: &str,
    selected: bool,
    width: u16,
) -> String {
    let width = usize::from(width.max(1));
    let prefix = if selected { cursor } else { "  " };
    let label_width = SELECT_LABEL_WIDTH.min(width.saturating_sub(display_width(prefix)));
    let label = text::clip_text(label, label_width);
    let mut content = format!(
        "{prefix}{label}{}",
        " ".repeat(label_width.saturating_sub(display_width(&label)))
    );
    if width > SELECT_DESCRIPTION_MIN_WIDTH && !description.is_empty() {
        content.push_str("  ");
        content.push_str(description);
    }
    text::clip_text(&content, width)
}

/// One picker item row in pi's select-list format.
///
/// The selected background covers the padding up to `width`, because the ANSI builder padded
/// inside the styled segment.
pub(super) fn select_row(
    label: &str,
    description: &str,
    selected: bool,
    width: u16,
) -> Line<'static> {
    select_row_with_cursor(SELECT_CURSOR, label, description, selected, width)
}

/// One picker item row whose list paints a cursor other than the select list's `→ `.
fn select_row_with_cursor(
    cursor: &str,
    label: &str,
    description: &str,
    selected: bool,
    width: u16,
) -> Line<'static> {
    let content = select_row_content(cursor, label, description, selected, width);
    select_item_line(content, selected, width)
}

pub(super) fn select_item_line(content: String, selected: bool, width: u16) -> Line<'static> {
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
