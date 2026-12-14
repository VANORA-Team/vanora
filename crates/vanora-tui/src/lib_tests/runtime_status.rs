//! Run status: retries, dropped reasoning, program status, terminal events, fullscreen exit,
//! and startup checks.

use super::*;

#[test]
fn long_command_feedback_wraps_in_the_document_while_the_editor_stays_visible() {
    init_test_theme();
    let mut app = test_app();
    let draft = "Keep this draft";
    app.set_prompt(draft.to_owned());
    app.status =
        "Model switch failed\nThe provider requested a different model. Please retry with an available model."
            .to_owned();
    let (rows, drawn) = draw_rows(&app, &[], 34, 18);
    let input_row = usize::from(drawn.editor_input.unwrap().first_row);
    let output = rows[..usize::from(drawn.band.unwrap().0)]
        .iter()
        .flat_map(|row| row.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ");
    let expected = app.status.replace('\n', " ");
    assert!(output.contains(&expected), "{rows:?}");
    assert!(rows[input_row].contains(draft), "{rows:?}");
    assert_eq!(app.expanded_prompt(), draft);
}

#[test]
fn starting_a_workflow_reopens_the_sidebar_until_a_failed_launch_ends() {
    let mut app = test_app();
    app.sidebar_dismissed = true;
    app.handle_agent_event(AgentEvent::ToolCallStart {
        id: "check".to_owned(),
        name: "workflow".to_owned(),
        input: json!({"action": "status", "run_id": "run"}),
        arguments_error: None,
    });
    assert!(!subagent_sidebar_visible(&app, 120));
    app.handle_agent_event(AgentEvent::ToolCallStart {
        id: "start".to_owned(),
        name: "workflow".to_owned(),
        input: json!({"script": "return await agent('review')"}),
        arguments_error: None,
    });
    assert!(subagent_sidebar_visible(&app, 120));
    assert!(app.workflows_due(Instant::now()));

    app.handle_agent_event(AgentEvent::ToolCallEnd {
        id: "start".to_owned(),
        name: "workflow".to_owned(),
        content: "Could not start workflow".to_owned(),
        is_error: true,
        duration_ms: None,
        details: None,
    });
    assert!(!subagent_sidebar_visible(&app, 120));
    assert!(app.workflows_due(Instant::now()));
}

#[test]
fn fullscreen_exit_transcript_prints_the_tail_and_a_notice_when_it_clips() {
    init_test_theme();
    let mut app = test_app();
    app.transcript.push_str("header line\n\n");
    for line in 0..20 {
        app.transcript.push_str(&format!("history line {line}\n"));
    }
    let short = fullscreen_transcript_ansi(&app, 80);
    assert!(
        short
            .iter()
            .all(|row| !row.contains("earlier rows omitted")),
        "a transcript that fits prints no notice: {short:?}"
    );
    assert!(
        short
            .last()
            .is_some_and(|row| row.contains("history line 19"))
    );

    for line in 20..399 {
        app.transcript.push_str(&format!("history line {line}\n"));
    }
    // The last row carries no trailing newline, so no trailing blank row is trimmed and the
    // dump keeps exactly the last `FULLSCREEN_EXIT_MAX_ROWS` document rows.
    app.transcript.push_str("history line 399");
    let clipped = fullscreen_transcript_ansi(&app, 80);
    assert_eq!(
        clipped.len(),
        FULLSCREEN_EXIT_MAX_ROWS + 1,
        "the clipped transcript prints the notice plus the last rows"
    );
    assert!(
        clipped[0].starts_with('[') && clipped[0].contains("earlier rows omitted"),
        "the notice leads the dump: {:?}",
        clipped[0]
    );
    assert!(
        clipped[1..]
            .iter()
            .all(|row| !row.contains("history line 0 ")),
        "the dropped rows are the oldest ones"
    );
    assert!(
        clipped
            .last()
            .is_some_and(|row| row.contains("history line 399"))
    );
}

/// A key press the input handlers apply, for the terminal-event batch tests.
#[test]
fn deferred_questions_stay_answerable_without_reporting_a_blocked_run() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    app.handle_worker_event(UiEvent::Interaction(UiInteractionRequest::Remote {
        deferred: true,
        id: 17,
        kind: InteractionKind::Question {
            question: "Which label?".to_owned(),
            choices: vec![],
            questions: Vec::new(),
            target: None,
        },
    }));
    assert_eq!(app.program_status(), ProgramStatus::working(None));
    assert!(app.terminal_progress_active());
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentEnd));
    app.handle_worker_event(UiEvent::PromptFinished { error: None });
    assert!(!app.terminal_progress_active());
    let reply = app
        .respond_to_interaction(InteractionResponse::Answer("spring".to_owned()))
        .expect("deferred reply survived settlement");
    assert_eq!(reply.id, 17);
    assert!(app.state == RunState::Editing);
}

