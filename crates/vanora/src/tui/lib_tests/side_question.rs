//! `/btw`: asking a side question, its answer arriving, closing the card, scrolling a long
//! answer from the keyboard, and reopening earlier questions from the history.

use super::*;
use crate::tui::slash_commands::{CommandContext, PromptSubmission, SubmissionOutcome};

fn answer(question: &str, text: &str) -> crate::runtime::SideAnswer {
    crate::runtime::SideAnswer {
        question: question.to_owned(),
        text: text.to_owned(),
        usage: None,
        provider: "openai".to_owned(),
        model: "gpt-5".to_owned(),
    }
}

/// An app whose history holds `questions`, each answered with `text`, the last one shown.
fn app_with_answers(questions: &[&str], text: &str) -> App {
    let mut app = test_app();
    for question in questions {
        let (id, _) = app.open_side_question(question);
        app.push_side_question_text(id, text);
        app.finish_side_question(id, Ok(Some(answer(question, text))));
    }
    app
}

#[test]
fn btw_needs_a_question_and_a_ready_session() {
    let mut app = test_app();
    let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();

    app.set_prompt("/btw".to_owned());
    assert!(
        !handle_tui_btw_command(&mut app, 1, &setting_tx, &event_tx, "/btw", "  "),
        "with no question asked yet the dispatcher names what /btw takes"
    );
    assert_eq!(app.prompt, "/btw");

    app.set_prompt("/btw why?".to_owned());
    assert!(handle_tui_btw_command(
        &mut app,
        1,
        &setting_tx,
        &event_tx,
        "/btw why?",
        "why?"
    ));
    assert_eq!(
        app.status,
        "/btw is not ready yet: the session is still starting"
    );
    assert!(app.side_questions.is_empty());
    assert!(app.prompt.is_empty(), "the command leaves the editor");
}

#[tokio::test]
async fn a_remote_session_does_not_offer_btw() {
    let mut tabs = [test_tab(1)];
    tabs[0].app.state = RunState::Running;
    tabs[0].app.remote_access = Some(RemoteAccess::Owner);
    let mut mode = SessionMode::Remote(Box::new(RemoteSessionMode {
        host: None,
        client: RemoteServerClient::new("http://127.0.0.1:1", "test").unwrap(),
        access: RemoteAccess::Owner,
        model_catalog: Default::default(),
        keymap: keymap::KeymapCell::new(None),
    }));
    let (event_tx, _) = mpsc::unbounded_channel();
    let mut sync_id = 1;
    tabs[0].app.set_prompt("/btw why?".to_owned());
    let outcome = PromptSubmission::new("/btw why?".to_owned()).dispatch(CommandContext {
        tabs: &mut tabs,
        active_tab: 0,
        mode: &mut mode,
        event_tx: &event_tx,
        next_tab_id: &mut 2,
        next_agent_setting_sync_id: &mut sync_id,
    });
    assert_eq!(outcome, SubmissionOutcome::Blocked);
    assert_eq!(tabs[0].app.status, "/btw is available in local sessions");
}

#[test]
fn the_answer_streams_in_and_a_replaced_question_drops_its_late_text() {
    let mut app = test_app();
    let (first, _) = app.open_side_question("one");
    let (second, _) = app.open_side_question("two");
    for (id, text) in [
        (first, "stale "),
        (second, "It reads "),
        (second, "the config."),
    ] {
        app.handle_worker_event(UiEvent::SideQuestionText {
            id,
            text: text.to_owned(),
        });
    }
    app.handle_worker_event(UiEvent::SideQuestionFinished {
        id: second,
        result: Ok(Some(answer("two", "It reads the config."))),
    });
    let question = app.shown_side_question().expect("the card stays open");
    assert_eq!(question.question, "two");
    assert_eq!(question.answer, "It reads the config.");
    assert_eq!(
        question.status,
        SideQuestionStatus::Answered {
            tokens: None,
            cost: None
        }
    );
    assert_eq!(
        app.side_questions.len(),
        1,
        "the stopped first question left"
    );
}

#[test]
fn esc_closes_the_card_before_it_interrupts_the_run() {
    let mut app = test_app();
    app.state = RunState::Running;
    let (_, cancellation) = app.open_side_question("what are you waiting on?");
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let working_row = |app: &App| {
        line_text(&crate::tui::widgets::status_line::working_row(
            app,
            100,
            Instant::now(),
        ))
    };
    assert!(
        working_row(&app).contains("esc to close btw"),
        "the working row names what Esc does now: {}",
        working_row(&app)
    );

    assert!(matches!(handle_key(&mut app, esc, 80), Action::None));
    assert!(app.shown_side_question().is_none());
    assert!(cancellation.is_cancelled(), "closing stops the answer");
    assert_eq!(app.status, "Closed side question");
    assert!(working_row(&app).contains("esc to interrupt"));

    assert!(
        matches!(handle_key(&mut app, esc, 80), Action::Cancel),
        "the next Esc interrupts the agent"
    );
}

