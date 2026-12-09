//! Run status: retries, dropped reasoning, program status, terminal events, fullscreen exit,
//! and startup checks.

use super::*;

#[test]
fn model_catalog_warning_renders_in_the_transcript_above_the_unchanged_draft() {
    init_test_theme();
    let mut app = test_app();
    let draft = "My pending prompt";
    app.set_prompt(draft.to_owned());
    let warning = "Model catalog refresh for vanora failed: Vanora OAuth refresh failed (400 Bad Request); sign in again with /login vanora";

    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::ModelCatalogWarning(warning.to_owned()));
    assert!(!app.transcript.text.contains(warning));
    app.state = RunState::Editing;
    assert!(app.flush_transcript_notices());
    assert_eq!(app.expanded_prompt(), draft);

    let (rows, drawn) = draw_rows(&app, &[], 54, 20);
    let band_row = usize::from(drawn.band.unwrap().0);
    let output = rows[..band_row]
        .iter()
        .map(|row| row.trim())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(output.contains(warning), "{rows:?}");
    let input_row = usize::from(drawn.editor_input.unwrap().first_row);
    assert!(rows[input_row].contains(draft), "{rows:?}");
    assert!(!rows[input_row].contains("failed"), "{rows:?}");
}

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
fn retry_status_counts_down_and_clears_at_the_deadline() {
    let mut app = test_app();
    app.start_retry_status(2, 3, 2_500);
    let retry = app.retry_status.expect("the retry countdown is tracked");
    assert_eq!(app.status, "Retrying (2/3) in 3s… · Esc cancel");

    assert!(app.refresh_retry_status(retry.deadline - Duration::from_millis(2_000)));
    assert_eq!(app.status, "Retrying (2/3) in 2s… · Esc cancel");
    assert!(
        !app.refresh_retry_status(retry.deadline - Duration::from_millis(1_900)),
        "the status row is only repainted when the remaining second changes"
    );

    assert!(app.refresh_retry_status(retry.deadline));
    assert!(
        app.retry_status.is_none(),
        "the countdown is dropped at zero"
    );
    assert_eq!(app.status, "Retrying (2/3)…");

    app.start_retry_status(1, 3, 1_000);
    app.clear_retry_status();
    assert!(app.retry_status.is_none());
}

#[test]
fn terminal_progress_tracks_the_active_run_and_compaction() {
    let mut app = test_app();
    assert!(!app.terminal_progress_active());

    app.state = RunState::Running;
    assert!(app.terminal_progress_active());

    app.state = RunState::Editing;
    app.manual_compaction_pending = true;
    assert!(app.terminal_progress_active());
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
fn dropped_reasoning_notice_names_the_provider_count_and_reasons() {
    let openai = json!({
        "role": "assistant",
        "diagnostics": [{
            "type": "openai_input_transformations",
            "details": {"transformations": [
                {"type": "reasoning", "reason": "prefix_mismatch"},
                {"type": "reasoning", "reason": "prefix_mismatch"},
                {"type": "reasoning", "reason": "turn_boundary"}
            ]}
        }]
    });
    let dropped = dropped_reasoning_from_message(&openai).expect("OpenAI drops");
    assert_eq!(dropped.count, 3);
    assert_eq!(dropped.reasons, ["prefix_mismatch", "turn_boundary"]);
    assert_eq!(
        dropped_reasoning_notice(&dropped),
        "OpenAI dropped 3 reasoning items: prefix_mismatch, turn_boundary (details in session)"
    );

    let anthropic = json!({
        "role": "assistant",
        "diagnostics": [{
            "type": "anthropic_input_transformations",
            "details": {"transformations": [{"type": "thinking_dropped"}]}
        }]
    });
    let dropped = dropped_reasoning_from_message(&anthropic).expect("Anthropic drops");
    assert_eq!(
        dropped_reasoning_notice(&dropped),
        "Anthropic dropped 1 thinking block (details in session)"
    );
}

#[test]
fn message_end_shows_only_new_dropped_reasoning_losses_when_enabled() {
    let message = |count: usize| {
        json!({
            "role": "assistant",
            "content": [],
            "diagnostics": [{
                "type": "openai_input_transformations",
                "details": {"transformations": (0..count)
                    .map(|_| json!({"type": "reasoning", "reason": "prefix_mismatch"}))
                    .collect::<Vec<_>>()}
            }]
        })
    };

    let mut app = test_app();
    app.notice_reasoning_drops = false;
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: message(2),
    });
    assert!(!app.transcript.text.contains("OpenAI dropped"));

    app.notice_reasoning_drops = true;
    app.handle_agent_event(AgentEvent::MessageEnd {
        message: message(2),
    });
    assert_eq!(app.transcript.text.matches("OpenAI dropped").count(), 0);

    app.handle_agent_event(AgentEvent::MessageEnd {
        message: message(3),
    });
    assert_eq!(app.transcript.text.matches("OpenAI dropped").count(), 1);
    assert!(
        app.transcript
            .text
            .contains("OpenAI dropped 3 reasoning items: prefix_mismatch (details in session)")
    );

    app.handle_agent_event(AgentEvent::MessageEnd {
        message: message(3),
    });
    assert_eq!(app.transcript.text.matches("OpenAI dropped").count(), 1);
}