#[test]
fn debug_requests_fresh_transcript_rows_without_opening_search() {
    let mut app = test_app();
    app.transcript.push_str("Latest diagnostic text\n");
    let (_, ordinary_frame) = draw_rows(&app, &[], 80, 24);
    assert!(ordinary_frame.transcript_text.is_none());

    assert!(commands::handle_tui_debug_command(&mut app, "/debug"));
    let (_, debug_frame) = draw_rows(&app, &[], 80, 24);
    app.last_transcript_text = debug_frame.transcript_text.unwrap();
    assert!(commands::debug_log_contents(&app, 80, 24).contains("Latest diagnostic text"));
}

#[test]
fn a_failed_turn_keeps_the_last_cache_hit_rate() {
    let mut app = test_app();
    let turn_end = |usage: Option<vanora_core::runtime::ProviderUsage>, error: Option<&str>| {
        AgentEvent::TurnEnd {
            turn: 1,
            tool_calls: 0,
            usage,
            stop_reason: Some(if error.is_some() { "error" } else { "stop" }.to_owned()),
            response_id: None,
            error_message: error.map(str::to_owned),
            message: None,
            tool_results: Vec::new(),
        }
    };
    app.handle_agent_event(turn_end(
        Some(vanora_core::runtime::ProviderUsage {
            input_tokens: 200,
            cache_read_tokens: 800,
            ..Default::default()
        }),
        None,
    ));
    assert_eq!(app.last_cache_hit_rate, Some(80.0));

    // The provider was overloaded and counted nothing: the band keeps the last rate.
    app.handle_agent_event(turn_end(
        None,
        Some("Codex error: Our servers are currently overloaded."),
    ));
    assert_eq!(app.last_cache_hit_rate, Some(80.0));
}

#[test]
fn a_draft_typed_while_the_agent_works_survives_the_end_of_the_run() {
    let mut app = test_app();
    app.state = RunState::Running;
    app.set_prompt("also check the lexer".to_owned());
    app.handle_worker_event(UiEvent::PromptFinished { error: None });
    assert_eq!(app.state, RunState::Editing);
    assert_eq!(app.prompt, "also check the lexer");

    // A remote run that succeeds leaves the draft too.
    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::RemotePromptSucceeded);
    assert_eq!(app.prompt, "also check the lexer");
    // And a failed one.
    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::PromptFinished {
        error: Some("overloaded".to_owned()),
    });
    assert_eq!(app.prompt, "also check the lexer");
}

#[test]
fn the_context_gauge_follows_a_running_turn() {
    let mut app = test_app();
    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::Agent(AgentEvent::ContextUsage {
        tokens: 50_000,
        context_window: 200_000,
    }));
    assert_eq!(app.context_window, Some(200_000));
    assert_eq!(app.context_percent, Some(25.0));

    // A model whose window is unknown leaves the gauge as it was.
    app.handle_worker_event(UiEvent::Agent(AgentEvent::ContextUsage {
        tokens: 10,
        context_window: 0,
    }));
    assert_eq!(app.context_percent, Some(25.0));
}