#[test]
fn the_page_keys_scroll_a_long_answer_and_leave_a_short_one_to_the_transcript() {
    init_test_theme();
    let tabs = vec![crate::tui::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let long = (1..=40)
        .map(|row| format!("row {row}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut app = app_with_answers(&["list them"], &long);
    let id = app.shown_side_question().unwrap().id;
    assert!(app.reopen_side_question(id), "an answer reopens at its top");
    let (rows, _) = draw_rows(&app, &tabs, 80, 24);
    assert!(rows.iter().any(|row| row.contains("   row 1")), "{rows:?}");
    let page_up = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);
    let page_down = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);

    assert!(matches!(handle_key(&mut app, page_down, 80), Action::None));
    let scrolled = app.shown_side_question().unwrap().scroll;
    assert!(
        scrolled.is_some_and(|scroll| scroll > 0),
        "PageDown pages the card: {scrolled:?}"
    );
    assert_eq!(
        app.scroll_from_bottom, 0,
        "the transcript stays where it was"
    );
    let (rows, _) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        !rows.iter().any(|row| row.ends_with("   row 1")),
        "{rows:?}"
    );
    handle_key(&mut app, page_up, 80);
    assert_eq!(app.shown_side_question().unwrap().scroll, Some(0));

    // A card whose answer fits leaves the page keys to the transcript.
    let mut short = scrollable_app();
    let (id, _) = short.open_side_question("short");
    short.push_side_question_text(id, "Yes.");
    short.finish_side_question(id, Ok(Some(answer("short", "Yes."))));
    let (_, drawn) = draw_rows(&short, &tabs, 80, 24);
    short.document_rows = drawn.document_rows;
    short.transcript_rows = drawn.painted_rows;
    assert_eq!(short.side_question_page(), None);
    let before = short.scroll_from_bottom;
    handle_key(&mut short, page_up, 80);
    assert!(
        short.scroll_from_bottom > before,
        "PageUp pages the transcript"
    );
}

#[test]
fn btw_alone_lists_the_earlier_questions_and_reopens_the_one_picked() {
    init_test_theme();
    let mut app = app_with_answers(&["first?", "second?", "third?"], "An answer.");
    assert!(app.close_side_question());
    let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();

    app.set_prompt("/btw".to_owned());
    assert!(handle_tui_btw_command(
        &mut app,
        1,
        &setting_tx,
        &event_tx,
        "/btw",
        ""
    ));
    assert!(app.prompt.is_empty());
    assert_eq!(
        app.side_question_picker
            .as_ref()
            .map(|picker| picker.selected),
        Some(0),
        "the list opens on the newest"
    );
    assert!(
        app.status.contains("3 asked"),
        "{status}",
        status = app.status
    );

    let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    handle_key(&mut app, down, 80);
    handle_key(&mut app, down, 80);
    handle_key(&mut app, down, 80);
    assert_eq!(
        app.side_question_picker
            .as_ref()
            .map(|picker| picker.selected),
        Some(2),
        "the selection stops at the oldest"
    );
    assert!(matches!(handle_key(&mut app, enter, 80), Action::None));
    assert!(app.side_question_picker.is_none());
    assert_eq!(
        app.shown_side_question()
            .map(|question| question.question.as_str()),
        Some("first?")
    );

    // Reopened, the list starts on the question the card shows; Esc leaves it as it was.
    assert!(app.open_side_question_picker());
    assert_eq!(
        app.side_question_picker
            .as_ref()
            .map(|picker| picker.selected),
        Some(2)
    );
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    handle_key(&mut app, esc, 80);
    assert!(app.side_question_picker.is_none());
    assert_eq!(
        app.shown_side_question()
            .map(|question| question.question.as_str()),
        Some("first?")
    );
}

#[test]
fn a_tab_takes_the_side_questions_its_session_kept() {
    let record = |question: &str| crate::runtime::SideQuestionRecord {
        question: question.to_owned(),
        answer: format!("About {question}"),
        usage: None,
        recorded_at_ms: 1,
    };
    let mut app = test_app();
    app.handle_worker_event(UiEvent::SideQuestionHistory {
        session: Some("one".to_owned()),
        records: vec![record("kept first"), record("kept second")],
    });
    assert_eq!(app.side_questions.len(), 2);
    assert!(
        app.shown_side_question().is_none(),
        "kept questions wait in the list"
    );
    assert_eq!(app.side_questions[1].answer, "About kept second");

    // The same session's later reports leave the tab's newer history alone.
    let (id, _) = app.open_side_question("asked here");
    app.handle_worker_event(UiEvent::SideQuestionHistory {
        session: Some("one".to_owned()),
        records: vec![record("kept first")],
    });
    assert_eq!(app.side_questions.len(), 3);
    assert_eq!(
        app.shown_side_question().map(|question| question.id),
        Some(id)
    );

    // Another session replaces it, stopping a question still being answered.
    let cancellation = app.shown_side_question().unwrap().cancellation.clone();
    app.handle_worker_event(UiEvent::SideQuestionHistory {
        session: Some("two".to_owned()),
        records: vec![record("other session")],
    });
    assert!(cancellation.is_cancelled());
    assert_eq!(app.side_questions.len(), 1);
    assert_eq!(app.side_questions[0].question, "other session");
    assert!(app.shown_side_question().is_none());
}
