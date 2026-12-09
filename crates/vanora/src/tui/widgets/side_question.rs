//! The `/btw` card: a side question and its answer, docked above the editor while the transcript
//! keeps going above it.
//!
//! It opens on a rule the way the pinned plan does, so it reads apart from the transcript, with
//! the question in it, its place in the tab's history, and the key that closes it at its end.
//! The answer follows as markdown, indented under the rule, and a footer says it stays out of the
//! conversation, what it cost, and how to reach the earlier questions. An answer taller than the
//! card scrolls with the page keys and the wheel; while it streams, the card follows its newest
//! rows.

use ratatui::{style::Modifier, text::Line};

use crate::tui::{
    App, SideQuestion, SideQuestionStatus, display_width, format_token_count, keymap, theme,
    widgets::{
        markdown::{MarkdownLayout, markdown_lines},
        status_line::{SPINNER, truncate_right},
        text,
    },
};

/// The columns in front of an answer row, so the answer sits under the question.
const INDENT: &str = "   ";

/// The card's rows, `width` columns wide and at most `max_rows` tall; none without a side
/// question shown. A card without room for its answer keeps the rule alone.
pub(crate) fn side_question_dock(app: &App, width: usize, max_rows: usize) -> Vec<Line<'static>> {
    let Some(question) = app.shown_side_question() else {
        return Vec::new();
    };
    if width == 0 || max_rows == 0 {
        return Vec::new();
    }
    let total = app.side_questions.len();
    let position = app
        .side_questions
        .iter()
        .position(|entry| entry.id == question.id)
        .map_or(total, |index| index + 1);
    let mut rows = vec![header(
        question,
        (total > 1).then_some((position, total)),
        app.spinner_frame,
        width,
    )];
    if max_rows < 2 {
        return rows;
    }

    let body = answer_rows(question, width.saturating_sub(INDENT.len()).max(1));
    // The footer row is kept for the answer's cost and for the rows the card leaves out; the
    // body gets the rest.
    let room = max_rows - 1;
    let answered = matches!(question.status, SideQuestionStatus::Answered { .. });
    let fits = body.len() + usize::from(answered) <= room;
    let body_room = if fits { body.len() } else { room - 1 };
    let max_scroll = body.len().saturating_sub(body_room);
    question.max_scroll.set(max_scroll);
    question.page_rows.set(body_room);
    let start = question.scroll.unwrap_or(max_scroll).min(max_scroll);
    for row in body.iter().skip(start).take(body_room) {
        let mut spans = vec![text::plain(INDENT)];
        spans.extend(row.spans.iter().cloned());
        rows.push(text::line(spans));
    }

    let above = start;
    let below = body.len().saturating_sub(start + body_room);
    let mut notes = Vec::new();
    if above > 0 {
        notes.push(format!("↑ {above} more"));
    }
    if below > 0 {
        notes.push(format!("↓ {below} more"));
    }
    if above + below > 0 {
        let keymap = app.keymap.current();
        let page = |action| {
            keymap
                .action_keys(action)
                .first()
                .map(|key| key.to_lowercase())
        };
        notes.push(
            match (
                page(keymap::ALT_SCREEN_PAGE_UP),
                page(keymap::ALT_SCREEN_PAGE_DOWN),
            ) {
                (Some(up), Some(down)) => format!("{up}/{down} or wheel to scroll"),
                _ => "wheel to scroll".to_owned(),
            },
        );
    }
    if let SideQuestionStatus::Answered { tokens, cost } = &question.status {
        notes.push("not added to the conversation".to_owned());
        if let Some(tokens) = tokens {
            notes.push(format!("{} tokens", format_token_count(*tokens)));
        }
        if let Some(cost) = cost.filter(|cost| *cost > 0.0) {
            notes.push(format!("${cost:.3}"));
        }
        if total > 1 {
            notes.push(format!("/btw lists all {total}"));
        }
    }
    if !notes.is_empty() && rows.len() < max_rows {
        rows.push(text::line(vec![
            text::plain(INDENT),
            text::span(theme::fg("dim"), format!("↳ {}", notes.join(" · "))),
        ]));
    }
    rows
}