#[test]
fn granular_cache_and_compaction_notices_respect_individual_flags() {
    let mut app = test_app();
    app.notice_cache_warming = true;
    app.notice_cache_misses = true;
    app.notice_compaction_costs = true;

    app.handle_agent_event(AgentEvent::TurnEnd {
        turn: 1,
        tool_calls: 0,
        usage: Some(crate::runtime::ProviderUsage {
            input_tokens: 100,
            output_tokens: 20,
            total_tokens: 2120,
            cache_read_tokens: 0,
            cache_write_tokens: 2000,
            ..Default::default()
        }),
        stop_reason: Some("stop".to_owned()),
        response_id: None,
        error_message: None,
        message: None,
        tool_results: Vec::new(),
    });
    assert!(
        app.transcript.text.contains("Prompt cache warming"),
        "{}",
        app.transcript.text
    );

    app.handle_agent_event(AgentEvent::TurnEnd {
        turn: 2,
        tool_calls: 0,
        usage: Some(crate::runtime::ProviderUsage {
            input_tokens: 100,
            output_tokens: 20,
            total_tokens: 4120,
            cache_read_tokens: 4000,
            cache_write_tokens: 0,
            ..Default::default()
        }),
        stop_reason: Some("stop".to_owned()),
        response_id: None,
        error_message: None,
        message: None,
        tool_results: Vec::new(),
    });
    app.handle_agent_event(AgentEvent::TurnEnd {
        turn: 3,
        tool_calls: 0,
        usage: Some(crate::runtime::ProviderUsage {
            input_tokens: 3900,
            output_tokens: 20,
            total_tokens: 4120,
            cache_read_tokens: 200,
            cache_write_tokens: 0,
            ..Default::default()
        }),
        stop_reason: Some("stop".to_owned()),
        response_id: None,
        error_message: None,
        message: None,
        tool_results: Vec::new(),
    });
    assert!(
        app.transcript.text.contains("Prompt cache miss"),
        "{}",
        app.transcript.text
    );

    app.handle_agent_event(AgentEvent::CompactionEnd {
        reason: crate::runtime::CompactionReason::Threshold,
        result: Some(crate::runtime::ManualCompactionResult {
            summary: Some("short".to_owned()),
            tokens_before: 50_000,
            estimated_tokens_after: 5_000,
            first_kept_entry_id: None,
            retained_messages: 2,
            usage: Some(crate::runtime::ProviderUsage {
                input_tokens: 3000,
                output_tokens: 500,
                total_tokens: 3500,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost: Some(crate::runtime::ProviderUsageCost {
                    input: 0.01,
                    output: 0.02,
                    cache_read: 0.0,
                    cache_write: 0.0,
                    total: 0.03,
                    total_from_provider: None,
                }),
                ..Default::default()
            }),
        }),
        aborted: false,
        will_retry: false,
        error_message: None,
    });
    assert!(
        app.transcript.text.contains("Compaction cost:"),
        "{}",
        app.transcript.text
    );
}