#[test]
fn the_working_row_counts_model_turns_since_the_readers_message() {
    widgets::init_test_theme();
    let mut app = test_app();
    app.state = RunState::Running;
    let send = |app: &mut App, event| app.handle_worker_event(UiEvent::Agent(event));
    let message = |role: &str| AgentEvent::MessageStart {
        message: json!({"role": role, "content": "go on"}),
    };
    let turn_end = |turn| AgentEvent::TurnEnd {
        turn,
        tool_calls: 1,
        usage: None,
        stop_reason: Some("toolUse".to_owned()),
        response_id: None,
        error_message: None,
        message: None,
        tool_results: Vec::new(),
    };
    let row = |app: &App, width| {
        crate::line_text(&widgets::status_line::working_row(
            app,
            width,
            Instant::now(),
        ))
    };

    // The reader's prompt enters at the start of the first turn, and each tool round adds one.
    send(&mut app, AgentEvent::AgentStart);
    send(&mut app, AgentEvent::TurnStart { turn: 1 });
    send(&mut app, message("user"));
    assert_eq!(app.turns_since_message, 1);
    send(&mut app, turn_end(1));
    send(&mut app, AgentEvent::TurnStart { turn: 2 });
    assert_eq!(app.turns_since_message, 2);
    let text = row(&app, 100);
    assert!(text.contains("turn 2 since your message"), "{text:?}");
    assert!(
        !text.contains("Turn 2"),
        "the status does not repeat the count without saying what it counts: {text:?}"
    );
    send(&mut app, turn_end(2));
    send(&mut app, AgentEvent::AgentEnd);

    // An active goal goes on in a new pass, which the runtime numbers from 1 again behind a
    // developer message; the row counts on.
    send(&mut app, AgentEvent::AgentStart);
    send(&mut app, AgentEvent::TurnStart { turn: 1 });
    send(&mut app, message("system"));
    assert_eq!(app.turns_since_message, 3);

    // A steer starts the count again with the turn that reads it.
    send(&mut app, turn_end(1));
    send(&mut app, AgentEvent::TurnStart { turn: 2 });
    send(&mut app, message("user"));
    assert_eq!(app.turns_since_message, 1);

    // A row too narrow for the phrase leaves it out rather than show a bare number.
    let narrow = row(&app, 40);
    assert!(!narrow.contains("since"), "{narrow:?}");

    // A failed turn is named by the same count.
    send(
        &mut app,
        AgentEvent::TurnEnd {
            turn: 2,
            tool_calls: 0,
            usage: None,
            stop_reason: Some("error".to_owned()),
            response_id: None,
            error_message: Some("overloaded".to_owned()),
            message: None,
            tool_results: Vec::new(),
        },
    );
    assert_eq!(app.status, "Turn 1 failed");

    // Back at the editor the run is over, and the next one counts afresh.
    app.handle_worker_event(UiEvent::PromptFinished { error: None });
    assert_eq!(app.state, RunState::Editing);
    assert_eq!(app.turns_since_message, 0);
}

#[test]
fn a_resumed_session_shows_its_saved_cache_rate_and_speed_at_once() {
    let mut app = test_app();
    assert_eq!(app.last_cache_hit_rate, None);
    assert_eq!(app.token_speed.last, None);
    app.handle_worker_event(UiEvent::SessionStats(Some(
        vanora_core::runtime::SessionStatsSnapshot {
            last_cache_hit_rate: Some(64.0),
            token_speed: vanora_core::runtime::SessionTokenSpeed {
                last: Some(48.0),
                tokens: 1_200,
                seconds: 30.0,
                responses: 3,
            },
            ..vanora_core::runtime::SessionStatsSnapshot::default()
        },
    )));
    assert_eq!(app.last_cache_hit_rate, Some(64.0));
    assert_eq!(app.token_speed.last, Some(48.0));

    // A new session with nothing saved leaves what this tab measured.
    app.handle_worker_event(UiEvent::SessionStats(Some(
        vanora_core::runtime::SessionStatsSnapshot::default(),
    )));
    assert_eq!(app.last_cache_hit_rate, Some(64.0));
    assert_eq!(app.token_speed.last, Some(48.0));
}

