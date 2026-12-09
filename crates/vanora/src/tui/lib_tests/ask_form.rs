//! `ask` forms: walking the questions from the keyboard, keeping drafts across questions and
//! across interruptions, and the panel that shows them, for blocking and non-blocking asks.

use super::*;
use crate::runtime::{AskAnswer, AskOption, AskQuestion};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        assert!(matches!(
            handle_key(app, key(KeyCode::Char(ch)), 80),
            Action::None
        ));
    }
}

fn option(label: &str, description: Option<&str>) -> AskOption {
    AskOption {
        label: label.to_owned(),
        description: description.map(str::to_owned),
    }
}

fn form() -> InteractionKind {
    InteractionKind::ask(vec![
        AskQuestion {
            question: "Which database should the service use?".to_owned(),
            header: Some("Database".to_owned()),
            options: vec![
                option("Postgres", Some("Recommended: the ops team runs it")),
                option("SQLite", Some("Zero setup")),
            ],
            multi_select: false,
        },
        AskQuestion {
            question: "Which features ship first?".to_owned(),
            header: Some("Features".to_owned()),
            options: vec![
                option("Auth", None),
                option("Audit log", None),
                option("Webhooks", None),
            ],
            multi_select: true,
        },
        AskQuestion::free_text("Anything else?"),
    ])
}

fn asking(app: &mut App, id: u64, kind: InteractionKind, deferred: bool) {
    app.handle_worker_event(UiEvent::Interaction(UiInteractionRequest::Remote {
        id,
        kind,
        deferred,
    }));
}

fn row_texts(rows: &[Line<'static>]) -> Vec<String> {
    rows.iter()
        .map(|row| row.spans.iter().map(|span| span.content.as_ref()).collect())
        .collect()
}

#[test]
fn a_form_walks_its_questions_and_sends_every_answer() {
    for deferred in [false, true] {
        let mut app = test_app();
        app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
        asking(&mut app, 7, form(), deferred);
        assert_eq!(app.state, RunState::AwaitingInteraction);
        assert_eq!(app.ask_form.current, 0);

        // The highlight answers a single-choice question; Enter moves on.
        handle_key(&mut app, key(KeyCode::Down), 80);
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Enter), 80),
            Action::None
        ));
        assert_eq!(app.ask_form.current, 1);

        // Space checks options of a multi-select question.
        handle_key(&mut app, key(KeyCode::Char(' ')), 80);
        handle_key(&mut app, key(KeyCode::Down), 80);
        handle_key(&mut app, key(KeyCode::Down), 80);
        handle_key(&mut app, key(KeyCode::Char(' ')), 80);
        handle_key(&mut app, key(KeyCode::Enter), 80);
        assert_eq!(app.ask_form.current, 2);

        // A free-text question needs words.
        handle_key(&mut app, key(KeyCode::Enter), 80);
        assert_eq!(app.status, "Type an answer");
        assert_eq!(app.ask_form.current, 2);

        // Tab and Shift+Tab move between questions without losing a draft.
        type_text(&mut app, "ship it");
        handle_key(&mut app, key(KeyCode::BackTab), 80);
        assert_eq!(app.ask_form.current, 1);
        assert!(app.interaction_input.is_empty());
        assert_eq!(app.ask_form.draft(1).checked, vec![0, 2]);
        handle_key(&mut app, key(KeyCode::Tab), 80);
        assert_eq!(app.ask_form.current, 2);
        assert_eq!(app.interaction_input, "ship it");

        let Action::Respond(response) = handle_key(&mut app, key(KeyCode::Enter), 80) else {
            panic!("the last answer sends the form");
        };
        assert_eq!(
            response,
            InteractionResponse::Answers(vec![
                AskAnswer::option("SQLite"),
                AskAnswer {
                    selected: vec!["Auth".to_owned(), "Webhooks".to_owned()],
                    text: None,
                },
                AskAnswer::text("ship it"),
            ]),
            "deferred: {deferred}"
        );
        let reply = app.respond_to_interaction(response).expect("remote reply");
        assert_eq!(reply.id, 7);
        assert!(matches!(reply.response, InteractionResponse::Answers(_)));
    }
}