#[test]
fn fullscreen_exit_output_chooses_the_transcript_or_resume_hint() {
    use preferences::FullscreenExitOutput::{ResumeHint, Transcript};

    assert_eq!(
        fullscreen_exit_output_text(Transcript, Some("alpha\nbeta"), Some("session-1")),
        "alpha\nbeta"
    );
    assert_eq!(
        fullscreen_exit_output_text(ResumeHint, Some("ignored"), Some("session-1")),
        "To resume this session: vanora --resume session-1"
    );
    assert_eq!(
        fullscreen_exit_output_text(ResumeHint, None, None),
        "To resume a session: vanora --resume <session-id>"
    );
    assert_eq!(
        exit_resume_hint(Some("session-1")).as_deref(),
        Some("To resume this session: vanora --resume session-1")
    );
    assert_eq!(exit_resume_hint(None), None);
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

#[test]
fn project_trust_decision_lets_flags_and_non_tty_win() {
    use preferences::ProjectTrustMode::{Always, Ask, Never};

    assert_eq!(
        project_trust_decision(Ask, true, false, false),
        ProjectTrustDecision::Prompt
    );
    assert_eq!(
        project_trust_decision(Always, true, false, false),
        ProjectTrustDecision::Trust
    );
    assert_eq!(
        project_trust_decision(Never, true, false, false),
        ProjectTrustDecision::Skip
    );
    assert_eq!(
        project_trust_decision(Ask, false, false, false),
        ProjectTrustDecision::Skip
    );
    assert_eq!(
        project_trust_decision(Always, false, false, false),
        ProjectTrustDecision::Skip
    );
    assert_eq!(
        project_trust_decision(Never, true, true, false),
        ProjectTrustDecision::Trust
    );
    assert_eq!(
        project_trust_decision(Always, true, false, true),
        ProjectTrustDecision::Skip
    );
}

#[test]
fn tui_referenced_theme_tokens_are_a_subset_of_pi_tokens() {
    const TUI_THEME_TOKENS: &[&str] = &[
        "accent",
        "border",
        "borderMuted",
        "success",
        "error",
        "warning",
        "muted",
        "dim",
        "text",
        "thinkingText",
        "selectedBg",
        "userMessageBg",
        "userMessageText",
        "toolPendingBg",
        "toolSuccessBg",
        "toolErrorBg",
        "toolTitle",
        "toolOutput",
        "mdHeading",
        "mdLink",
        "mdLinkUrl",
        "mdCode",
        "mdCodeBlock",
        "mdCodeBlockBorder",
        "mdQuote",
        "mdQuoteBorder",
        "mdHr",
        "mdListBullet",
        "toolDiffAdded",
        "toolDiffRemoved",
        "toolDiffContext",
        "syntaxComment",
        "syntaxKeyword",
        "syntaxFunction",
        "syntaxVariable",
        "syntaxString",
        "syntaxNumber",
        "syntaxType",
        "syntaxOperator",
        "syntaxPunctuation",
        "thinkingOff",
        "thinkingMinimal",
        "thinkingLow",
        "thinkingMedium",
        "thinkingHigh",
        "thinkingXhigh",
        "thinkingMax",
    ];
    let pi_tokens = theme::color_tokens().collect::<HashSet<_>>();
    for token in TUI_THEME_TOKENS {
        assert!(
            pi_tokens.contains(token),
            "TUI theme token {token:?} is not in Pi's schema"
        );
    }
}

#[test]
fn tmux_hyperlink_probe_is_injectable_and_fails_closed() {
    assert!(tmux_termfeatures_list_hyperlinks("truecolor,hyperlinks"));
    assert!(tmux_termfeatures_list_hyperlinks(" hyperlinks , rgb"));
    assert!(!tmux_termfeatures_list_hyperlinks("truecolor"));
    assert!(!tmux_termfeatures_list_hyperlinks(""));

    assert!(hyperlink_capability(
        None,
        "xterm",
        "",
        "tmux-256color",
        true,
        || true
    ));
    assert!(!hyperlink_capability(
        None,
        "xterm",
        "",
        "tmux-256color",
        true,
        || false
    ));
    assert!(!hyperlink_capability(
        None,
        "screen",
        "",
        "screen-256color",
        false,
        || panic!("screen must not probe tmux")
    ));
    let probed = std::cell::Cell::new(false);
    let _ = hyperlink_capability(None, "xterm", "", "xterm", false, || {
        probed.set(true);
        false
    });
    assert!(!probed.get(), "non-tmux terminals must not probe tmux");
}

#[test]
fn worker_events_are_applied_in_bounded_batches() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    for id in 0..crate::tui::run::WORKER_EVENT_BATCH + 5 {
        assert!(
            event_tx
                .send((id, UiEvent::CommandRefreshFailed(format!("event {id}"))))
                .is_ok()
        );
    }
    let mut deferred = VecDeque::new();
    let mut applied = Vec::new();
    let more = crate::tui::run::drain_worker_events(&mut deferred, &mut event_rx, |id, _| {
        applied.push(id);
    });
    assert_eq!(applied.len(), crate::tui::run::WORKER_EVENT_BATCH);
    assert!(more, "the backlog is reported instead of sleeping on it");

    let more = crate::tui::run::drain_worker_events(&mut deferred, &mut event_rx, |id, _| {
        applied.push(id);
    });
    assert_eq!(applied.len(), crate::tui::run::WORKER_EVENT_BATCH + 5);
    assert!(!more);
    assert_eq!(
        applied,
        (0..crate::tui::run::WORKER_EVENT_BATCH + 5).collect::<Vec<_>>()
    );
}