#[test]
fn a_plan_quota_belongs_to_the_provider_account_that_reported_it() {
    let mut app = test_app();
    app.update_model_info(&json!({"provider": "openai-codex", "id": "gpt-6.2-sol"}));
    app.handle_agent_event(AgentEvent::PlanQuota {
        quota: vanora_core::runtime::PlanQuota {
            plan: Some("plus".to_owned()),
            windows: vec![vanora_core::runtime::PlanQuotaWindow {
                used_percent: 40.0,
                window_minutes: Some(300),
                resets_at: None,
            }],
        },
    });
    assert!(app.plan_quota.is_some());

    app.update_model_info(&json!({"provider": "openai-codex", "id": "gpt-6.2-mini"}));
    assert!(
        app.plan_quota.is_some(),
        "another model on the same account draws on the same plan"
    );

    let quota = app.plan_quota.clone().unwrap();
    app.handle_worker_event(UiEvent::PlanQuotaFetchStarted(1));
    app.update_model_info(&json!({"provider": "anthropic", "id": "claude-opus"}));
    app.handle_worker_event(UiEvent::PlanQuotaFetched {
        token: 1,
        quota: quota.clone(),
    });
    assert_eq!(
        app.plan_quota, None,
        "another provider's account has a plan of its own, or none"
    );
    app.handle_worker_event(UiEvent::PlanQuotaFetchStarted(2));
    app.handle_worker_event(UiEvent::PlanQuotaFetchStarted(3));
    app.handle_worker_event(UiEvent::PlanQuotaFetched {
        token: 2,
        quota: quota.clone(),
    });
    assert!(app.plan_quota.is_none());
    app.handle_worker_event(UiEvent::PlanQuotaFetched { token: 3, quota });
    assert!(app.plan_quota.is_some());
}

#[tokio::test]
async fn idle_background_approval_survives_turn_end_and_returns_to_editing() {
    let (client, mut rx) = vanora_core::runtime::interaction::InteractionClient::channel();
    let background_client = client.for_background();
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));

    let response_task = tokio::spawn(async move {
        background_client
            .request(InteractionKind::Permission {
                tool_name: "bash".to_owned(),
                input: json!({"command": "cargo check"}),
                reason: Some("background worker check".to_owned()),
                prefix_rule: None,
                requested_by: None,
                owner_only: false,
                once_only: false,
            })
            .await
    });
    let InteractionEvent::Request(request) = rx.recv().await.expect("interaction requested") else {
        panic!("expected request event");
    };
    assert!(request.is_background());
    app.handle_worker_event(UiEvent::Interaction(UiInteractionRequest::Local(request)));
    assert_eq!(app.state, RunState::AwaitingInteraction);

    // Finishing the foreground turn must not auto-deny the background subagent's approval.
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentEnd));
    app.handle_worker_event(UiEvent::PromptFinished { error: None });
    assert_eq!(app.state, RunState::AwaitingInteraction);
    assert_eq!(app.pending_interactions.len(), 1);

    // Answering while the foreground session is idle returns cleanly to `RunState::Editing`.
    let remote = app.respond_to_interaction(InteractionResponse::Permission(
        PermissionDecision::AllowOnce,
    ));
    assert!(remote.is_none());
    assert_eq!(app.state, RunState::Editing);
    let outcome = response_task
        .await
        .expect("join")
        .expect("interaction response");
    assert_eq!(
        outcome,
        InteractionResponse::Permission(PermissionDecision::AllowOnce)
    );
}