#[test]
fn confirming_out_of_order_sends_once_every_question_has_an_answer() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(&mut app, 3, form(), false);
    handle_key(&mut app, key(KeyCode::BackTab), 80);
    assert_eq!(app.ask_form.current, 2);
    type_text(&mut app, "later");
    handle_key(&mut app, key(KeyCode::Enter), 80);
    // Enter moved on to the first question still waiting.
    assert_eq!(app.ask_form.current, 0);
    handle_key(&mut app, key(KeyCode::Enter), 80);
    assert_eq!(app.ask_form.current, 1);
    // Enter with nothing checked takes the highlighted option.
    handle_key(&mut app, key(KeyCode::Down), 80);
    let Action::Respond(InteractionResponse::Answers(answers)) =
        handle_key(&mut app, key(KeyCode::Enter), 80)
    else {
        panic!("every question has an answer");
    };
    assert_eq!(
        answers,
        vec![
            AskAnswer::option("Postgres"),
            AskAnswer::option("Audit log"),
            AskAnswer::text("later"),
        ]
    );
}

#[test]
fn a_blocking_prompt_does_not_lose_a_waiting_answer_draft() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(&mut app, 21, form(), true);
    handle_key(&mut app, key(KeyCode::Enter), 80);
    handle_key(&mut app, key(KeyCode::Char(' ')), 80);
    type_text(&mut app, "and metrics");

    // A permission prompt from the turn that kept working jumps ahead of the question.
    asking(
        &mut app,
        22,
        InteractionKind::Permission {
            tool_name: "bash".to_owned(),
            input: serde_json::json!({"command": "cargo test"}),
            reason: None,
            prefix_rule: None,
            requested_by: None,
            owner_only: false,
        },
        false,
    );
    assert!(matches!(
        app.current_interaction().map(UiInteractionRequest::kind),
        Some(InteractionKind::Permission { .. })
    ));
    assert!(app.interaction_input.is_empty());
    assert_eq!(app.interaction_choice, 0);
    let reply = app
        .respond_to_interaction(InteractionResponse::Permission(
            PermissionDecision::AllowOnce,
        ))
        .expect("permission reply");
    assert_eq!(reply.id, 22);

    // The question comes back where the reader left it.
    assert_eq!(app.state, RunState::AwaitingInteraction);
    assert_eq!(app.ask_form.current, 1);
    assert_eq!(app.interaction_input, "and metrics");
    assert!(app.ask_form.draft(0).confirmed);
    assert_eq!(app.ask_form.draft(1).checked, vec![0]);
}

#[test]
fn a_non_blocking_form_keeps_its_drafts_after_the_turn_ends() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(&mut app, 30, form(), true);
    handle_key(&mut app, key(KeyCode::Enter), 80);
    type_text(&mut app, "all of them");
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentEnd));
    app.handle_worker_event(UiEvent::PromptFinished { error: None });

    assert_eq!(app.state, RunState::AwaitingInteraction);
    assert_eq!(app.ask_form.current, 1);
    assert_eq!(app.interaction_input, "all of them");
    handle_key(&mut app, key(KeyCode::Enter), 80);
    type_text(&mut app, "no");
    let Action::Respond(response) = handle_key(&mut app, key(KeyCode::Enter), 80) else {
        panic!("the form is complete");
    };
    let reply = app.respond_to_interaction(response).expect("remote reply");
    assert_eq!(reply.id, 30);
    assert_eq!(
        reply.response,
        InteractionResponse::Answers(vec![
            AskAnswer::option("Postgres"),
            AskAnswer::text("all of them"),
            AskAnswer::text("no"),
        ])
    );
    // The agent is idle, so answering a non-blocking question returns to the editor.
    assert_eq!(app.state, RunState::Editing);
}

#[test]
fn esc_dismisses_a_non_blocking_question_and_cancels_a_blocking_one() {
    // Idle: nothing runs, so Esc may not leave the tab waiting on a cancellation.
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(&mut app, 60, form(), true);
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentEnd));
    app.handle_worker_event(UiEvent::PromptFinished { error: None });
    assert_eq!(app.state, RunState::AwaitingInteraction);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Esc), 80),
        Action::None
    ));
    assert!(app.pending_interactions.is_empty());
    assert_eq!(app.state, RunState::Editing);
    assert_eq!(app.status, "Question dismissed · the agent gets no answer");

    // Working: the first Esc dismisses the question and leaves the turn alone; the next one
    // interrupts the turn.
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(&mut app, 61, form(), true);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Esc), 80),
        Action::None
    ));
    assert!(app.pending_interactions.is_empty());
    assert_eq!(app.state, RunState::Running);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Esc), 80),
        Action::Cancel
    ));

    // A blocking question holds the turn, so Esc cancels it.
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(&mut app, 63, form(), false);
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Esc), 80),
        Action::Cancel
    ));
}

