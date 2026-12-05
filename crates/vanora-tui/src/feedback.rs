//! Clipboard access to the foreground view's diagnostic text.

use std::borrow::Cow;

use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
};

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

enum FeedbackMessage<'a> {
    Diagnostic(Cow<'a, str>),
    InlineDiagnostic(&'a str),
    Status(&'a str),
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

fn current_message<'a>(app: &'a App, rows: &'a DrawnRows) -> Option<FeedbackMessage<'a>> {
    use FeedbackMessage::Diagnostic;

    if crate::trust_prompt::workspace_dialog_open(app) {
        return None;
    }
    if let Some(search) = &app.history_search {
        return search
            .diagnostic()
            .map(|message| Diagnostic(message.into()));
    }
    if let Some(panel) = &app.plugin_panel {
        return panel.diagnostic().map(|message| Diagnostic(message.into()));
    }
    if crate::tui_plugins::is_open(app) {
        return Some(Diagnostic(app.status.as_str().into()));
    }
    if app.host_tasks.is_open() {
        if let Some(message) = join_messages(host_tasks::diagnostics(app)) {
            return Some(Diagnostic(message));
        }
    } else if let Some(hosts::HostPicker::HostError(_, error)) = &app.host_picker {
        return Some(FeedbackMessage::InlineDiagnostic(error));
    } else if let Some(hosts::HostPicker::Advanced(form)) = &app.host_picker
        && let Some(error) = &form.error
    {
        return Some(FeedbackMessage::InlineDiagnostic(error));
    } else if app.host_picker.is_none() {
        if app.login.is_some() {
            if let Some(message) = join_messages(login::diagnostics(app)) {
                return Some(Diagnostic(message));
            }
        } else if app.im_setup.is_some() {
            if let Some(message) = join_messages(im_setup::diagnostics(app)) {
                return Some(Diagnostic(message));
            }
        } else if let Some(picker) = &app.mcp_picker {
            if let Some(message) = picker.diagnostic() {
                return Some(Diagnostic(message.into()));
            }
        } else if let Some(message) =
            join_messages(crate::widgets::overlays::model_picker_diagnostics(app))
        {
            return Some(Diagnostic(message));
        }
    }
    if rows.side_question.is_some()
        && let Some(question) = app.shown_side_question()
        && let crate::SideQuestionStatus::Failed(error) = &question.status
    {
        return Some(Diagnostic(error.as_str().into()));
    }
    if !rows.agent_diagnostics.is_empty() {
        return Some(Diagnostic(rows.agent_diagnostics.as_str().into()));
    }
    Some(FeedbackMessage::Status(&app.status))
}

fn copy_binding(app: &App) -> String {
    let keymap = app.keymap.current();
    let binding = keymap.display_keys(keymap::MESSAGE_COPY);
    if binding.is_empty() {
        keymap.display_keys(keymap::INPUT_COPY)
    } else {
        binding
    }
}

pub(crate) fn inline_selection_hint(app: &App) -> String {
    if app.feedback_focused {
        let binding = copy_binding(app);
        if binding.is_empty() {
            "Error selected".to_owned()
        } else {
            format!("{binding} copy error")
        }
    } else {
        let binding = app.keymap.current().display_keys(keymap::FOCUS_FEEDBACK);
        if binding.is_empty() {
            "Click error to select".to_owned()
        } else {
            format!("{binding} select error")
        }
    }
}

/// Paint one shared focus control and keep the full text independently of terminal width.
pub(crate) fn draw(
    frame: &mut Frame<'_>,
    app: &App,
    tab_id: usize,
    rows: &DrawnRows,
) -> Option<FeedbackHit> {
    let message = current_message(app, rows)?;
    let (message, inline_area, show_control) = match &message {
        FeedbackMessage::Diagnostic(text) => (text.as_ref(), None, true),
        FeedbackMessage::InlineDiagnostic(text) => (*text, rows.inline_feedback_area, true),
        FeedbackMessage::Status(text) => (*text, None, app.feedback_focused),
    };
    let message = sanitize_terminal_text(message);
    let bounds = crate::draw::frame_viewport(frame.area());
    if message.trim().is_empty() {
        return None;
    }
    if let Some(area) = inline_area {
        if app.feedback_focused {
            frame
                .buffer_mut()
                .set_style(area, Style::default().add_modifier(Modifier::REVERSED));
        }
        return Some(FeedbackHit {
            tab_id,
            area,
            text: message,
        });
    }
    // Progress updates change with each model turn. Keep them available by keyboard without
    // drawing a control that appears and disappears as the status changes.
    if !show_control || bounds.height < 2 || app.flash.is_some() {
        return Some(FeedbackHit {
            tab_id,
            area: Rect::default(),
            text: message,
        });
    }

    let (binding, action) = if app.feedback_focused {
        (copy_binding(app), "copy message")
    } else {
        (
            app.keymap.current().display_keys(keymap::FOCUS_FEEDBACK),
            "focus message",
        )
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

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;

    #[test]
    fn progress_does_not_show_a_focus_control_between_model_turns() {
        crate::widgets::init_test_theme();
        let mut app = App::new("test", None, "test", String::new(), None);
        let mut rows = DrawnRows::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();

        for status in ["", "Running tool: bash", "", "Turn 2 complete"] {
            app.status = status.to_owned();
            terminal
                .draw(|frame| match draw(frame, &app, 0, &rows) {
                    Some(hit) => {
                        assert_eq!(hit.text, status);
                        assert!(hit.area.is_empty());
                    }
                    None => assert!(status.is_empty()),
                })
                .unwrap();
        }

        app.feedback_focused = true;
        terminal
            .draw(|frame| {
                let hit = draw(frame, &app, 0, &rows).unwrap();
                assert_eq!(hit.text, "Turn 2 complete");
                assert!(!hit.area.is_empty());
            })
            .unwrap();

        app.feedback_focused = false;
        rows.agent_diagnostics = "Full diagnostic".to_owned();
        terminal
            .draw(|frame| {
                let hit = draw(frame, &app, 0, &rows).unwrap();
                assert_eq!(hit.text, "Full diagnostic");
                assert!(!hit.area.is_empty());
            })
            .unwrap();
    }
}
