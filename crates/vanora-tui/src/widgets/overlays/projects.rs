//! Project picker rows: the projects, their directories, and the create and
//! edit forms.

use super::block::blank_row;
use super::picker::{PickerBlock, header_row, hint_row, muted_row, warning_row};
use super::rows::{query_row_runs, runs_row};
use crate::widgets::text;
use crate::{App, display_width, keymap, project_picker, sanitize_single_line, theme};
use ratatui::text::Line;

/// The rows of the `/project` panel, mirroring `/mcp`'s shape: a title over
/// the scope, the list or form, and the keys the current page takes.
pub(super) fn picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.project_picker else {
        return PickerBlock::default();
    };
    let columns = usize::from(width.max(1));
    let mut rows = PickerBlock::new([header_row("Projects")]);
    if let Some(error) = &picker.feedback {
        rows.push(warning_row(sanitize_single_line(error)));
    }
    match &picker.page {
        project_picker::Page::List => {
            if picker.projects.is_empty() {
                rows.push(muted_row("  No projects yet"));
            }
            let visible = picker.rows.len().min(10);
            let start = picker
                .selected
                .saturating_sub(visible - 1)
                .min(picker.rows.len().saturating_sub(visible));
            for (index, row) in picker.rows.iter().enumerate().skip(start).take(visible) {
                let selected = index == picker.selected;
                let line = match row {
                    project_picker::Row::Project {
                        name, directories, ..
                    } => {
                        let label = sanitize_single_line(name);
                        let description = format!(
                            "{directories} {}",
                            if *directories == 1 {
                                "directory"
                            } else {
                                "directories"
                            }
                        );
                        if columns > 54 {
                            select_like_row(&label, &description, selected, columns)
                        } else {
                            muted_row(text::clip_text(
                                &format!("{}{label}", cursor(selected)),
                                columns,
                            ))
                        }
                    }
                    project_picker::Row::AddProject => muted_row(text::clip_text(
                        &format!("{}+ New project…", cursor(selected)),
                        columns,
                    )),
                };
                rows.push_item([line], index, selected);
            }
            rows.push(hint_row(
                app,
                width,
                &[
                    (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
                    (&[keymap::SELECT_CONFIRM], "open"),
                    (&["del"], "delete"),
                    (&[keymap::SELECT_CANCEL], "close"),
                ],
            ));
        }
        project_picker::Page::Name { editor, editing } => {
            rows.push(header_row(match editing {
                Some(_) => "Rename project",
                None => "New project",
            }));
            rows.push(runs_row(query_row_runs(editor, width, true)));
            rows.push(hint_row(
                app,
                width,
                &[
                    (&[keymap::SELECT_CONFIRM], "next: directories"),
                    (&[keymap::SELECT_CANCEL], "cancel"),
                ],
            ));
        }
        project_picker::Page::Directories { selected } => {
            let Some(project) = picker.projects.get(*selected) else {
                return rows;
            };
            rows.push(header_row(format!(
                "Directories · {}",
                sanitize_single_line(&project.name)
            )));
            rows.push(muted_row("  One per line; Enter canonicalizes and saves."));
            for (index, directory) in project.directories.iter().enumerate() {
                rows.push(muted_row(text::clip_text(
                    &format!(
                        "  {}. {}",
                        index + 1,
                        sanitize_single_line(&directory.to_string_lossy())
                    ),
                    columns,
                )));
            }
            // The line being typed is the next entry, shown as an editable
            // query row; Enter promotes it and canonicalizes the list.
            let draft = picker.directory_draft.clone().unwrap_or_default();
            rows.push(runs_row(query_row_runs(
                &crate::LineEditor::at_end(&draft),
                width,
                true,
            )));
            rows.push(blank_row());
            rows.push(muted_row(
                "  Enter adds the line and canonicalizes the list.",
            ));
            rows.push(hint_row(
                app,
                width,
                &[
                    (&[keymap::SELECT_CONFIRM], "save"),
                    (&["Tab"], "environment"),
                    (&[keymap::SELECT_CANCEL], "back"),
                ],
            ));
        }
        project_picker::Page::Variable {
            name, value, vault, ..
        } => {
            rows.push(header_row("Environment variable"));
            rows.push(field_row("Name", name, columns));
            rows.push(field_row("Value", value, columns));
            rows.push(muted_row(format!(
                "  Vault: {}",
                if *vault {
                    "on · stored encrypted"
                } else {
                    "off"
                }
            )));
            rows.push(hint_row(
                app,
                width,
                &[
                    (&["Tab"], "directories"),
                    (&[keymap::SELECT_CONFIRM], "save"),
                    (&[keymap::SELECT_CANCEL], "back"),
                ],
            ));
        }
        project_picker::Page::Remove { selected } => {
            if let Some(project) = picker.projects.get(*selected) {
                rows.push(warning_row(format!(
                    "Remove project {}? Its directories and sessions stay.",
                    sanitize_single_line(&project.name)
                )));
            }
            rows.push(hint_row(
                app,
                width,
                &[
                    (&[keymap::SELECT_CONFIRM], "remove"),
                    (&[keymap::SELECT_CANCEL], "cancel"),
                ],
            ));
        }
    }
    rows
}

fn cursor(selected: bool) -> &'static str {
    if selected { "→ " } else { "  " }
}

fn select_like_row(label: &str, description: &str, selected: bool, width: usize) -> Line<'static> {
    let style = if selected {
        theme::style(Some("text"), Some("selectedBg"))
    } else {
        theme::fg("muted")
    };
    let column = 24usize;
    let content = format!(
        "{}{label}{}  {description}",
        cursor(selected),
        " ".repeat(column.saturating_sub(display_width(label)).max(1))
    );
    let line = text::line(vec![text::span(style, text::clip_text(&content, width))]);
    if selected {
        text::pad(line, u16::try_from(width).unwrap_or(u16::MAX))
    } else {
        line
    }
}

fn field_row(label: &str, editor: &crate::LineEditor, width: usize) -> Line<'static> {
    let label_width = 8;
    let available = width.saturating_sub(label_width + 4).max(1);
    let (before, at, after) = crate::widgets::overlays::query_line_window(editor, available);
    let mut spans = vec![
        text::span(theme::fg("muted"), format!("  {label:<label_width$} ")),
        text::plain(before),
        text::span(
            theme::fg("text").add_modifier(ratatui::style::Modifier::REVERSED),
            at,
        ),
        text::plain(after),
    ];
    if editor.is_empty() {
        spans.push(text::span(theme::fg("dim"), "(empty)"));
    }
    text::line(spans)
}
