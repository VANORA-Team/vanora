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
    app.handle_worker_event(UiEvent::RemotePromptSucceeded);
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
    app.handle_worker_event(UiEvent::RemotePromptSucceeded);
    assert_eq!(app.state, RunState::Editing);
    assert_eq!(app.prompt, "also check the lexer");

    // A failed run leaves it too.
    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::RemotePromptFailed("overloaded".to_owned()));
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
    app.handle_worker_event(UiEvent::RemotePromptSucceeded);
    assert_eq!(app.state, RunState::Editing);
    assert_eq!(app.turns_since_message, 0);
}

#[test]
fn a_resumed_session_shows_its_saved_cache_rate_and_speed_at_once() {
    let mut app = test_app();
    assert_eq!(app.last_cache_hit_rate, None);
    assert_eq!(app.token_speed.last, None);
    assert_eq!(app.token_speed.last_first_token_ms, None);
    app.handle_worker_event(UiEvent::SessionStats(Some(
        vanora_core::runtime::SessionStatsSnapshot {
            last_cache_hit_rate: Some(64.0),
            token_speed: vanora_core::runtime::SessionTokenSpeed {
                last: Some(48.0),
                last_first_token_ms: Some(850),
                tokens: 1_200,
                seconds: 30.0,
                responses: 3,
            },
            ..vanora_core::runtime::SessionStatsSnapshot::default()
        },
    )));
    assert_eq!(app.last_cache_hit_rate, Some(64.0));
    assert_eq!(app.token_speed.last, Some(48.0));
    assert_eq!(app.token_speed.last_first_token_ms, Some(850));

    // A new session with nothing saved leaves what this tab measured.
    app.handle_worker_event(UiEvent::SessionStats(Some(
        vanora_core::runtime::SessionStatsSnapshot::default(),
    )));
    assert_eq!(app.last_cache_hit_rate, Some(64.0));
    assert_eq!(app.token_speed.last, Some(48.0));
    assert_eq!(app.token_speed.last_first_token_ms, Some(850));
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

#[test]
fn an_uncertain_turn_can_be_aborted_and_goes_on_once_the_core_reports_it() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    app.set_prompt("also check the lexer".to_owned());
    app.handle_worker_event(UiEvent::RemoteReconnected {
        status: "Turn state uncertain · Ctrl+C to abort/recover".to_owned(),
        active_prompt: true,
    });
    assert_eq!(app.state, RunState::Uncertain);
    for key in [
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
    ] {
        assert!(matches!(handle_key(&mut app, key, 80), Action::Cancel));
    }
    assert_eq!(app.prompt, "also check the lexer");

    app.handle_worker_event(UiEvent::RemoteTurnResumed);
    assert_eq!(app.state, RunState::Running);
    // The events that the Core sends again belong to the same run.
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    assert_eq!(app.state, RunState::Running);
}

#[test]
fn idle_background_approval_survives_turn_end_and_returns_to_editing() {
    let mut app = test_app();
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
    // A subagent's approval, which the Core keeps open after the foreground turn ends.
    app.handle_worker_event(UiEvent::Interaction(UiInteractionRequest::Remote {
        id: 41,
        kind: InteractionKind::Permission {
            tool_name: "bash".to_owned(),
            input: json!({"command": "cargo check"}),
            reason: Some("background worker check".to_owned()),
            prefix_rule: None,
            requested_by: None,
            owner_only: false,
            once_only: false,
        },
        deferred: false,
    }));
    assert_eq!(app.state, RunState::AwaitingInteraction);

    // Finishing the foreground turn must not drop the background subagent's approval.
    app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentEnd));
    app.handle_worker_event(UiEvent::RemotePromptSucceeded);
    assert_eq!(app.state, RunState::AwaitingInteraction);
    assert_eq!(app.pending_interactions.len(), 1);

    // Answering while the foreground session is idle returns cleanly to `RunState::Editing`.
    let reply = app
        .respond_to_interaction(InteractionResponse::Permission(
            PermissionDecision::AllowOnce,
        ))
        .expect("the answer goes to the Core");
    assert_eq!(reply.id, 41);
    assert_eq!(app.state, RunState::Editing);
}

