//! MCP configuration picker.

use super::picker::{
    PickerBlock, SELECT_CURSOR, dim_row, error_row, header_row, hint_steps_text, muted_row,
    primary_display_keys, select_row, warning_row,
};
use super::rows::query_line_window;
use crate::tui::mcp_picker::{
    Field, Page, Scope, TextField, Transport, clipboard_field, enabled_setting,
};
use crate::tui::widgets::text;
use crate::tui::{App, display_width, keymap, sanitize_single_line, theme};
use ratatui::{style::Modifier, text::Line};

pub(super) fn picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.mcp_picker else {
        return PickerBlock::default();
    };
    let mut header = vec![text::span(theme::fg("accent"), "MCP servers · ")];
    for scope in [Scope::User, Scope::Project] {
        if scope == Scope::Project {
            if picker.workspace.is_none() && picker.scope != Scope::Project {
                break;
            }
            header.push(text::span(theme::fg("dim"), " / "));
        }
        let color = if scope == picker.scope {
            "accent"
        } else {
            "dim"
        };
        header.push(text::span(theme::fg(color), scope.label()));
    }
    let mut rows = PickerBlock::new([text::line(header)]);
    if let Some(file) = &picker.file {
        rows.push(dim_row(sanitize_single_line(
            &file.path().display().to_string(),
        )));
    }

    let keymap = app.keymap.current();
    let key = |action| primary_display_keys(&keymap, action);
    let cancel = key(keymap::SELECT_CANCEL);
    let confirm = key(keymap::SELECT_CONFIRM);
    let tab = key(keymap::INPUT_TAB);
    let footer = match &picker.page {
        Page::List => {
            if let Some(servers) = &picker.servers {
                let range = picker.visible_range();
                for (index, (name, value)) in servers
                    .iter()
                    .enumerate()
                    .skip(range.start)
                    .take(range.len())
                {
                    let transport = Transport::from_entry(value, picker.scope).label();
                    let enabled = match enabled_setting(value, picker.scope) {
                        Some(true) => "Enabled",
                        Some(false) => "Disabled",
                        None => "Inherited",
                    };
                    let name = sanitize_single_line(name);
                    let description = format!("{transport} · {enabled}");
                    let selected = index == picker.selected;
                    let row = if width > 54 {
                        select_row(&name, &description, selected, width)
                    } else {
                        let marker = if selected { SELECT_CURSOR } else { "  " };
                        let style = if selected {
                            theme::style(Some("text"), Some("selectedBg"))
                        } else {
                            theme::fg("muted")
                        };
                        let name_width =
                            usize::from(width).saturating_sub(display_width(&description) + 4);
                        let name = text::clip_text(&name, name_width);
                        let line = text::line(vec![text::span(
                            style,
                            format!("{marker}{name}  {description}"),
                        )]);
                        if selected {
                            text::pad(line, width)
                        } else {
                            line
                        }
                    };
                    rows.push_item([row], index, selected);
                }
                if servers.is_empty() {
                    rows.push(muted_row("No servers configured"));
                }
            }
            let mut hints = Vec::new();
            if picker.selected_entry().is_some() {
                let select = format!("{}/{}", key(keymap::SELECT_UP), key(keymap::SELECT_DOWN));
                hints.push((select, "select"));
            }
            if picker.workspace.is_some() {
                hints.push((tab, "scope"));
            }
            if picker.servers.is_some() {
                hints.push(("a".to_owned(), "add"));
            }
            if let Some((_, server)) = picker.selected_entry() {
                hints.extend([
                    (confirm, "edit"),
                    (
                        "space".to_owned(),
                        if enabled_setting(server, picker.scope) == Some(true) {
                            "disable"
                        } else {
                            "enable"
                        },
                    ),
                    ("del".to_owned(), "remove"),
                ]);
            }
            hints.push((cancel, "close"));
            hint_steps_text(hints)
        }
        Page::Edit(form) => {
            rows.push(header_row(match &form.existing_name {
                Some(name) => format!("Edit {}", sanitize_single_line(name)),
                None => "Add server".to_owned(),
            }));
            for (index, field) in form.visible_fields().into_iter().enumerate() {
                let focused = index == form.focus;
                rows.push(match field {
                    Field::Transport => field_row("Transport", focused, width, |available| {
                        let value = if focused {
                            format!("‹ {} ›", form.transport.label())
                        } else {
                            form.transport.label().to_owned()
                        };
                        vec![text::span(
                            theme::fg("accent"),
                            text::clip_text(&value, available),
                        )]
                    }),
                    Field::Text(field) => field_row(field.label(), focused, width, |available| {
                        let editor = &form.fields[field as usize];
                        if focused {
                            let (before, cursor, after) = query_line_window(editor, available);
                            vec![
                                text::plain(before),
                                text::span(
                                    theme::fg("text").add_modifier(Modifier::REVERSED),
                                    cursor,
                                ),
                                text::plain(after),
                            ]
                        } else if matches!(field, TextField::Options) && !editor.is_empty() {
                            vec![text::span(theme::fg("dim"), "Configured")]
                        } else {
                            vec![text::plain(text::clip_text(
                                &sanitize_single_line(editor),
                                available,
                            ))]
                        }
                    }),
                });
            }
            let mut hints = vec![(tab, "field")];
            if clipboard_field(app).is_some() {
                hints.extend([
                    (key(keymap::MESSAGE_COPY), "copy field"),
                    (key(keymap::CLIPBOARD_PASTE_IMAGE), "paste"),
                ]);
            } else {
                hints.push(("←/→".to_owned(), "transport"));
            }
            hints.extend([("Ctrl+S".to_owned(), "save"), (cancel, "cancel")]);
            hint_steps_text(hints)
        }
        Page::Remove => {
            if let Some((name, _)) = picker.selected_entry() {
                rows.push(warning_row(format!(
                    "Remove {} from the {} configuration?",
                    sanitize_single_line(name),
                    picker.scope.label().to_lowercase()
                )));
            }
            format!("{confirm} remove · {cancel} cancel")
        }
    };
    let width = usize::from(width.max(1));
    if let Some(message) = &picker.feedback {
        let feedback = message
            .lines()
            .map(|line| {
                if picker.diagnostic().is_some() {
                    error_row(line.to_owned())
                } else {
                    muted_row(line.to_owned())
                }
            })
            .collect::<Vec<_>>();
        rows.extend(text::wrap_lines(&feedback, width).into_iter().take(3));
    }
    rows.extend(text::wrap_lines(&[dim_row(footer)], width));
    rows
}

fn field_row(
    label: &str,
    focused: bool,
    width: u16,
    value: impl FnOnce(usize) -> Vec<ratatui::text::Span<'static>>,
) -> Line<'static> {
    let prefix = if focused { SELECT_CURSOR } else { "  " };
    let label = format!("{prefix}{label:<12} ");
    let available = usize::from(width).saturating_sub(display_width(&label));
    let mut spans = vec![text::span(
        theme::fg(if focused { "accent" } else { "muted" }),
        label,
    )];
    spans.extend(value(available));
    text::line(spans)
}