#[test]
fn deferred_worker_events_are_applied_before_new_ones() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    event_tx
        .send((2, UiEvent::CommandRefreshFailed("new".to_owned())))
        .unwrap();
    let mut deferred = VecDeque::from([(1, UiEvent::CommandRefreshFailed("deferred".to_owned()))]);
    let mut applied = Vec::new();
    crate::tui::run::drain_worker_events(&mut deferred, &mut event_rx, |id, _| applied.push(id));
    assert_eq!(applied, vec![1, 2]);
}

/// A key press the input handlers apply, for the terminal-event batch tests.
fn key_press(character: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE))
}

#[test]
fn terminal_events_apply_a_key_burst_in_one_batch() {
    let mut pending_input = VecDeque::new();
    let mut deferred: VecDeque<Event> = ['a', 'b', 'c'].into_iter().map(key_press).collect();
    let mouse = Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 3,
        row: 4,
        modifiers: KeyModifiers::NONE,
    });
    deferred.push_back(mouse.clone());
    let (_terminal_tx, terminal_rx) = std::sync::mpsc::channel();
    let batch = drain_terminal_events(&mut deferred, &mut pending_input, &terminal_rx)
        .expect("a queued event needs no terminal");
    assert_eq!(
        batch,
        [key_press('a'), key_press('b'), key_press('c'), mouse],
        "the keys and the non-key event that ends the burst reach one iteration"
    );
    assert!(deferred.is_empty(), "the whole burst is drained in order");
}

#[test]
fn terminal_events_apply_a_long_key_burst_up_to_the_batch_bound() {
    let mut pending_input = VecDeque::new();
    let mut deferred: VecDeque<Event> = (0..100)
        .map(|index| key_press(char::from(b'a' + (index % 26) as u8)))
        .collect();
    let (_terminal_tx, terminal_rx) = std::sync::mpsc::channel();
    let batch = drain_terminal_events(&mut deferred, &mut pending_input, &terminal_rx)
        .expect("a queued event needs no terminal");
    assert_eq!(batch.len(), MAX_DRAINED_KEY_EVENTS);
    assert_eq!(deferred.len(), 100 - MAX_DRAINED_KEY_EVENTS);
    assert_eq!(
        deferred.front(),
        Some(&key_press(char::from(
            b'a' + (MAX_DRAINED_KEY_EVENTS % 26) as u8
        ))),
        "the keys past the bound stay queued in order"
    );
}

#[test]
fn terminal_events_read_a_key_burst_from_the_terminal_channel() {
    let mut pending_input = VecDeque::new();
    let mut deferred = VecDeque::new();
    let (terminal_tx, terminal_rx) = std::sync::mpsc::channel();
    for character in ['x', 'y', 'z'] {
        terminal_tx.send(key_press(character)).unwrap();
    }
    let batch = drain_terminal_events(&mut deferred, &mut pending_input, &terminal_rx)
        .expect("a queued event needs no terminal");
    assert_eq!(batch, [key_press('x'), key_press('y'), key_press('z')]);
}