#[test]
fn automatic_remote_settlement_and_status_band_runs_summary_stay_accurate() {
    widgets::init_test_theme();
    let mut app = test_app();
    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::RemoteObservedSettlement {
        success: true,
        automatic: true,
    });
    assert_eq!(app.state, RunState::Editing);
    assert_eq!(app.status, App::completed_status());
    assert!(!app.status.contains("another peer"), "{}", app.status);

    app.workflow_runs.push(WorkflowRunSnapshot {
        id: "wf-failed".to_owned(),
        title: Some("Checks".to_owned()),
        queued: false,
        running: false,
        failed: true,
        cancelled: false,
        output: String::new(),
        started_at_ms: 1_000,
        elapsed_ms: 2_000,
    });
    let process = |id: &str, exit_code: Option<i32>| BackgroundProcessSnapshot {
        session_id: id.to_owned(),
        command: "pytest".to_owned(),
        working_directory: "/tmp".to_owned(),
        status: if exit_code.is_some() {
            BackgroundProcessStatus::Exited
        } else {
            BackgroundProcessStatus::Running
        },
        exit_code,
        timed_out: false,
        started_at_ms: 1_000,
        ended_at_ms: exit_code.map(|_| 2_000),
        output_preview: String::new(),
    };
    let band = |app: &App, sidebar_visible, width| {
        crate::line_text(&widgets::status_line::status_band(
            app,
            &widgets::status_line::BandContext {
                root: None,
                git_branch: None,
                sidebar_visible,
                working_row: false,
            },
            width,
        ))
    };
    app.handle_worker_event(UiEvent::BackgroundProcesses(vec![
        process("1", None),
        process("2", None),
    ]));
    let activity =
        |app: &App| crate::line_text(&widgets::status_line::working_row(app, 140, Instant::now()));
    assert!(activity(&app).contains("Bash ●2"));
    assert!(!band(&app, true, 140).contains("Bash"));

    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::BackgroundProcesses(vec![
        process("1", Some(0)),
        process("2", None),
    ]));
    let mixed = band(&app, false, 140);
    let working = activity(&app);
    assert!(
        working.contains("Bash ●1") && !working.contains('✓'),
        "{working}"
    );
    assert!(!mixed.contains("Bash"), "{mixed}");
    assert!(mixed.contains("⧉ 1 failed"), "{mixed}");

    app.handle_worker_event(UiEvent::BackgroundProcesses(vec![
        process("1", Some(0)),
        process("2", Some(7)),
    ]));
    let settled = band(&app, false, 140);
    assert!(!activity(&app).contains("Bash"));
    assert!(!settled.contains("Bash"), "{settled}");
    assert!(settled.contains("⧉ 1 failed"), "{settled}");
}

#[test]
fn submitted_prompt_is_not_duplicated_after_an_intervening_background_pass() {
    let mut app = test_app();
    crate::run::append_submitted_prompt(&mut app.transcript, "ship the fix", "");
    app.painted_submitted_prompt = true;
    app.painted_submitted_prompt_text = Some("ship the fix".to_owned());
    app.state = RunState::Running;

    // A background wakeup pass runs before the queued user prompt is consumed.
    app.handle_agent_event(AgentEvent::AgentStart);
    app.handle_agent_event(AgentEvent::MessageStart {
        message: json!({"role": "assistant", "content": []}),
    });
    app.handle_agent_event(AgentEvent::TurnEnd {
        turn: 1,
        tool_calls: 0,
        usage: None,
        stop_reason: Some("stop".to_owned()),
        response_id: None,
        error_message: None,
        message: None,
        tool_results: Vec::new(),
    });
    app.handle_agent_event(AgentEvent::AgentEnd);

    // Next, the user's submitted prompt starts its pass and must not be painted twice.
    app.handle_agent_event(AgentEvent::AgentStart);
    let user_msg = json!({"role": "user", "content": "ship the fix"});
    app.handle_agent_event(AgentEvent::MessageStart {
        message: user_msg.clone(),
    });
    app.handle_agent_event(AgentEvent::MessageEnd { message: user_msg });
    assert_eq!(app.transcript.text.matches("ship the fix").count(), 1);
}