fn deferred_answer_text() -> String {
    let questions = form().questions().unwrap().into_owned();
    crate::protocol::ask::deferred_answer_message(
        7,
        &questions,
        &[
            AskAnswer::option("SQLite"),
            AskAnswer {
                selected: vec!["Auth".to_owned()],
                text: Some("and metrics".to_owned()),
            },
            AskAnswer::text("ship it"),
        ],
    )
}

#[test]
fn non_blocking_answers_show_as_the_readers_message_when_the_agent_reads_them() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: serde_json::json!({"role": "user", "content": deferred_answer_text()}),
    });
    let text = &app.transcript.text;
    assert!(text.contains("*Answered the agent's questions*"), "{text}");
    assert!(
        text.contains("- Which database should the service use? → SQLite"),
        "{text}"
    );
    assert!(
        text.contains("- Which features ship first? → Auth; in their own words: and metrics"),
        "{text}"
    );
    assert!(!text.contains("questionId"), "{text}");

    // A bare `MessageEnd` without `MessageStart` (such as `!bash` result persistence) is not
    // painted as a user message band.
    let before = app.transcript.text.clone();
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "Ran `ls`"}]
        }),
    });
    assert_eq!(app.transcript.text, before);
}

#[test]
fn non_blocking_answers_replay_as_the_readers_message() {
    let user = crate::runtime::SessionEntry {
        id: crate::runtime::EntryId::new(),
        parent_id: None,
        created_at_ms: 1,
        kind: "message".to_owned(),
        data: serde_json::json!({"type": "user", "payload": deferred_answer_text()}),
    };
    let snapshot = crate::runtime::SessionSnapshot {
        id: crate::runtime::SessionId::new(),
        created_at_ms: 0,
        metadata: crate::runtime::SessionMetadata::empty(),
        active_leaf: Some(user.id),
        entries: vec![user],
    };
    let transcript = transcript_from_snapshot(&snapshot).unwrap();
    assert!(
        transcript.text.contains("*Answered the agent's questions*"),
        "{}",
        transcript.text
    );
    assert!(transcript.text.contains("- Anything else? → ship it"));
    assert!(!transcript.text.contains("questionId"));
}

#[test]
fn pasted_custom_answer_submits_without_the_highlighted_suggestion() {
    for clipboard in [false, true] {
        let mut app = test_app();
        let question = AskQuestion {
            question: "Which database?".to_owned(),
            header: None,
            options: vec![option("Postgres", None), option("SQLite", None)],
            multi_select: false,
        };
        asking(&mut app, 80, InteractionKind::ask(vec![question]), false);
        handle_key(&mut app, key(KeyCode::Down), 80);
        assert_eq!(app.interaction_choice, 1);
        let answer = "自建\r\n数据库";
        if clipboard {
            let target = clipboard_paste_target(&app).unwrap();
            apply_clipboard_paste(&mut app, target, ClipboardPayload::Text(answer.to_owned()));
        } else {
            route_bracketed_paste(&mut app, answer);
        }
        assert_eq!(app.interaction_choice, 2);
        assert_eq!(app.interaction_cursor, 6);
        let Action::Respond(response) = handle_key(&mut app, key(KeyCode::Enter), 80) else {
            panic!("pasting an answer must allow submission");
        };
        assert_eq!(
            response,
            InteractionResponse::Answers(vec![AskAnswer::text("自建\n数据库")])
        );
    }
}

#[test]
fn pending_clipboard_answer_stays_with_its_original_question() {
    let mut app = test_app();
    asking(&mut app, 80, form(), false);
    let target = clipboard_paste_target(&app).unwrap();
    handle_key(&mut app, key(KeyCode::Tab), 80);
    apply_clipboard_paste(
        &mut app,
        target.clone(),
        ClipboardPayload::Text("first answer".to_owned()),
    );
    assert!(app.interaction_input.is_empty());

    app.handle_worker_event(UiEvent::RemoteInteractionResolved(80));
    asking(&mut app, 81, form(), false);
    assert_eq!(app.ask_form.current, 0);
    apply_clipboard_paste(
        &mut app,
        target,
        ClipboardPayload::Text("first answer".to_owned()),
    );
    assert!(app.interaction_input.is_empty());
}