/// The rule that opens the card: a spinner while the answer is coming, `btw` with the question's
/// place in a history of more than one, the question, and the key that closes the card at its
/// right end.
fn header(
    question: &SideQuestion,
    place: Option<(usize, usize)>,
    spinner_frame: usize,
    width: usize,
) -> Line<'static> {
    let rule = theme::fg("border");
    let mut spans = vec![text::span(rule, "── ")];
    match question.status {
        SideQuestionStatus::Asking => spans.push(text::span(
            theme::fg("accent"),
            format!("{} ", SPINNER[spinner_frame % SPINNER.len()]),
        )),
        SideQuestionStatus::Failed(_) => spans.push(text::span(theme::fg("error"), "✗ ")),
        SideQuestionStatus::Answered { .. } => {}
    }
    spans.push(text::span(
        theme::fg("accent").add_modifier(Modifier::BOLD),
        "btw",
    ));
    if let Some((position, total)) = place {
        spans.push(text::span(
            theme::fg("muted"),
            format!(" {position}/{total}"),
        ));
    }
    let hint = " esc close ";
    let used = text::line_width(&text::line(spans.clone()));
    // The question takes what the rule, the hint and their separators leave, and the hint goes
    // first when the row cannot hold both.
    let room = width.saturating_sub(used + display_width(hint) + 5);
    let hint = if room >= 8 { hint } else { "" };
    let room = width.saturating_sub(used + display_width(hint) + 5);
    if room > 0 {
        spans.push(text::span(theme::fg("dim"), " · "));
        spans.push(text::span(
            theme::fg("text"),
            truncate_right(&question.question, room),
        ));
    }
    spans.push(text::plain(" "));
    let used = text::line_width(&text::line(spans.clone()));
    let fill = width.saturating_sub(used + display_width(hint) + usize::from(!hint.is_empty()));
    spans.push(text::span(rule, "─".repeat(fill)));
    if !hint.is_empty() {
        spans.push(text::span(theme::fg("dim"), hint));
        spans.push(text::span(rule, "─"));
    }
    text::line(spans)
}