#[test]
fn terminal_events_fold_a_run_of_resizes_into_the_last_size() {
    let mut pending_input = VecDeque::new();
    let mut deferred = VecDeque::new();
    let (terminal_tx, terminal_rx) = std::sync::mpsc::channel();
    let pointer_move = Event::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: 7,
        row: 2,
        modifiers: KeyModifiers::NONE,
    });
    for event in [
        key_press('a'),
        Event::Resize(80, 24),
        Event::Resize(100, 30),
        Event::Resize(120, 40),
        pointer_move.clone(),
    ] {
        terminal_tx.send(event).unwrap();
    }
    let batch = drain_terminal_events(&mut deferred, &mut pending_input, &terminal_rx)
        .expect("a queued event needs no terminal");
    assert_eq!(
        batch,
        [key_press('a'), Event::Resize(120, 40)],
        "the keys before the run still batch, and the run applies only the size it ends on"
    );
    assert_eq!(
        deferred,
        [pointer_move],
        "the event that ended the run waits for the next iteration"
    );
}

#[test]
fn program_status_reports_a_run_with_the_session_name() {
    let mut app = test_app();
    app.session_name = Some("Fix login".to_owned());
    assert_eq!(app.program_status(), ProgramStatus::idle());

    for state in [RunState::Running, RunState::Cancelling, RunState::Uncertain] {
        app.state = state;
        assert_eq!(
            app.program_status(),
            ProgramStatus::working(Some("Fix login"))
        );
    }
}

#[test]
fn program_status_reports_a_waiting_dialog_and_returns_to_the_run() {
    let mut app = test_app();
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions.push_back(question_interaction());
    assert_eq!(
        app.program_status(),
        ProgramStatus::blocked(BlockedKind::Question, Some("Continue?"))
    );

    app.pending_interactions.clear();
    app.state = RunState::AwaitingInteraction;
    app.pending_interactions
        .push_back(UiInteractionRequest::Remote {
            deferred: false,
            id: 3,
            kind: InteractionKind::Permission {
                reason: None,
                prefix_rule: None,
                tool_name: "bash".to_owned(),
                input: json!({ "command": "ls" }),
                requested_by: None,
                owner_only: false,
            },
        });
    assert_eq!(
        app.program_status(),
        ProgramStatus::blocked(BlockedKind::Permission, Some("Permission required: bash"))
    );

    app.pending_interactions.clear();
    app.state = RunState::Running;
    assert_eq!(app.program_status(), ProgramStatus::working(None));
}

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
fn program_status_reports_a_manual_compaction_and_its_result() {
    let mut app = test_app();
    app.manual_compaction_pending = true;
    assert_eq!(
        app.program_status(),
        ProgramStatus::working(Some("Compacting context"))
    );

    app.handle_worker_event(UiEvent::ManualCompactionFinished {
        result: None,
        error: Some("No model configured\n{stack}".to_owned()),
        uncertain: false,
    });
    assert_eq!(
        app.program_status(),
        ProgramStatus::error(Some("No model configured"))
    );
}

#[test]
fn a_finished_prompt_reports_its_outcome_until_the_next_run() {
    let mut app = test_app();
    app.session_name = Some("Session".to_owned());
    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::PromptFinished { error: None });
    assert_eq!(app.program_status(), ProgramStatus::done(Some("Session")));

    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::PromptFinished {
        error: Some("provider overloaded\n{stack}".to_owned()),
    });
    assert_eq!(
        app.program_status(),
        ProgramStatus::error(Some("provider overloaded"))
    );

    app.state = RunState::Running;
    app.handle_worker_event(UiEvent::Interrupted);
    assert_eq!(app.program_status(), ProgramStatus::idle());
}

#[test]
fn program_status_reports_login_overlay_as_blocked_login() {
    let mut app = test_app();
    login::open(&mut app);
    assert_eq!(
        app.program_status(),
        ProgramStatus::blocked(BlockedKind::Login, Some("Sign in"))
    );
}