#[test]
fn every_question_takes_an_answer_in_the_readers_own_words() {
    for deferred in [false, true] {
        let mut app = test_app();
        app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
        asking(&mut app, 80, form(), deferred);

        // The own-answer row follows the options; with nothing typed, it asks for words.
        for _ in 0..5 {
            handle_key(&mut app, key(KeyCode::Down), 80);
        }
        assert_eq!(
            app.interaction_choice, 2,
            "the highlight stops on the own-answer row"
        );
        handle_key(&mut app, key(KeyCode::Enter), 80);
        assert_eq!(app.status, "Type an answer");
        assert_eq!(app.ask_form.current, 0);
        type_text(&mut app, "MySQL");
        handle_key(&mut app, key(KeyCode::Enter), 80);

        // A multi-select question takes words alone, and Space on its own row types a space.
        for _ in 0..3 {
            handle_key(&mut app, key(KeyCode::Down), 80);
        }
        handle_key(&mut app, key(KeyCode::Enter), 80);
        assert_eq!(app.status, "Check an option or type an answer");
        type_text(&mut app, "billing");
        handle_key(&mut app, key(KeyCode::Enter), 80);

        type_text(&mut app, "nothing else");
        let Action::Respond(response) = handle_key(&mut app, key(KeyCode::Enter), 80) else {
            panic!("every question has an answer");
        };
        assert_eq!(
            response,
            InteractionResponse::Answers(vec![
                AskAnswer::text("MySQL"),
                AskAnswer::text("billing"),
                AskAnswer::text("nothing else"),
            ]),
            "deferred: {deferred}"
        );
    }
}

#[test]
fn options_and_the_readers_own_words_answer_together() {
    for deferred in [false, true] {
        let mut app = test_app();
        app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
        asking(&mut app, 90, form(), deferred);

        // Single choice: typing moves to the own-answer row, and ↑ returns to the options with
        // the words kept, so the highlighted option and the words answer together.
        handle_key(&mut app, key(KeyCode::Down), 80);
        type_text(&mut app, "on a large disk");
        assert_eq!(app.interaction_choice, 2);
        handle_key(&mut app, key(KeyCode::Up), 80);
        assert_eq!(app.interaction_choice, 1);
        assert_eq!(app.interaction_input, "on a large disk");
        handle_key(&mut app, key(KeyCode::Enter), 80);

        // Multi-select: check an option, type, then go back up and check another; Space types
        // only on the own-answer row.
        handle_key(&mut app, key(KeyCode::Char(' ')), 80);
        type_text(&mut app, "and exports");
        handle_key(&mut app, key(KeyCode::Up), 80);
        handle_key(&mut app, key(KeyCode::Char(' ')), 80);
        assert_eq!(app.ask_form.draft(1).checked, vec![0, 2]);
        assert_eq!(app.interaction_input, "and exports");
        handle_key(&mut app, key(KeyCode::Enter), 80);

        type_text(&mut app, "no");
        let Action::Respond(response) = handle_key(&mut app, key(KeyCode::Enter), 80) else {
            panic!("every question has an answer");
        };
        assert_eq!(
            response,
            InteractionResponse::Answers(vec![
                AskAnswer {
                    selected: vec!["SQLite".to_owned()],
                    text: Some("on a large disk".to_owned()),
                },
                AskAnswer {
                    selected: vec!["Auth".to_owned(), "Webhooks".to_owned()],
                    text: Some("and exports".to_owned()),
                },
                AskAnswer::text("no"),
            ]),
            "deferred: {deferred}"
        );
    }
}

#[test]
fn the_panel_shows_picked_options_beside_the_readers_words() {
    init_test_theme();
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(&mut app, 91, form(), false);
    type_text(&mut app, "on a large disk");
    handle_key(&mut app, key(KeyCode::Up), 80);
    let rows = row_texts(&widgets::composer::interaction_banner(&app, 100, 40));
    assert!(
        rows.iter().any(|row| row.contains("❯ 2 SQLite")),
        "{rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("  + on a large disk")),
        "{rows:#?}"
    );
    let compact = row_texts(&widgets::composer::interaction_banner(&app, 100, 3));
    assert!(compact[0].contains("❯ SQLite + your words"), "{compact:#?}");

    handle_key(&mut app, key(KeyCode::Enter), 80);
    handle_key(&mut app, key(KeyCode::Char(' ')), 80);
    type_text(&mut app, "and exports");
    handle_key(&mut app, key(KeyCode::Up), 80);
    let rows = row_texts(&widgets::composer::interaction_banner(&app, 100, 40));
    assert!(
        rows.iter().any(|row| row.contains("  [x] Auth")),
        "{rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("❯ [ ] Webhooks")),
        "{rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("  [x] and exports")),
        "{rows:#?}"
    );
}

