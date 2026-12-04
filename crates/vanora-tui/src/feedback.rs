//! Clipboard access to the foreground view's diagnostic text.

use std::borrow::Cow;

use ratatui::{Frame, layout::Rect, style::Modifier};

use crate::{
    App, DrawnRows, display_width, draw::paint_line_at, host_tasks, hosts, im_setup, keymap, login,
    sanitize_terminal_text, theme, widgets::text,
};

/// The message and focus target from the frame the user is interacting with.
pub(crate) struct FeedbackHit {
    pub(crate) tab_id: usize,
    pub(crate) area: Rect,
    pub(crate) text: String,
}

fn join_messages<'a>(mut messages: impl Iterator<Item = &'a str>) -> Option<Cow<'a, str>> {
    let first = messages.next()?;
    let Some(second) = messages.next() else {
        return Some(first.into());
    };
    Some(
        std::iter::once(first)
            .chain(std::iter::once(second))
            .chain(messages)
            .collect::<Vec<_>>()
            .join("\n")
            .into(),
    )
}

fn current_message<'a>(app: &'a App, rows: &'a DrawnRows) -> Option<Cow<'a, str>> {
    let status = || (!app.status.trim().is_empty()).then(|| app.status.as_str().into());
    if crate::trust_prompt::workspace_dialog_open(app) {
        return None;
    }
    if let Some(search) = &app.history_search {
        return search.diagnostic().map(Into::into);
    }
    if let Some(panel) = &app.plugin_panel {
        return panel.diagnostic().map(Into::into);
    }
    if crate::tui_plugins::is_open(app) {
        return status();
    }
    if app.host_tasks.is_open() {
        if let Some(message) = join_messages(host_tasks::diagnostics(app)) {
            return Some(message);
        }
    } else if let Some(hosts::HostPicker::HostError(error)) = &app.host_picker {
        return Some(error.as_str().into());
    } else if app.host_picker.is_none() {
        if app.login.is_some() {
            if let Some(message) = join_messages(login::diagnostics(app)) {
                return Some(message);
            }
        } else if app.im_setup.is_some() {
            if let Some(message) = join_messages(im_setup::diagnostics(app)) {
                return Some(message);
            }
        } else if let Some(picker) = &app.mcp_picker {
            if let Some(message) = picker.diagnostic() {
                return Some(message.into());
            }
        } else if let Some(message) =
            join_messages(crate::widgets::overlays::model_picker_diagnostics(app))
        {
            return Some(message);
        }
    }
    if rows.side_question.is_some()
        && let Some(question) = app.shown_side_question()
        && let crate::SideQuestionStatus::Failed(error) = &question.status
    {
        return Some(error.as_str().into());
    }
    if !rows.agent_diagnostics.is_empty() {
        return Some(rows.agent_diagnostics.as_str().into());
    }
    status()
}

/// Paint one shared focus control and keep the full text independently of terminal width.
pub(crate) fn draw(
    frame: &mut Frame<'_>,
    app: &App,
    tab_id: usize,
    rows: &DrawnRows,
) -> Option<FeedbackHit> {
    let message = sanitize_terminal_text(&current_message(app, rows)?);
    let bounds = frame.area();
    if message.trim().is_empty() {
        return None;
    }
    if bounds.height < 2 || app.flash.is_some() {
        return Some(FeedbackHit {
            tab_id,
            area: Rect::default(),
            text: message,
        });
    }

    let keymap = app.keymap.current();
    let binding = keymap.display_keys(if app.feedback_focused {
        keymap::MESSAGE_COPY
    } else {
        keymap::FOCUS_FEEDBACK
    });
    let action = if app.feedback_focused {
        "copy message"
    } else {
        "focus message"
    };
    let binding = if app.feedback_focused && binding.is_empty() {
        keymap.display_keys(keymap::INPUT_COPY)
    } else {
        binding
    };
    let label = if binding.is_empty() {
        format!(" {action} ")
    } else {
        format!(" {binding} {action} ")
    };
    let label = text::clip_text(&label, usize::from(bounds.width));
    let width = display_width(&label) as u16;
    let x = bounds.right().saturating_sub(width);
    let y = bounds.y + 1;
    let style = if app.feedback_focused {
        theme::fg("accent").add_modifier(Modifier::REVERSED)
    } else {
        theme::fg("muted")
    };
    paint_line_at(
        frame,
        usize::from(y),
        usize::from(x),
        &text::line(vec![text::span(style, label)]),
    );
    Some(FeedbackHit {
        tab_id,
        area: Rect::new(x, y, width, 1),
        text: message,
    })
}