/// The answer's rows at `width`: the markdown written so far, a note while nothing has arrived,
/// and the error a failed question ended on.
fn answer_rows(question: &SideQuestion, width: usize) -> Vec<Line<'static>> {
    let answer = crate::tui::sanitize_terminal_text(&question.answer.replace('\t', "    "));
    let mut rows = if answer.trim().is_empty() {
        Vec::new()
    } else {
        let mut layout = MarkdownLayout::default();
        let mut rows = markdown_lines(answer.trim_end(), &mut layout, width).lines;
        while rows.last().is_some_and(|row| text::line_width(row) == 0) {
            rows.pop();
        }
        rows
    };
    match &question.status {
        SideQuestionStatus::Asking if rows.is_empty() => {
            rows.push(text::line(vec![text::span(
                theme::fg("dim").add_modifier(Modifier::ITALIC),
                "Thinking about the conversation…",
            )]));
        }
        SideQuestionStatus::Failed(error) => {
            for row in text::wrap_lines(
                &[text::line(vec![text::span(
                    theme::fg("error"),
                    format!(
                        "Could not answer: {}",
                        crate::tui::sanitize_single_line(error)
                    ),
                )])],
                width,
            ) {
                rows.push(row);
            }
        }
        SideQuestionStatus::Answered { .. } if rows.is_empty() => {
            rows.push(text::line(vec![text::span(
                theme::fg("muted"),
                "The model gave no answer.",
            )]));
        }
        _ => {}
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::widgets::{equivalence::test_app, init_test_theme};

    fn card(app: &App, width: usize, max_rows: usize) -> Vec<String> {
        side_question_dock(app, width, max_rows)
            .iter()
            .map(crate::tui::line_text)
            .collect()
    }

    #[test]
    fn no_side_question_shows_no_card() {
        init_test_theme();
        assert!(side_question_dock(&test_app(), 80, 8).is_empty());
    }

    #[test]
    fn an_asked_question_shows_on_the_rule_while_the_answer_comes() {
        init_test_theme();
        let mut app = test_app();
        app.open_side_question("what does the loader read first?");
        let rows = card(&app, 72, 8);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(
            rows[0].starts_with("── ⠋ btw · what does the loader read first? ─"),
            "{rows:?}"
        );
        assert!(rows[0].ends_with(" esc close ─"), "{rows:?}");
        assert_eq!(display_width(&rows[0]), 72, "the rule spans the width");
        assert_eq!(rows[1], "   Thinking about the conversation…");
    }

    #[test]
    fn an_answer_shows_as_markdown_with_what_it_cost() {
        init_test_theme();
        let mut app = test_app();
        let (id, _) = app.open_side_question("what does it read?");
        app.push_side_question_text(id, "It reads **config.toml** first.\n\nThen the defaults.");
        app.finish_side_question(
            id,
            Ok(Some(crate::runtime::SideAnswer {
                question: "what does it read?".to_owned(),
                text: String::new(),
                usage: Some(crate::runtime::ProviderUsage {
                    input_tokens: 1_150,
                    output_tokens: 50,
                    total_tokens: 1_200,
                    cost: Some(crate::runtime::ProviderUsageCost {
                        total: 0.0042,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                provider: "openai".to_owned(),
                model: "gpt-5".to_owned(),
            })),
        );
        let rows = card(&app, 72, 10);
        assert!(
            rows[0].starts_with("── btw · what does it read? "),
            "{rows:?}"
        );
        assert_eq!(rows[1], "   It reads config.toml first.");
        assert_eq!(rows[2], "   ");
        assert_eq!(rows[3], "   Then the defaults.");
        assert_eq!(
            rows.last().map(String::as_str),
            Some("   ↳ not added to the conversation · 1.2k tokens · $0.004")
        );
    }

    #[test]
    fn the_rule_names_the_question_s_place_and_the_footer_the_list() {
        init_test_theme();
        let mut app = test_app();
        for question in ["one", "two", "three"] {
            let (id, _) = app.open_side_question(question);
            app.push_side_question_text(id, "done");
            app.finish_side_question(
                id,
                Ok(Some(crate::runtime::SideAnswer {
                    question: question.to_owned(),
                    text: "done".to_owned(),
                    usage: None,
                    provider: "openai".to_owned(),
                    model: "gpt-5".to_owned(),
                })),
            );
        }
        let rows = card(&app, 72, 8);
        assert!(rows[0].starts_with("── btw 3/3 · three "), "{rows:?}");
        assert_eq!(
            rows.last().map(String::as_str),
            Some("   ↳ not added to the conversation · /btw lists all 3")
        );

        let second = app.side_questions[1].id;
        assert!(app.reopen_side_question(second));
        let rows = card(&app, 72, 8);
        assert!(rows[0].starts_with("── btw 2/3 · two "), "{rows:?}");
    }

    #[test]
    fn a_tall_answer_follows_its_newest_rows_until_the_wheel_moves_it() {
        init_test_theme();
        let mut app = test_app();
        let (id, _) = app.open_side_question("list them");
        let answer = (1..=12)
            .map(|row| format!("row {row}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        app.push_side_question_text(id, &answer);
        let rows = card(&app, 60, 6);
        assert_eq!(rows.len(), 6, "{rows:?}");
        assert_eq!(
            rows[4], "   row 12",
            "the streaming answer shows its newest rows"
        );
        assert!(
            rows[5].contains("↑ 19 more · pageup/pagedown or wheel to scroll"),
            "{rows:?}"
        );
        assert_eq!(
            app.side_question_page(),
            Some(3),
            "a page keeps a row of context"
        );

        assert!(app.scroll_side_question(-100));
        let rows = card(&app, 60, 6);
        assert_eq!(rows[1], "   row 1", "the wheel reaches the top: {rows:?}");
        assert!(rows[5].contains("↓ 19 more"), "{rows:?}");
        assert!(!app.scroll_side_question(-1), "the top holds");

        assert!(app.scroll_side_question(100));
        assert_eq!(
            app.shown_side_question().unwrap().scroll,
            None,
            "the bottom follows the answer again"
        );
    }

    #[test]
    fn closing_keeps_a_finished_question_and_drops_one_still_answering() {
        init_test_theme();
        let mut app = test_app();
        let (id, _) = app.open_side_question("why?");
        app.finish_side_question(id, Err("provider overloaded".to_owned()));
        let rows = card(&app, 60, 6);
        assert!(rows[0].starts_with("── ✗ btw · why?"), "{rows:?}");
        assert_eq!(rows[1], "   Could not answer: provider overloaded");

        assert!(app.close_side_question());
        assert!(app.shown_side_question().is_none());
        assert_eq!(
            app.side_questions.len(),
            1,
            "the failed question stays listed"
        );
        assert!(!app.close_side_question());

        let (asking, cancellation) = app.open_side_question("still going?");
        assert!(app.close_side_question());
        assert!(
            cancellation.is_cancelled(),
            "closing stops an answer still being written"
        );
        app.push_side_question_text(asking, "late");
        assert_eq!(
            app.side_questions.len(),
            1,
            "a stopped question leaves the history"
        );

        let (first, first_cancel) = app.open_side_question("one");
        let (second, _) = app.open_side_question("two");
        assert!(
            first_cancel.is_cancelled(),
            "a new question stops the one still being answered"
        );
        app.push_side_question_text(first, "stale");
        app.push_side_question_text(second, "fresh");
        assert_eq!(app.shown_side_question().unwrap().answer, "fresh");
        assert_eq!(app.side_questions.len(), 2);
    }
}
