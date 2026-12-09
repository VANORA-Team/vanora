//! Picker for resuming an existing side question.

use super::picker::{PickerBlock, PickerHint, SELECT_CURSOR, header_row, hint_row};
use crate::tui::widgets::text;
use crate::tui::{App, display_width, keymap, sanitize_single_line, theme, unix_now_ms};
use ratatui::{style::Modifier, text::Line};

/// The `/btw` list footer: walk the questions, reopen one, leave.
fn side_question_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "reopen"),
        (&[keymap::SELECT_CANCEL], "close"),
    ]
}

/// The most side questions the `/btw` list shows at once; a longer history scrolls with the
/// selection.
const SIDE_QUESTION_PICKER_ITEMS: usize = 6;

/// How long ago `elapsed_ms` was, the short way a list row says it.
fn side_question_age(elapsed_ms: u64) -> String {
    let minutes = elapsed_ms / 60_000;
    match minutes {
        0 => "just now".to_owned(),
        1..=59 => format!("{minutes}m ago"),
        60..=1_439 => format!("{}h ago", minutes / 60),
        _ => format!("{}d ago", minutes / 1_440),
    }
}

/// One side question's two rows in the `/btw` list: the question with when it was asked, then the
/// start of its answer.
fn side_question_item_rows(
    question: &crate::tui::SideQuestion,
    selected: bool,
    now_ms: u64,
    width: u16,
) -> [Line<'static>; 2] {
    let columns = usize::from(width.max(1));
    let prefix = if selected { SELECT_CURSOR } else { "  " };
    let when = match &question.status {
        crate::tui::SideQuestionStatus::Asking => "answering…".to_owned(),
        crate::tui::SideQuestionStatus::Failed(_) => "failed".to_owned(),
        crate::tui::SideQuestionStatus::Answered { .. } => {
            side_question_age(now_ms.saturating_sub(question.asked_at_ms))
        }
    };
    let room = columns.saturating_sub(display_width(prefix) + display_width(&when) + 2);
    let title = text::clip_text(&question.question, room);
    let gap = " ".repeat(
        columns
            .saturating_sub(display_width(prefix) + display_width(&title) + display_width(&when)),
    );
    let preview = question
        .answer
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(sanitize_single_line)
        .unwrap_or_default();
    let preview = format!(
        "    {}",
        text::clip_text(&preview, columns.saturating_sub(4))
    );
    if selected {
        let row = theme::style(Some("text"), Some("selectedBg"));
        let muted = theme::style(Some("muted"), Some("selectedBg"));
        [
            text::pad(
                text::line(vec![
                    text::span(row.add_modifier(Modifier::BOLD), format!("{prefix}{title}")),
                    text::span(muted, format!("{gap}{when}")),
                ]),
                width.max(1),
            ),
            text::pad(text::line(vec![text::span(muted, preview)]), width.max(1)),
        ]
    } else {
        [
            text::line(vec![
                text::plain(prefix),
                text::span(theme::fg("text"), title),
                text::plain(gap),
                text::span(theme::fg("dim"), when),
            ]),
            text::line(vec![text::span(theme::fg("muted"), preview)]),
        ]
    }
}

/// The `/btw` list: the tab's side questions newest first, a window of them around the selection
/// when there are more than fit.
pub(super) fn side_question_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.side_question_picker else {
        return PickerBlock::default();
    };
    let total = app.side_questions.len();
    let mut rows = PickerBlock::new([header_row(format!("Side questions · {total}"))]);
    let start = picker
        .selected
        .saturating_sub(SIDE_QUESTION_PICKER_ITEMS / 2)
        .min(total.saturating_sub(SIDE_QUESTION_PICKER_ITEMS));
    let now = unix_now_ms();
    for (index, question) in app
        .side_questions_newest_first()
        .enumerate()
        .skip(start)
        .take(SIDE_QUESTION_PICKER_ITEMS)
    {
        rows.push_item(
            side_question_item_rows(question, index == picker.selected, now, width),
            index,
            index == picker.selected,
        );
    }
    if total > SIDE_QUESTION_PICKER_ITEMS {
        let end = (start + SIDE_QUESTION_PICKER_ITEMS).min(total);
        rows.push(text::line(vec![text::span(
            theme::fg("dim"),
            format!("  {}–{end} of {total}", start + 1),
        )]));
    }
    rows.push(hint_row(app, width, &side_question_picker_hints()));
    rows
}