/// The Core streams no provider start or done event, so the token speed is
/// timed by the assistant message: it updates as each response ends, not
/// when the whole run settles.
#[test]
fn each_finished_response_updates_the_token_speed() {
    let mut app = test_app();
    app.handle_agent_event(AgentEvent::AgentStart);
    app.handle_agent_event(AgentEvent::TurnStart { turn: 1 });
    app.handle_agent_event(AgentEvent::MessageStart {
        message: json!({"role": "assistant", "content": []}),
    });
    // Structural block starts before any real token delta must not stamp live TTFT.
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: vanora_core::runtime::AssistantStreamEvent::ThinkingStart { content_index: 0 },
    });
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: vanora_core::runtime::AssistantStreamEvent::TextStart { content_index: 1 },
    });
    assert_eq!(
        app.token_speed.displayed_first_token_ms(),
        None,
        "ThinkingStart and TextStart must not start the TTFT or writing clock"
    );
    // Live TTFT becomes visible immediately when the first token arrives.
    app.token_speed
        .first_token(Instant::now() - std::time::Duration::from_secs(10));
    assert!(
        app.token_speed.displayed_first_token_ms().is_some(),
        "ttft should display as soon as the first token arrives"
    );
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "done"}],
            "stopReason": "toolUse",
            "firstTokenMs": 1250,
            "usage": {"input": 1000, "output": 420, "cacheRead": 0, "cacheWrite": 0},
        }),
    });
    let speed = app.token_speed.last.expect("the response is timed");
    assert!((40.0..=42.0).contains(&speed), "{speed}");
    assert_eq!(app.token_speed.last_first_token_ms, Some(1_250));

    // When the Core supplies authoritative `writingMs`/`writingTokens`, the TUI uses them
    // directly instead of UI-thread elapsed time.
    app.handle_agent_event(AgentEvent::TurnStart { turn: 2 });
    app.handle_agent_event(AgentEvent::MessageStart {
        message: json!({"role": "assistant", "content": []}),
    });
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "streamed".to_owned(),
    });
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "streamed"}],
            "stopReason": "stop",
            "firstTokenMs": 900,
            "writingMs": 500,
            "writingTokens": 45,
            "usage": {"input": 1000, "output": 1245, "cacheRead": 0, "cacheWrite": 0},
        }),
    });
    assert_eq!(app.token_speed.last, Some(90.0));
    assert_eq!(app.token_speed.last_first_token_ms, Some(900));

    // An untimed response (`writingMs: 0`) preserves the previous speed while updating TTFT,
    // even if an in-process `AssistantStreamEvent::Done` tentatively updated the local clock
    // before `MessageEnd`, and mid-stream `ContextUsage` after `MessageStart` must not reset the
    // request-start timestamp for live TTFT.
    let live_first_token = Instant::now() - std::time::Duration::from_secs(1);
    app.handle_agent_event(AgentEvent::TurnStart { turn: 3 });
    app.token_speed
        .begin_request(live_first_token - std::time::Duration::from_secs(5));
    app.handle_agent_event(AgentEvent::MessageStart {
        message: json!({"role": "assistant", "content": []}),
    });
    app.handle_agent_event(AgentEvent::ContextUsage {
        tokens: 1_500,
        context_window: 100_000,
    });
    app.token_speed.first_token(live_first_token);
    assert_eq!(
        app.token_speed.displayed_first_token_ms(),
        Some(5_000),
        "mid-stream ContextUsage after MessageStart must not reset live TTFT start"
    );
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: vanora_core::runtime::AssistantStreamEvent::Done {
            stop_reason: Some("stop".to_owned()),
            usage: Some(vanora_core::runtime::ProviderUsage {
                input_tokens: 1_000,
                output_tokens: 1_500,
                ..Default::default()
            }),
        },
    });
    assert!(
        app.token_speed.last.is_some_and(|speed| speed > 1_000.0),
        "Done tentatively updates the local fallback clock before MessageEnd arrives"
    );
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: json!({
            "role": "assistant",
            "content": [{"type": "text", "text": "ok"}],
            "stopReason": "stop",
            "firstTokenMs": 600,
            "writingMs": 0,
            "writingTokens": 0,
            "usage": {"input": 1000, "output": 1500, "cacheRead": 0, "cacheWrite": 0},
        }),
    });
    assert_eq!(app.token_speed.last, Some(90.0));
    assert_eq!(app.token_speed.last_first_token_ms, Some(600));

    // A failed response discards any pending measurement and keeps the previous TTFT.
    app.handle_agent_event(AgentEvent::TurnStart { turn: 4 });
    app.handle_agent_event(AgentEvent::MessageStart {
        message: json!({"role": "assistant", "content": []}),
    });
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "partial".to_owned(),
    });
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: json!({
            "role": "assistant",
            "content": [],
            "stopReason": "error",
            "firstTokenMs": 50,
        }),
    });
    assert_eq!(app.token_speed.displayed_first_token_ms(), Some(600));
    assert_eq!(app.token_speed.last, Some(90.0));
}

/// A cancelled run ends with an aborted turn and no `agent_end`; the tab
/// learns of it from the abort reply or the run's settlement. Nothing of the
/// run may stay working after that, for this tab's run or another peer's: a
/// background approval answered later returns the tab to editing.
#[test]
fn an_interrupted_or_settled_run_leaves_the_tab_idle() {
    for settles in [
        UiEvent::RemoteTurnInterrupted,
        UiEvent::RemoteObservedSettlement {
            success: false,
            automatic: false,
            error: None,
        },
    ] {
        let mut app = test_app();
        app.state = RunState::Running;
        app.handle_worker_event(UiEvent::Agent(AgentEvent::AgentStart));
        app.handle_worker_event(settles);
        assert_eq!(app.state, RunState::Editing);

        app.handle_worker_event(UiEvent::Interaction(UiInteractionRequest::Remote {
            id: 41,
            kind: InteractionKind::Permission {
                tool_name: "bash".to_owned(),
                input: json!({"command": "cargo check"}),
                reason: Some("background worker check".to_owned()),
                prefix_rule: None,
                requested_by: None,
                owner_only: false,
                once_only: false,
            },
            deferred: false,
        }));
        app.respond_to_interaction(InteractionResponse::Permission(
            PermissionDecision::AllowOnce,
        ))
        .expect("the answer goes to the Core");
        assert_eq!(app.state, RunState::Editing);
        assert!(!app.terminal_progress_active());
    }
}

#[test]
fn automatic_remote_settlement_and_status_band_runs_summary_stay_accurate() {
    widgets::init_test_theme();
    let mut app = test_app();
    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::RemoteObservedSettlement {
        success: true,
        automatic: true,
        error: None,
    });
    assert_eq!(app.state, RunState::Editing);
    assert_eq!(app.status, App::completed_status());
    assert!(!app.status.contains("another peer"), "{}", app.status);

    // A failed background or goal run says why it failed.
    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::RemoteObservedSettlement {
        success: false,
        automatic: true,
        error: Some("the goal's tool budget is exhausted".to_owned()),
    });
    assert_eq!(app.state, RunState::Editing);
    assert!(
        app.transcript
            .contains("the goal's tool budget is exhausted"),
        "{}",
        &*app.transcript
    );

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