#[test]
fn debug_log_lists_rendered_rows_with_widths_and_the_session_state() {
    let mut app = test_app();
    app.last_transcript_text =
        TranscriptText::from_rows(vec!["hello".to_owned(), "世界".to_owned()]);
    app.current_model_value = Some("openai/gpt-5".to_owned());
    let log = commands::debug_log_contents(&app, 80, 24);

    assert!(log.contains("Terminal: 80x24"), "{log}");
    assert!(log.contains("Total lines: 2"), "{log}");
    assert!(log.contains("[0] (w=5) \"hello\""), "{log}");
    assert!(log.contains("[1] (w=4) \"世界\""), "{log}");
    assert!(log.contains("Model: openai/gpt-5"), "{log}");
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
    let turn_end =
        |usage: Option<crate::runtime::ProviderUsage>, error: Option<&str>| AgentEvent::TurnEnd {
            turn: 1,
            tool_calls: 0,
            usage,
            stop_reason: Some(if error.is_some() { "error" } else { "stop" }.to_owned()),
            response_id: None,
            error_message: error.map(str::to_owned),
            message: None,
            tool_results: Vec::new(),
        };
    app.handle_agent_event(turn_end(
        Some(crate::runtime::ProviderUsage {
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
        crate::tui::line_text(&widgets::status_line::working_row(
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
        crate::runtime::SessionStatsSnapshot {
            last_cache_hit_rate: Some(64.0),
            token_speed: crate::runtime::SessionTokenSpeed {
                last: Some(48.0),
                tokens: 1_200,
                seconds: 30.0,
                responses: 3,
            },
            ..crate::runtime::SessionStatsSnapshot::default()
        },
    )));
    assert_eq!(app.last_cache_hit_rate, Some(64.0));
    assert_eq!(app.token_speed.last, Some(48.0));

    // A new session with nothing saved leaves what this tab measured.
    app.handle_worker_event(UiEvent::SessionStats(Some(
        crate::runtime::SessionStatsSnapshot::default(),
    )));
    assert_eq!(app.last_cache_hit_rate, Some(64.0));
    assert_eq!(app.token_speed.last, Some(48.0));
}

#[test]
fn a_plan_quota_belongs_to_the_provider_account_that_reported_it() {
    let mut app = test_app();
    app.update_model_info(&json!({"provider": "openai-codex", "id": "gpt-6.2-sol"}));
    app.handle_agent_event(AgentEvent::PlanQuota {
        quota: crate::runtime::PlanQuota {
            plan: Some("plus".to_owned()),
            windows: vec![crate::runtime::PlanQuotaWindow {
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

    app.update_model_info(&json!({"provider": "anthropic", "id": "claude-opus"}));
    assert_eq!(
        app.plan_quota, None,
        "another provider's account has a plan of its own, or none"
    );
}

#[tokio::test]
async fn idle_background_approval_survives_turn_end_and_returns_to_editing() {
    let (client, mut rx) = crate::runtime::interaction::InteractionClient::channel();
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
    assert!(!app.status.contains("another client"), "{}", app.status);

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
    app.background_processes.push(BackgroundProcessSnapshot {
        session_id: "1".to_owned(),
        command: "pytest".to_owned(),
        working_directory: "/tmp".to_owned(),
        status: BackgroundProcessStatus::Exited,
        exit_code: Some(0),
        timed_out: false,
        started_at_ms: 1_000,
        ended_at_ms: Some(2_000),
        output_preview: String::new(),
    });
    let band = widgets::status_line::status_band_layout(
        &app,
        &widgets::status_line::BandContext {
            root: None,
            git_branch: None,
            sidebar_visible: false,
            working_row: false,
        },
        140,
    );
    let rendered = crate::tui::line_text(&band.line);
    assert!(rendered.contains("1 done · 1 failed"), "{rendered}");
}

#[test]
fn submitted_prompt_is_not_duplicated_after_an_intervening_background_pass() {
    let mut app = test_app();
    crate::tui::run::append_submitted_prompt(&mut app.transcript, "ship the fix", "");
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