#[test]
fn the_own_answer_row_shows_what_the_reader_types() {
    init_test_theme();
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(&mut app, 81, form(), false);
    let rows = row_texts(&widgets::composer::interaction_banner(&app, 100, 40));
    assert!(
        rows.iter()
            .any(|row| row.contains("  ✎ Type your own answer")),
        "{rows:#?}"
    );
    type_text(&mut app, "MySQL");
    let rows = row_texts(&widgets::composer::interaction_banner(&app, 100, 40));
    assert!(
        rows.iter().any(|row| row.contains("❯ ✎ MySQL")),
        "{rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("  1 Postgres")),
        "typing moves the highlight off the options: {rows:#?}"
    );

    // A multi-select question checks the row once there are words; a free-text one has only it.
    handle_key(&mut app, key(KeyCode::Enter), 80);
    type_text(&mut app, "billing");
    let rows = row_texts(&widgets::composer::interaction_banner(&app, 100, 40));
    assert!(
        rows.iter().any(|row| row.contains("❯ [x] billing")),
        "{rows:#?}"
    );
    handle_key(&mut app, key(KeyCode::Enter), 80);
    let rows = row_texts(&widgets::composer::interaction_banner(&app, 100, 40));
    assert!(
        rows.iter()
            .any(|row| row.contains("❯ ✎ Type your own answer")),
        "{rows:#?}"
    );
    let compact = row_texts(&widgets::composer::interaction_banner(&app, 100, 3));
    assert!(
        compact[0].contains("(3/3) Anything else? ❯ your own answer"),
        "{compact:#?}"
    );
}

#[test]
fn answering_a_non_blocking_form_says_the_answers_were_sent() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(&mut app, 70, form(), true);
    app.respond_to_interaction(InteractionResponse::Answers(vec![
        AskAnswer::option("Postgres"),
        AskAnswer::option("Auth"),
        AskAnswer::text("no"),
    ]))
    .expect("remote reply");
    assert_eq!(
        app.status,
        "Answers sent · they show here once the agent reads them"
    );
    assert_eq!(app.state, RunState::Running);
}

#[test]
fn a_core_that_predates_forms_gets_a_typed_answer() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(
        &mut app,
        40,
        InteractionKind::Question {
            question: "Which file?".to_owned(),
            choices: vec!["src/main.rs".to_owned(), "src/lib.rs".to_owned()],
            questions: Vec::new(),
            target: None,
        },
        false,
    );
    handle_key(&mut app, key(KeyCode::Down), 80);
    let Action::Respond(response) = handle_key(&mut app, key(KeyCode::Enter), 80) else {
        panic!("a single question sends at once");
    };
    let reply = app.respond_to_interaction(response).expect("remote reply");
    assert_eq!(
        reply.response,
        InteractionResponse::Answer("src/lib.rs".to_owned())
    );
}

#[test]
fn the_panel_shows_tabs_checks_descriptions_and_the_mode() {
    init_test_theme();
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(&mut app, 50, form(), true);

    let rows = row_texts(&widgets::composer::interaction_banner(&app, 100, 40));
    let title = &rows[1];
    assert!(title.contains("?  Database  Features Q3"), "{title}");
    assert!(title.contains("agent keeps working"), "{title}");
    assert!(
        rows.iter().any(|row| row.contains("❯ 1 Postgres")),
        "{rows:#?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.contains("    Recommended: the ops team runs it")),
        "{rows:#?}"
    );
    let footer = rows.iter().rev().find(|row| row.contains("esc")).unwrap();
    assert!(
        footer.contains("tab switch · enter next · esc dismiss"),
        "{footer}"
    );

    handle_key(&mut app, key(KeyCode::Enter), 80);
    handle_key(&mut app, key(KeyCode::Down), 80);
    handle_key(&mut app, key(KeyCode::Char(' ')), 80);
    let rows = row_texts(&widgets::composer::interaction_banner(&app, 100, 40));
    assert!(rows[1].contains("✓ Database  Features  Q3"), "{}", rows[1]);
    assert!(
        rows.iter().any(|row| row.contains("  [ ] Auth")),
        "{rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("❯ [x] Audit log")),
        "{rows:#?}"
    );

    // A blocking form says nothing about the agent working on.
    let mut blocking = test_app();
    blocking.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    asking(&mut blocking, 51, form(), false);
    let rows = row_texts(&widgets::composer::interaction_banner(&blocking, 100, 40));
    assert!(!rows[1].contains("agent keeps working"), "{}", rows[1]);
    assert!(
        rows.iter().any(|row| row.contains("esc cancel")),
        "{rows:#?}"
    );

    // A short terminal gets the compact banner with the question's place.
    let compact = row_texts(&widgets::composer::interaction_banner(&blocking, 100, 3));
    assert!(
        compact[0].contains("(1/3) Which database should the service use? ❯ Postgres"),
        "{compact:#?}"
    );
    assert!(compact[1].contains("Tab switch"), "{compact:#?}");
}
