//! Slash commands: autocomplete, session info, sandbox, trust, goal, plan, export and reload.

use super::*;
use crate::slash_commands::{
    COMMANDS, CommandContext, PromptSubmission, SubmissionOutcome, find_command,
};
use crate::tui_plugins::{HostContext, HostOperation, HostRequest};
use sha2::{Digest, Sha256};
use vanora_core::runtime::workspace_trust::WorkspaceTrustStore;

#[test]
fn mcp_command_is_discoverable_in_local_sessions() {
    let mut tab = test_tab(1);
    let mut dispatch = test_slash_dispatcher();
    assert_eq!(
        dispatch(std::slice::from_mut(&mut tab), "/mcp"),
        SubmissionOutcome::Handled
    );
    assert!(tab.app.mcp_picker.is_some());
    tab.app.remote_access = Some(RemoteAccess::Owner);
    assert_eq!(
        dispatch(std::slice::from_mut(&mut tab), "/mcp"),
        SubmissionOutcome::Blocked
    );
}

fn test_slash_dispatcher() -> impl FnMut(&mut [Tab], &str) -> SubmissionOutcome {
    let mut mode = RemoteSessionMode {
        host: None,
        peer: RemotePeer::new("http://127.0.0.1:1", "fixture").unwrap(),
        access: RemoteAccess::Owner,
        model_catalog: Default::default(),
        keymap: keymap::KeymapCell::new(None),
        local: None,
    };
    let (event_tx, _) = mpsc::unbounded_channel();
    let mut next_tab_id = 2;
    let mut sync_id = 1;
    move |tabs, prompt| {
        tabs[0].app.set_prompt(prompt.to_owned());
        PromptSubmission::new(prompt.to_owned()).dispatch(CommandContext {
            tabs,
            active_tab: 0,
            mode: &mut mode,
            event_tx: &event_tx,
            next_tab_id: &mut next_tab_id,
            next_agent_setting_sync_id: &mut sync_id,
        })
    }
}

#[test]
fn registered_slash_names_are_unique_and_aliases_share_a_command() {
    let mut names = HashSet::new();
    for command in COMMANDS {
        for name in command.names() {
            assert!(names.insert(name), "duplicate /{name}");
            assert!(std::ptr::eq(find_command(name).unwrap(), command));
        }
    }
    assert!(matches!(
        PromptSubmission::new("/new".to_owned()).immediate_action(RunState::Editing),
        Some(Action::NewTab)
    ));
    assert!(
        PromptSubmission::new("/new title".to_owned())
            .immediate_action(RunState::Editing)
            .is_none()
    );
}

#[test]
fn exit_is_suggested_and_quits_from_the_editor() {
    for state in [RunState::Editing, RunState::Running] {
        let mut app = test_app();
        app.state = state;
        app.set_prompt("/exit".to_owned());
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                80
            ),
            Action::Quit
        ));
    }
}

#[test]
fn share_confirms_the_current_session_and_blocks_session_grants() {
    let mut tabs = [test_tab(1)];
    let session = SessionId::new().to_string();
    tabs[0].remote_session_id = Some(session.clone());
    tabs[0].app.state = RunState::Editing;
    tabs[0].app.remote_access = Some(RemoteAccess::Owner);
    let mut mode = RemoteSessionMode {
        host: None,
        peer: RemotePeer::new("http://127.0.0.1:1", "fixture").unwrap(),
        access: RemoteAccess::Owner,
        model_catalog: Default::default(),
        keymap: keymap::KeymapCell::new(None),
        local: None,
    };
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut next_tab_id = 2;
    let mut sync_id = 1;
    let mut dispatch = |tabs: &mut [Tab], command: &str| {
        tabs[0].app.set_prompt(command.to_owned());
        PromptSubmission::new(command.to_owned()).dispatch(CommandContext {
            tabs,
            active_tab: 0,
            mode: &mut mode,
            event_tx: &event_tx,
            next_tab_id: &mut next_tab_id,
            next_agent_setting_sync_id: &mut sync_id,
        })
    };

    assert_eq!(dispatch(&mut tabs, "/share"), SubmissionOutcome::Handled);
    assert_eq!(tabs[0].app.prompt, "/share --confirm");
    assert!(!tabs[0].app.session_share_pending);
    assert!(event_rx.try_recv().is_err());

    tabs[0].app.remote_access = Some(RemoteAccess::Grant {
        grant_id: "fixture-grant".to_owned(),
        session_id: session,
        permission: RemoteGrantPermission::Full,
        expires_at_ms: None,
        participant_name: None,
    });
    assert_eq!(
        dispatch(&mut tabs, "/share --confirm"),
        SubmissionOutcome::Blocked
    );
}

#[test]
fn a_shared_session_shows_a_clickable_url_in_the_transcript() {
    init_test_theme();
    let mut app = test_app();
    let link = "https://vanora.dev/share/fixture";
    app.session_share_pending = true;
    app.handle_worker_event(UiEvent::SessionShareFinished {
        result: Ok(link.to_owned()),
    });

    let (_, rows) = draw_rows(&app, &[], 80, 24);
    assert!(!app.session_share_pending);
    assert_eq!(rows.hyperlinks.len(), 1);
    assert_eq!(rows.hyperlinks[0].url, link);
    assert!(rows.transcript.rows.iter().any(|row| row.contains(link)));
}

#[test]
fn bug_asks_before_sending_and_defaults_to_diagnostics_only() {
    let mut tabs = [test_tab(1)];
    tabs[0].app.state = RunState::Editing;
    tabs[0].app.remote_access = Some(RemoteAccess::Owner);
    tabs[0].remote_session_id = Some(SessionId::new().to_string());
    let mut mode = RemoteSessionMode {
        host: None,
        peer: RemotePeer::new("http://127.0.0.1:1", "fixture").unwrap(),
        access: RemoteAccess::Owner,
        model_catalog: Default::default(),
        keymap: keymap::KeymapCell::new(None),
        local: None,
    };
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut next_tab_id = 2;
    let mut sync_id = 1;
    let command = "/bug something broke";
    tabs[0].app.set_prompt(command.to_owned());
    assert_eq!(
        PromptSubmission::new(command.to_owned()).dispatch(CommandContext {
            tabs: &mut tabs,
            active_tab: 0,
            mode: &mut mode,
            event_tx: &event_tx,
            next_tab_id: &mut next_tab_id,
            next_agent_setting_sync_id: &mut sync_id,
        }),
        SubmissionOutcome::Handled
    );
    let app = &mut tabs[0].app;
    let prompt = app.bug_report_prompt.as_ref().unwrap();
    assert_eq!(prompt.description, "something broke");
    assert_eq!(prompt.selected, 0);
    assert!(!app.bug_report_pending);
    assert!(matches!(
        input::handle_key(app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), 80),
        Action::None
    ));
    assert!(app.bug_report_prompt.is_none());
    assert!(event_rx.try_recv().is_err());
}

#[test]
fn command_failures_render_once_in_transcript_with_flash_and_short_status() {
    init_test_theme();
    let long_remote_error = "Submit bug report to vanora.dev: Vanora rejected the bug report (HTTP 502 Bad Gateway): upstream unavailable\x1b[31m\x07";
    let cases = [
        (
            "Could not share session",
            UiEvent::SessionShareFinished {
                result: Err(long_remote_error.to_owned()),
            },
        ),
        (
            "Could not send bug report",
            UiEvent::BugReportFinished {
                result: Err(long_remote_error.to_owned()),
            },
        ),
        (
            "Could not export session",
            UiEvent::ExportFinished {
                format: vanora_core::runtime::SessionExportFormat::Html,
                result: Err(long_remote_error.to_owned()),
            },
        ),
        (
            "Could not read sandbox status",
            UiEvent::SandboxCommandFinished {
                markdown: None,
                status: format!(
                    "Could not read the Core host's sandbox status: {long_remote_error}"
                ),
            },
        ),
    ];

    for (headline, event) in cases {
        let mut app = test_app();
        let is_share = matches!(event, UiEvent::SessionShareFinished { .. });
        let is_bug = matches!(event, UiEvent::BugReportFinished { .. });
        let is_sandbox = matches!(event, UiEvent::SandboxCommandFinished { .. });
        app.session_share_pending = is_share;
        app.bug_report_pending = is_bug;
        app.sandbox_command_pending = is_sandbox;
        app.handle_worker_event(event);

        assert!(!app.session_share_pending);
        assert!(!app.bug_report_pending);
        assert!(!app.sandbox_command_pending);
        assert_eq!(app.status, headline);
        let flash = app
            .flash
            .as_ref()
            .expect("command failure shows a flash alert");
        assert!(flash.message.contains(headline), "{}", flash.message);
        assert!(
            flash.message.contains("HTTP 502 Bad Gateway"),
            "{}",
            flash.message
        );
        assert!(!flash.message.contains('\x1b'));
        assert!(!flash.message.contains('\x07'));

        let (_, rows) = draw_rows(&app, &[], 80, 24);
        let rendered = rows.transcript.rows.join("\n");
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\x07'));
        assert_eq!(
            rendered.matches("HTTP 502 Bad Gateway").count(),
            1,
            "{headline} should appear once in selectable transcript rows without duplicating into status details:\n{rendered}"
        );
    }
}

#[tokio::test]
async fn registered_slash_arguments_use_the_existing_handlers() {
    let mut tabs = [test_tab(1)];
    let (queue_tx, mut queue_rx) = mpsc::unbounded_channel();
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    tabs[0].queue_tx = queue_tx;
    tabs[0].setting_tx = setting_tx;
    tabs[0].app.state = RunState::Running;
    let mut dispatch = test_slash_dispatcher();

    assert_eq!(
        dispatch(&mut tabs, "/team message worker one  two"),
        SubmissionOutcome::Handled
    );
    assert!(matches!(
        setting_rx.try_recv().unwrap(),
        SessionSettingRequest::TeamMessage { session, message, .. }
            if session == "worker" && message == "one  two"
    ));
    assert_eq!(
        dispatch(&mut tabs, "/followup   first  line\nsecond line"),
        SubmissionOutcome::Handled
    );
    let request = queue_rx.try_recv().unwrap();
    assert!(matches!(request.mode, QueueInputMode::FollowUp));
    assert_eq!(request.message, "first  line\nsecond line");

    tabs[0].app.state = RunState::Editing;
    tabs[0].app.session_name = Some("Current title".to_owned());
    assert_eq!(dispatch(&mut tabs, "/rename"), SubmissionOutcome::Handled);
    assert_eq!(tabs[0].app.prompt, "/rename Current title");
    assert!(tabs[0].app.rename_prefill);
    assert!(setting_rx.try_recv().is_err());
    assert_eq!(
        dispatch(&mut tabs, "/rename New project title"),
        SubmissionOutcome::Handled
    );
    assert!(matches!(
        setting_rx.try_recv().unwrap(),
        SessionSettingRequest::Name(request) if request.name.as_deref() == Some("New project title")
    ));
    assert!(!tabs[0].app.rename_prefill);
    tabs[0].app.session_name_pending = false;

    let directory = tempfile::tempdir().unwrap();
    tabs[0].autocomplete_root = Some(directory.path().to_owned());
    assert_eq!(
        dispatch(&mut tabs, "/init extra"),
        SubmissionOutcome::Blocked
    );
    assert!(matches!(
        dispatch(&mut tabs, "/init"),
        SubmissionOutcome::PreparedPrompt(prompt) if prompt.starts_with("Create AGENTS.md")
    ));
    let agents = directory.path().join("AGENTS.md");
    std::fs::write(&agents, "Existing project guidance").unwrap();
    assert_eq!(dispatch(&mut tabs, "/init"), SubmissionOutcome::Blocked);
    assert!(tabs[0].app.status.contains("AGENTS.md already exists"));
    assert_eq!(
        std::fs::read_to_string(agents).unwrap(),
        "Existing project guidance"
    );

    for command in ["/new title", "/quit extra", "/exit extra"] {
        assert_eq!(dispatch(&mut tabs, command), SubmissionOutcome::Blocked);
    }
    assert_eq!(
        dispatch(&mut tabs, "text\n/reload"),
        SubmissionOutcome::Prompt
    );
    assert!(queue_rx.try_recv().is_err());

    tabs[0].app.remote_access = Some(RemoteAccess::Grant {
        grant_id: "view-grant".to_owned(),
        session_id: "session".to_owned(),
        permission: RemoteGrantPermission::View,
        expires_at_ms: None,
        participant_name: None,
    });
    assert_eq!(
        dispatch(&mut tabs, "/team message worker denied"),
        SubmissionOutcome::Blocked
    );
    assert_eq!(
        dispatch(&mut tabs, "/rename denied"),
        SubmissionOutcome::Blocked
    );
    assert!(setting_rx.try_recv().is_err());
}

#[tokio::test]
async fn sidebar_open_refreshes_workflows_and_close_does_not() {
    let mut tabs = [test_tab(1)];
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    tabs[0].setting_tx = setting_tx;
    tabs[0].app.state = RunState::Running;
    tabs[0].app.model_switch_pending = true;
    let mut dispatch = test_slash_dispatcher();

    assert_eq!(dispatch(&mut tabs, "/sidebar"), SubmissionOutcome::Handled);
    assert!(tabs[0].app.sidebar_focused);
    assert!(tabs[0].app.sidebar_forced);
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Workflows)
    ));
    assert_eq!(
        dispatch(&mut tabs, "/sidebar close"),
        SubmissionOutcome::Handled
    );
    assert!(!tabs[0].app.sidebar_focused);
    assert!(!tabs[0].app.sidebar_forced);
    assert!(setting_rx.try_recv().is_err());
}

#[test]
fn registered_argument_completion_works_for_subcommands_and_aliases() {
    let mut app = test_app();
    app.state = RunState::Running;
    let (event_tx, _) = mpsc::unbounded_channel();
    for (draft, completed) in [
        ("/team st", "/team stop"),
        ("/sidebar ", "/sidebar close"),
        ("/role-models expl", "/role-models explorer"),
        ("/role-models gen", "/role-models general"),
        ("/role-models plan", "/role-models planner"),
        ("/role-models def", "/role-models def"),
    ] {
        app.set_prompt(draft.to_owned());
        schedule_prompt_autocomplete(&mut app, 1, None, &event_tx, true);
        assert_eq!(app.prompt, completed);
    }

    let key = extract_prompt_tab_autocomplete_key("/think ", 7, RunState::Editing, None).unwrap();
    assert!(matches!(
        key.context,
        PromptAutocompleteContext::CommandArgument { command, .. } if command == "thinking"
    ));
    assert!(extract_prompt_tab_autocomplete_key("/new ", 5, RunState::Editing, None).is_none());
}

#[test]
fn slash_completion_uses_the_whole_draft_and_replaces_only_the_current_word() {
    let draft = "A regular prompt\n/model";
    assert!(!matches!(
        extract_prompt_tab_autocomplete_key(draft, draft.len(), RunState::Editing, None),
        Some(PromptAutocompleteKey {
            context: PromptAutocompleteContext::SlashCommand,
            ..
        })
    ));

    let mut app = test_app();
    app.set_prompt("/moddel openai/gpt-5".to_owned());
    let cursor = "/mod".len();
    let key =
        extract_prompt_tab_autocomplete_key(&app.prompt, cursor, RunState::Editing, None).unwrap();
    let options = prompt_command_suggestions(&key.prefix, RunState::Editing, &[]);
    let model = options
        .iter()
        .find(|candidate| candidate.value == "model")
        .unwrap();
    apply_prompt_autocomplete(&mut app, &key, model);
    assert_eq!(app.prompt, "/model openai/gpt-5");
}

/// The `/session` page's rows for `stats`, read at `width` columns.
fn session_page_rows(
    app: &mut App,
    file: Option<&str>,
    stats: vanora_core::runtime::SessionStatsSnapshot,
    width: usize,
) -> Vec<String> {
    init_test_theme();
    app.finish_session_page(None, file.map(PathBuf::from), Some(stats), None);
    render_session_panel(app, width)
        .iter()
        .map(line_text)
        .collect()
}

fn row_with<'a>(rows: &'a [String], label: &str) -> &'a str {
    rows.iter()
        .find(|row| row.trim_start_matches(['└', ' ']).starts_with(label))
        .map_or_else(|| panic!("no {label:?} row in {rows:?}"), String::as_str)
}

#[test]
fn session_page_reads_the_prompt_with_its_cache_share_and_the_spend() {
    let mut app = test_app();
    let stats = vanora_core::runtime::SessionStatsSnapshot {
        tokens: vanora_core::runtime::SessionStatsTokens {
            input: 1_000,
            output: 200,
            cache_read: 600,
            cache_write: 100,
            total: 1_900,
        },
        user_messages: 3,
        assistant_messages: 4,
        total_messages: 7,
        tool_calls: 5,
        tool_results: 5,
        cost: 1.5,
        ..vanora_core::runtime::SessionStatsSnapshot::default()
    };
    let rows = session_page_rows(&mut app, None, stats, 100);
    assert!(
        row_with(&rows, "Prompt").ends_with("1.7K · 600 from the cache (35.2%)"),
        "{rows:?}"
    );
    assert!(row_with(&rows, "Cache write").ends_with("100"), "{rows:?}");
    assert!(row_with(&rows, "Output").ends_with("200"), "{rows:?}");
    assert!(row_with(&rows, "Total").ends_with("1.9K"), "{rows:?}");
    assert!(rows.iter().any(|row| row.contains("$1.500")), "{rows:?}");

    // A free session has no cost section, and without a cache no cache share.
    let mut app = test_app();
    let rows = session_page_rows(
        &mut app,
        None,
        vanora_core::runtime::SessionStatsSnapshot {
            tokens: vanora_core::runtime::SessionStatsTokens {
                input: 40,
                ..vanora_core::runtime::SessionStatsTokens::default()
            },
            ..vanora_core::runtime::SessionStatsSnapshot::default()
        },
        100,
    );
    assert!(!rows.iter().any(|row| row.contains("Cost")), "{rows:?}");
    assert!(row_with(&rows, "Prompt").ends_with("40"), "{rows:?}");
    assert!(
        !rows.iter().any(|row| row.contains("Cache write")),
        "{rows:?}"
    );
    let mut measured = vanora_core::runtime::SessionStatsSnapshot::default();
    measured.tokens.input = 40;
    measured.cache_by_model.insert(
        "provider/model".into(),
        vanora_core::runtime::SessionCacheUsage {
            known_read: true,
            prompt: 40,
            reported_prompt: 40,
            ..Default::default()
        },
    );
    measured.cache_by_source.insert(
        "assistant".into(),
        measured.cache_by_model["provider/model"].clone(),
    );
    measured.tokens.input += 60;
    let unknown = vanora_core::runtime::SessionCacheUsage {
        prompt: 60,
        ..Default::default()
    };
    measured
        .cache_by_model
        .insert("other/model".into(), unknown.clone());
    measured
        .cache_by_source
        .insert("compaction".into(), unknown);
    let rows = session_page_rows(&mut app, None, measured, 100);
    assert!(row_with(&rows, "Prompt").contains("0.0%"));
    assert!(row_with(&rows, "Prompt").contains("40 reported"));
    assert!(row_with(&rows, "provider/model").contains("0 / 40"));
    assert!(row_with(&rows, "compaction").contains("? / 60"));
}

#[test]
fn session_page_reads_large_token_counts_with_unit_suffixes() {
    let mut app = test_app();
    app.context_window = Some(1_000_000);
    app.context_percent = Some(12.0);
    let stats = vanora_core::runtime::SessionStatsSnapshot {
        tokens: vanora_core::runtime::SessionStatsTokens {
            input: 2_400_000,
            output: 356_000,
            cache_read: 41_600_000,
            cache_write: 1_250_000_000,
            total: 1_294_356_000,
        },
        ..vanora_core::runtime::SessionStatsSnapshot::default()
    };
    let rows = session_page_rows(&mut app, None, stats, 100);
    let prompt = row_with(&rows, "Prompt");
    assert!(prompt.contains("1.29B"), "{rows:?}");
    assert!(prompt.contains("41.6M"), "{rows:?}");
    assert!(prompt.contains("3.2%"), "{rows:?}");
    assert!(
        row_with(&rows, "Cache write").ends_with("1.25B"),
        "{rows:?}"
    );
    assert!(row_with(&rows, "Output").ends_with("356K"), "{rows:?}");
    assert!(row_with(&rows, "Total").ends_with("1.29B"), "{rows:?}");
    let in_use = row_with(&rows, "In use");
    assert!(in_use.contains("12%"), "{rows:?}");
    assert!(in_use.contains("1M"), "{rows:?}");

    // The same formatter feeds the prompt and total rows, so the unit transitions and rounding
    // stay observable through the page.
    for (count, expected) in [
        (0, "0"),
        (999, "999"),
        (1_000, "1K"),
        (1_050, "1.05K"),
        (1_234, "1.23K"),
        (1_500, "1.5K"),
        (9_995, "10K"),
        (12_345, "12.3K"),
        (99_950, "100K"),
        (123_456, "123K"),
        (999_499, "999K"),
        // Rounding up to a thousand of one unit reads as one of the next.
        (999_500, "1M"),
        (999_999, "1M"),
        (1_000_000, "1M"),
        (1_234_567, "1.23M"),
        (45_600_000, "45.6M"),
        (999_999_999, "1B"),
        (1_500_000_000, "1.5B"),
        (123_456_789_012, "123B"),
        // Past the last unit the whole part grows, grouped like other large numbers.
        (u64::MAX, "18,446,744,074B"),
    ] {
        let rows = session_page_rows(
            &mut test_app(),
            None,
            vanora_core::runtime::SessionStatsSnapshot {
                tokens: vanora_core::runtime::SessionStatsTokens {
                    input: count,
                    total: count,
                    ..vanora_core::runtime::SessionStatsTokens::default()
                },
                ..vanora_core::runtime::SessionStatsSnapshot::default()
            },
            100,
        );
        assert!(row_with(&rows, "Prompt").ends_with(expected), "{count}");
        assert!(row_with(&rows, "Total").ends_with(expected), "{count}");
    }
}

#[test]
fn session_page_lists_cost_per_model_and_a_rebilled_cache_only_when_recorded() {
    let mut stats = vanora_core::runtime::SessionStatsSnapshot {
        cost: 2.25,
        ..vanora_core::runtime::SessionStatsSnapshot::default()
    };
    stats
        .cost_by_model
        .insert("anthropic/claude".to_owned(), 2.0);
    stats.cost_by_model.insert("openai/gpt".to_owned(), 0.25);
    let rows = session_page_rows(&mut test_app(), None, stats.clone(), 100);
    let cost = rows
        .iter()
        .position(|row| row.contains("$2.250"))
        .expect("the cost heading");
    // Ascending provider/model order, each amount on its model's row.
    assert!(
        rows[cost + 1].contains("anthropic/claude") && rows[cost + 1].contains("$2.000"),
        "{rows:?}"
    );
    assert!(
        rows[cost + 2].contains("openai/gpt") && rows[cost + 2].contains("$0.250"),
        "{rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("re-billed")),
        "{rows:?}"
    );

    let stats = vanora_core::runtime::SessionStatsSnapshot {
        cache_rebilled: 0.125,
        ..stats
    };
    let rows = session_page_rows(&mut test_app(), None, stats, 100);
    assert!(rows.iter().any(|row| row.contains("$0.125")), "{rows:?}");
}

#[test]
fn session_page_shows_each_plan_quota_window_and_the_context_as_bars() {
    let mut app = test_app();
    app.context_window = Some(200_000);
    app.context_percent = Some(39.0);
    app.plan_quota = Some(vanora_core::runtime::PlanQuota {
        plan: Some("pro".to_owned()),
        windows: vec![
            vanora_core::runtime::PlanQuotaWindow {
                used_percent: 25.0,
                window_minutes: Some(300),
                resets_at: None,
            },
            vanora_core::runtime::PlanQuotaWindow {
                used_percent: 92.0,
                window_minutes: Some(10_080),
                resets_at: None,
            },
        ],
    });
    let rows = session_page_rows(
        &mut app,
        None,
        vanora_core::runtime::SessionStatsSnapshot::default(),
        100,
    );
    assert!(
        rows.iter().any(|row| row == "• Plan quota · pro"),
        "{rows:?}"
    );
    // At 100 columns the bars are 32 wide; a quarter of the 5h window is used.
    let five_hours = row_with(&rows, "5h window");
    assert!(five_hours.contains("75% left"), "{five_hours:?}");
    let week = row_with(&rows, "7d window");
    assert!(week.contains("8% left"), "{week:?}");
    let in_use = row_with(&rows, "In use");
    assert!(in_use.ends_with("39% of 200K tokens"), "{in_use:?}");

    // A provider without a quota shows no quota section.
    app.plan_quota = None;
    let rows = render_session_panel(&app, 100)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>();
    assert!(
        !rows.iter().any(|row| row.contains("Plan quota")),
        "{rows:?}"
    );
}

#[tokio::test]
async fn session_opens_a_page_that_esc_closes_and_leaves_nothing_in_the_conversation() {
    init_test_theme();
    let mut app = test_app();
    app.transcript.push_str("hello\n");
    let before = app.transcript.text.clone();
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    app.set_prompt("/session".to_owned());
    assert!(handle_tui_session_info_command(
        &mut app,
        &setting_tx,
        "/session"
    ));
    assert!(app.show_info_page);
    assert!(app.prompt.is_empty());
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::SessionInfo(_))
    ));

    app.handle_worker_event(UiEvent::SessionInfoFinished {
        session_name: Some("demo".to_owned()),
        session_file: None,
        stats: Some(vanora_core::runtime::SessionStatsSnapshot {
            total_messages: 2,
            ..vanora_core::runtime::SessionStatsSnapshot::default()
        }),
        error: None,
        uncertain: false,
    });
    assert_eq!(
        app.transcript.text, before,
        "nothing joins the conversation"
    );
    assert!(app.show_info_page);

    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    handle_key(&mut app, esc, 80);
    assert!(!app.show_info_page);
    assert_eq!(app.transcript.text, before);

    // A failed read shows on the page instead of in the conversation.
    app.open_session_page();
    app.handle_worker_event(UiEvent::SessionInfoFinished {
        session_name: None,
        session_file: None,
        stats: None,
        error: Some("disk unplugged".to_owned()),
        uncertain: false,
    });
    assert_eq!(app.transcript.text, before);
}

#[tokio::test]
async fn sandbox_status_is_the_only_subcommand_and_requires_a_connected_remote_session() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut app = test_app();

    for prompt in [
        "/sandbox",
        "/sandbox trust",
        "/sandbox install",
        "/sandbox status extra",
    ] {
        assert!(handle_tui_sandbox_command(
            &mut app, 1, None, &event_tx, prompt
        ));
        assert!(!app.sandbox_command_pending);
        assert!(event_rx.try_recv().is_err());
    }

    app.remote_access = Some(RemoteAccess::Owner);
    assert!(handle_tui_sandbox_command(
        &mut app,
        1,
        None,
        &event_tx,
        "/sandbox status"
    ));
    assert!(!app.sandbox_command_pending);
    assert!(event_rx.try_recv().is_err());

    let peer = RemotePeer::new("http://127.0.0.1:1", "fixture").unwrap();
    assert!(handle_tui_sandbox_command(
        &mut app,
        1,
        Some((&peer, "remote-session")),
        &event_tx,
        "/sandbox status"
    ));
    assert!(app.sandbox_command_pending);
    let (tab_id, event) = event_rx.recv().await.expect("the request reports back");
    assert_eq!(tab_id, 1);
    assert!(matches!(event, UiEvent::SandboxCommandFinished { .. }));
}

#[test]
fn sandbox_command_results_land_in_the_transcript() {
    let mut app = test_app();
    app.sandbox_command_pending = true;
    app.handle_worker_event(UiEvent::SandboxCommandFinished {
        markdown: Some("### Sandbox\r\n\r\n**Ready**\r\n".to_owned()),
        status: "Sandbox ready (workspace-write)".to_owned(),
    });
    assert!(!app.sandbox_command_pending);
    let rendered = app.transcript.text.as_str();
    assert!(rendered.contains("### Sandbox"), "{rendered}");
    assert!(!rendered.contains('\r'), "{rendered:?}");
}

#[test]
fn hotkeys_command_renders_the_current_keymap() {
    let path =
        std::env::temp_dir().join(format!("vanora-tui-hotkeys-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&path, r#"{"tui.altScreen.search": "f2"}"#).unwrap();
    let mut app = test_app();
    app.keymap = keymap::KeymapCell::new(Some(path.clone()));

    assert!(handle_tui_hotkeys_command(&mut app, "/hotkeys"));

    let rendered = app.transcript.text.as_str();
    assert!(rendered.contains("F2"), "{rendered}");
    assert!(rendered.contains("Search the transcript"), "{rendered}");
    assert!(!rendered.contains("Ctrl+Shift+F"), "{rendered}");
    let _ = std::fs::remove_file(path);
}

#[test]
fn slash_autocomplete_includes_orchestration_and_diagnostic_commands() {
    let editing = prompt_command_suggestions("", RunState::Editing, &[]);
    let running = prompt_command_suggestions("", RunState::Running, &[]);
    // The command list is filtered by access, not by run state; a prompt command that is
    // suggested now is refused on submission while the session runs.
    assert_eq!(editing, running);
    assert!(running.iter().any(|item| item.value == "permissions"));
}

#[test]
fn ui_and_config_commands_ignore_the_run_and_pending_session_operations() {
    let mut tabs = [test_tab(1)];
    tabs[0].app.state = RunState::Running;
    tabs[0].app.model_switch_pending = true;
    let mut dispatch = test_slash_dispatcher();

    for command in ["/help", "/theme", "/todos", "/session"] {
        assert_eq!(
            dispatch(&mut tabs, command),
            SubmissionOutcome::Handled,
            "{command}"
        );
    }
}

#[test]
fn a_thinking_level_chosen_while_the_agent_works_waits_for_the_next_run() {
    let mut app = test_app();
    app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Low);
    app.state = RunState::Running;
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();

    handle_tui_thinking_command(&mut app, &setting_tx, "/thinking high");
    assert!(setting_rx.try_recv().is_err(), "the run keeps its level");
    assert!(!app.thinking_switch_pending);
    assert_eq!(
        app.next_run_thinking,
        Some(ThinkingSelection::Level(ThinkingLevel::High))
    );
    // The current level again drops the choice.
    handle_tui_thinking_command(&mut app, &setting_tx, "/thinking low");
    assert_eq!(app.next_run_thinking, None);

    // Sent once the run is over.
    handle_tui_thinking_command(&mut app, &setting_tx, "/thinking high");
    app.state = RunState::Editing;
    let selection = app.next_run_thinking.take().unwrap();
    send_thinking_selection(&mut app, &setting_tx, selection, "/thinking high");
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Thinking(request))
            if request.selection == ThinkingSelection::Level(ThinkingLevel::High)
    ));
    assert!(app.thinking_switch_pending);
}

#[test]
fn a_running_session_is_renamed_by_its_core() {
    let mut tabs = vec![test_tab(1)];
    tabs[0].app.state = RunState::Running;
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();

    // The Core answers during a run, so the request goes out at once.
    assert!(handle_tui_session_name_command(
        &mut tabs[0].app,
        &setting_tx,
        "/rename Parser fixes",
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Name(request)) if request.name.as_deref() == Some("Parser fixes")
    ));
    dispatch_worker_event_with_notification(
        &mut tabs,
        1,
        UiEvent::SessionNameFinished {
            command: "/rename Parser fixes".to_owned(),
            name: Some("Parser fixes".to_owned()),
            error: None,
            uncertain: false,
            changed: true,
        },
        false,
    );
    assert_eq!(tabs[0].app.session_name.as_deref(), Some("Parser fixes"));
    assert!(
        tabs[0].title.starts_with("Parser fixes"),
        "{}",
        tabs[0].title
    );
}

#[test]
fn a_model_chosen_while_the_agent_works_takes_over_once_the_run_ends() {
    let mut app = test_app();
    app.current_model_value = Some("openai/gpt-5".to_owned());
    app.state = RunState::Running;
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    let chosen = NextRunModel {
        value: "anthropic/claude-sonnet-4-5".to_owned(),
        speed: ModelSpeed::Standard,
    };

    // The run keeps its model: nothing reaches the session, and the editor stays open.
    assert!(handle_tui_model_command(
        &mut app,
        &setting_tx,
        "/model anthropic/claude-sonnet-4-5"
    ));
    assert!(setting_rx.try_recv().is_err());
    assert!(!app.model_switch_pending);
    assert!(prompt_editor_active(&app));
    assert_eq!(app.next_run_model, Some(chosen.clone()));

    // Choosing the model the session already uses drops the choice.
    handle_tui_model_command(&mut app, &setting_tx, "/model openai/gpt-5");
    assert_eq!(app.next_run_model, None);

    // Once the run has ended, the kept model is switched to.
    handle_tui_model_command(&mut app, &setting_tx, "/model anthropic/claude-sonnet-4-5");
    app.state = RunState::Editing;
    let next = app.next_run_model.take().expect("the choice is kept");
    switch_to_next_run_model(&mut app, &setting_tx, next);
    match setting_rx.try_recv() {
        Ok(SessionSettingRequest::Model(request)) => {
            assert_eq!(request.provider, "anthropic");
            assert_eq!(request.model_id, "claude-sonnet-4-5");
            assert_eq!(request.speed, ModelSpeed::Standard);
        }
        _ => panic!("expected the kept model switch"),
    }
    assert!(app.model_switch_pending);

    // While idle, a choice switches at once.
    let mut idle = test_app();
    handle_tui_model_command(&mut idle, &setting_tx, "/model anthropic/claude-sonnet-4-5");
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Model(_))
    ));
    assert_eq!(idle.next_run_model, None);
}

fn project_plugin_trust_snapshot(
    plugins: &[&str],
    verified: bool,
) -> vanora_core::protocol::ProjectPluginTrust {
    vanora_core::protocol::ProjectPluginTrust {
        workspace: "/core/workspace".to_owned(),
        plugins: plugins
            .iter()
            .map(|name| ((*name).to_owned(), format!("sha256:{name}")))
            .collect(),
        trusted: BTreeMap::new(),
        signatures: plugins
            .iter()
            .filter(|_| verified)
            .map(|name| {
                (
                    (*name).to_owned(),
                    vanora_core::protocol::PluginSignatureStatus::Verified {
                        signer: "publisher".to_owned(),
                    },
                )
            })
            .collect(),
    }
}

#[test]
fn a_remote_tab_explains_where_to_decide_about_workspace_trust() {
    init_test_theme();
    let mut tab = test_tab(1);
    tab.remote_workspace = Some("/srv/project".into());
    let mut dispatch = test_slash_dispatcher();
    for command in ["trust", "restrict"] {
        // Asking the other computer would need an async runtime, which this test does not have.
        assert_eq!(
            dispatch(
                std::slice::from_mut(&mut tab),
                &format!("/workspace-trust {command}")
            ),
            SubmissionOutcome::Handled
        );
        // The notice wraps between words.
        let rows = draw_rows(&tab.app, &[test_tab(1)], 100, 40).0.join(" ");
        let visible = rows.split_whitespace().collect::<Vec<_>>().join(" ");
        let advice = format!("`vanora workspace-trust {command}` in /srv/project");
        assert!(visible.contains(&advice), "{visible}");
    }
}

#[test]
fn trust_reports_when_the_project_has_no_plugins() {
    let mut app = test_app();
    app.remote_access = Some(RemoteAccess::Owner);
    app.handle_worker_event(UiEvent::RemoteProjectPluginTrustLoaded(Ok(
        project_plugin_trust_snapshot(&[], true),
    )));
    assert!(app.trust_picker.is_none());
    assert_eq!(app.status, "No project plugins to trust");
}

#[test]
fn remote_project_plugin_trust_reuses_the_picker_and_submits_the_review() {
    let mut app = test_app();
    app.remote_access = Some(RemoteAccess::Owner);
    let snapshot = vanora_core::protocol::ProjectPluginTrust {
        workspace: "/core/workspace".to_owned(),
        plugins: vec![("demo".to_owned(), "sha256:host".to_owned())],
        trusted: BTreeMap::new(),
        signatures: BTreeMap::from([(
            "demo".to_owned(),
            vanora_core::protocol::PluginSignatureStatus::Verified {
                signer: "publisher".to_owned(),
            },
        )]),
    };
    app.handle_worker_event(UiEvent::RemoteProjectPluginTrustLoaded(
        Ok(snapshot.clone()),
    ));
    let picker = app
        .trust_picker
        .as_mut()
        .expect("same project trust picker opens");
    assert_eq!(picker.workspace, PathBuf::from(&snapshot.workspace));
    picker.selected = 0;
    assert!(matches!(
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 80),
        Action::SaveRemoteProjectPluginTrust(update)
            if update.workspace == snapshot.workspace && update.reviewed == snapshot.plugins && update.trusted
    ));
    assert!(app.trust_picker.is_none());
}

#[test]
fn trust_picker_will_not_approve_a_plugin_without_a_verified_signature() {
    let mut app = test_app();
    app.remote_access = Some(RemoteAccess::Owner);
    app.handle_worker_event(UiEvent::RemoteProjectPluginTrustLoaded(Ok(
        project_plugin_trust_snapshot(&["demo"], false),
    )));
    app.trust_picker
        .as_mut()
        .expect("the picker opens")
        .selected = 0;

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(
        app.trust_picker.is_some(),
        "the picker stays for another choice"
    );
    assert!(app.status.contains("verified signature"), "{}", app.status);
}

#[test]
fn trust_picker_escape_closes_without_saving() {
    let mut app = test_app();
    app.remote_access = Some(RemoteAccess::Owner);
    app.handle_worker_event(UiEvent::RemoteProjectPluginTrustLoaded(Ok(
        project_plugin_trust_snapshot(&["demo"], true),
    )));

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    assert!(app.trust_picker.is_none());
}

#[tokio::test]
async fn remote_session_import_starts_from_the_tui_file_and_requires_host_access() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("missing export.jsonl");
    let prompt = format!("/import {}", path.display());
    let mut tabs = [test_tab(1)];
    let mut mode = RemoteSessionMode {
        host: None,
        peer: RemotePeer::new("http://127.0.0.1:1", "test").unwrap(),
        access: RemoteAccess::Owner,
        model_catalog: Default::default(),
        keymap: keymap::KeymapCell::new(None),
        local: None,
    };
    tabs[0].app.remote_access = Some(RemoteAccess::Owner);
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let mut next_tab_id = 2;
    let mut sync_id = 0;
    let mut dispatch = |tabs: &mut [Tab]| {
        tabs[0].app.set_prompt(prompt.clone());
        PromptSubmission::new(prompt.clone()).dispatch(CommandContext {
            tabs,
            active_tab: 0,
            mode: &mut mode,
            event_tx: &event_tx,
            next_tab_id: &mut next_tab_id,
            next_agent_setting_sync_id: &mut sync_id,
        })
    };
    assert_eq!(dispatch(&mut tabs), SubmissionOutcome::Handled);
    let (tab_id, event) = events.recv().await.expect("the remote tab result");
    assert_eq!(tab_id, 1);
    let UiEvent::RemoteTabReady { result } = event else {
        panic!("expected the remote tab result");
    };
    assert!(matches!(*result, Err(error) if error.contains("missing export.jsonl")));

    tabs[0].app.remote_access = Some(RemoteAccess::Grant {
        grant_id: "share".to_owned(),
        session_id: "granted session".to_owned(),
        permission: RemoteGrantPermission::Full,
        expires_at_ms: None,
        participant_name: None,
    });
    assert_eq!(dispatch(&mut tabs), SubmissionOutcome::Blocked);
    assert!(events.try_recv().is_err());
}

#[test]
fn goal_only_recognizes_whole_control_words() {
    let mut tab = test_tab(1);
    let (tx, mut settings) = mpsc::unbounded_channel();
    tab.setting_tx = tx;
    let mut dispatch = test_slash_dispatcher();
    for objective in [
        "help",
        "edit X",
        "--tokens 7",
        "--turns 2 ship",
        "clear this",
        "pause before upload",
        "resume tests",
    ] {
        assert_eq!(
            dispatch(
                std::slice::from_mut(&mut tab),
                &format!("/goal {objective}")
            ),
            SubmissionOutcome::Handled
        );
        assert!(
            matches!(settings.try_recv(), Ok(SessionSettingRequest::Goal(input))
            if input == json!({"action":"set","objective":objective}))
        );
        tab.app.handle_worker_event(UiEvent::GoalCreationFinished {
            result: Ok("Goal set".into()),
        });
    }
}

#[test]
fn goal_enter_submits_partial_words_and_bare_goal_even_with_completions_open() {
    let (events, _) = mpsc::unbounded_channel();
    let (tx, mut settings) = mpsc::unbounded_channel();
    let mut tab = test_tab(1);
    tab.setting_tx = tx;
    let mut dispatch = test_slash_dispatcher();
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    for draft in ["/goal ", "/goal pa", "/goal edit"] {
        if draft == "/goal edit" {
            tab.app.goal_state = test_app_with_active_goal().goal_state;
            tab.app.state = RunState::Running;
        }
        tab.app.set_prompt(draft.to_owned());
        schedule_prompt_autocomplete(&mut tab.app, 1, None, &events, false);
        assert!(tab.app.prompt_autocomplete_menu.is_some());
        assert!(handle_prompt_autocomplete_key(&mut tab.app, enter).is_none());
        let Action::Submit(submission) = handle_key(&mut tab.app, enter, 80) else {
            panic!("expected the command exactly as typed");
        };
        assert_eq!(submission.text, draft.trim());
        assert_eq!(
            dispatch(std::slice::from_mut(&mut tab), &submission.text),
            SubmissionOutcome::Handled
        );
        if draft.ends_with("pa") {
            assert!(
                matches!(settings.try_recv(), Ok(SessionSettingRequest::Goal(input)) if input["objective"] == "pa")
            );
            tab.app.handle_worker_event(UiEvent::GoalCreationFinished {
                result: Ok("Goal set".into()),
            });
        } else if draft == "/goal edit" {
            assert_eq!(
                tab.app.goal_editor.as_ref().unwrap().text.query,
                "Ship /goal"
            );
        } else {
            assert!(settings.try_recv().is_err());
        }
    }
}

#[test]
fn goal_summary_is_visible_in_chat_while_idle_and_streaming() {
    init_test_theme();
    let mut app = test_app_with_active_goal();
    handle_tui_goal_command(&mut app, None, "/goal");
    let tabs = [test_tab(1)];
    let visible = draw_rows(&app, &tabs, 100, 40).0.join("\n");
    for expected in [
        "Status: active",
        "Objective: Ship /goal",
        "Tokens used:",
        "Commands: /goal edit, /goal pause, /goal resume, /goal clear",
    ] {
        assert!(visible.contains(expected), "{visible}");
    }
    let mut app = test_app();
    let tabs = [test_tab(1)];
    app.handle_agent_event(AgentEvent::AgentStart);
    app.handle_agent_event(AgentEvent::MessageStart {
        message: json!({"role": "assistant"}),
    });
    handle_tui_goal_command(&mut app, None, "/goal");
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "Before the query.\n\n".into(),
    });
    handle_tui_goal_command(&mut app, None, "/goal");
    let screen = |app: &App| draw_rows(app, &tabs, 100, 24).0.join("\n");
    let summary = "No goal is currently set.";
    assert!(screen(&app).contains(summary));
    app.handle_agent_event(AgentEvent::TextDelta {
        text: format!("{}Latest output.", "More output.\n\n".repeat(30)),
    });
    let latest = screen(&app);
    assert!(latest.contains("Latest output."), "{latest}");
    assert!(!latest.contains(summary), "{latest}");
    let history = draw_rows(&app, &tabs, 100, 120).0.join("\n");
    assert_eq!(history.matches(summary).count(), 2);
    let first = history.find(summary).unwrap();
    let before = history.find("Before the query.").unwrap();
    let second = history[before..].find(summary).unwrap() + before;
    assert!(first < before, "{history}");
    assert!(before < second, "{history}");
    assert!(second < history.find("More output.").unwrap(), "{history}");
}

#[test]
fn checkpoint_picker_previews_the_selected_scope_before_confirming() {
    use vanora_core::protocol::{CheckpointPoint, CheckpointReply, CheckpointScope};
    let mut tab = test_tab(1);
    let (tx, mut rx) = mpsc::unbounded_channel();
    tab.setting_tx = tx;
    assert_eq!(
        test_slash_dispatcher()(std::slice::from_mut(&mut tab), "/checkpoint"),
        SubmissionOutcome::Handled
    );
    let Ok(SessionSettingRequest::Checkpoint(request)) = rx.try_recv() else {
        panic!("list request missing")
    };
    assert_eq!(request, CheckpointRequest::List);
    let app = &mut tab.app;
    app.checkpoint_finished(
        request,
        Ok(CheckpointReply::List {
            points: vec![CheckpointPoint {
                id: "first".into(),
                label: "Create".into(),
                files: true,
            }],
        }),
    );
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    for code in [KeyCode::Enter, KeyCode::Down, KeyCode::Down] {
        assert!(matches!(handle_key(app, key(code), 80), Action::None));
    }
    let Action::Checkpoint(request) = handle_key(app, key(KeyCode::Enter), 80) else {
        panic!("preview request missing")
    };
    let restore = |confirmation| CheckpointRequest::Restore {
        target_id: "first".into(),
        scope: CheckpointScope::Files,
        confirmation,
    };
    assert_eq!(request, restore(None));
    app.checkpoint_finished(
        request,
        Ok(CheckpointReply::Confirm {
            confirmation: "token".into(),
            message: "Review".into(),
            files: Vec::new(),
        }),
    );
    assert!(
        matches!(handle_key(app,key(KeyCode::Enter),80),Action::Checkpoint(request) if request==restore(Some("token".into())))
    );
}

#[test]
fn plan_command_requests_plan_actions() {
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    assert!(handle_tui_plan_command(
        &mut app,
        Some(&setting_tx),
        "/plan"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Plan(input)) if input["action"] == "toggle"
    ));
    assert_eq!(app.status, "Updating plan mode…");
    assert!(handle_tui_plan_command(
        &mut app,
        Some(&setting_tx),
        "/plan status"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Plan(input)) if input["action"] == "status"
    ));
    assert_eq!(app.status, "Checking plan mode…");
    app.state = RunState::Running;
    app.plan_active = true;
    assert!(handle_tui_plan_command(
        &mut app,
        Some(&setting_tx),
        "/plan status"
    ));
    assert!(setting_rx.try_recv().is_err());
    assert!(app.status.contains("Plan mode: on"), "{}", app.status);
    app.state = RunState::Editing;
    assert!(handle_tui_plan_command(
        &mut app,
        Some(&setting_tx),
        "/plan on"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Plan(input)) if input["action"] == "on"
    ));
    assert_eq!(app.status, "Updating plan mode…");
    assert!(handle_tui_plan_command(
        &mut app,
        Some(&setting_tx),
        "/plan off"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Plan(input)) if input["action"] == "off"
    ));
    assert!(handle_tui_plan_command(
        &mut app,
        Some(&setting_tx),
        "/plan set 1. Add the gate"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Plan(input))
            if input["action"] == "set" && input["plan"] == "1. Add the gate"
    ));
}

#[test]
fn goal_command_requests_lifecycle_actions() {
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app_with_active_goal();

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal pause"
    ));
    match setting_rx.try_recv().expect("pause request") {
        SessionSettingRequest::Goal(input) => {
            assert_eq!(input["action"], "pause");
        }
        _ => panic!("expected a goal request"),
    }
    assert_eq!(app.status, "Pausing goal…");

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal resume"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Goal(input)) if input["action"] == "resume"
    ));

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal clear"
    ));
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Goal(input)) if input["action"] == "clear"
    ));

    app.goal_state = GoalState::default();
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal improve benchmark coverage"
    ));
    match setting_rx.try_recv().expect("set request") {
        SessionSettingRequest::Goal(input) => {
            assert_eq!(input["action"], "set");
            assert_eq!(input["objective"], "improve benchmark coverage");
        }
        _ => panic!("expected a goal request"),
    }

    let mut app = test_app_with_active_goal();
    app.goal_state.goal.as_mut().unwrap().status = GoalStatus::Completed;
    handle_tui_goal_command(&mut app, Some(&setting_tx), "/goal --tokens 50000 new");
    assert!(
        matches!(setting_rx.try_recv(), Ok(SessionSettingRequest::Goal(input))
        if input["action"] == "set" && input["objective"] == "--tokens 50000 new")
    );
}

#[test]
fn goal_command_handles_missing_goals_and_running_edits() {
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app();
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal pause"
    ));
    assert_eq!(app.status, "No goal is currently set.");
    assert!(setting_rx.try_recv().is_err());

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal edit"
    ));
    assert_eq!(app.status, "Create a goal before editing it.");

    let mut app = test_app_with_active_goal();
    app.state = RunState::Running;
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal pause"
    ));
    assert!(
        matches!(setting_rx.try_recv(), Ok(SessionSettingRequest::Goal(input)) if input["action"] == "pause")
    );
}

#[test]
fn goal_replacement_confirms_each_unfinished_status_and_preserves_the_objective() {
    init_test_theme();
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    for status in [
        GoalStatus::Active,
        GoalStatus::Paused,
        GoalStatus::Blocked,
        GoalStatus::UsageLimited,
        GoalStatus::BudgetLimited,
    ] {
        let mut app = test_app_with_active_goal();
        app.goal_state.goal.as_mut().unwrap().status = status;
        let goal_id = app.goal_state.current().unwrap().id;
        let command = "/goal --tokens 900 --turns 4 Finish tests";
        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            command
        ));
        let rows = widgets::overlays::transcript_overlay(&app, 80);
        let text = strip_ansi(&text::to_ansi(&rows));
        assert!(
            text.contains("Replace goal?")
                && text.contains("Finish tests")
                && text.contains("Ship /goal"),
            "{text}"
        );
        assert!(setting_rx.try_recv().is_err());
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Esc), 80),
            Action::None
        ));
        assert!(app.goal_confirmation.is_none());
        assert!(setting_rx.try_recv().is_err());

        assert!(handle_tui_goal_command(
            &mut app,
            Some(&setting_tx),
            command
        ));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Enter), 80),
            Action::ConfirmGoal
        ));
        confirm_goal(&mut app, &setting_tx);
        assert!(
            matches!(setting_rx.try_recv(), Ok(SessionSettingRequest::Goal(input))
                if input == serde_json::json!({
                    "action": "replace", "expected_goal_id": goal_id,
                    "objective": "--tokens 900 --turns 4 Finish tests",
                })
            )
        );
    }
}

#[test]
fn restored_goal_offers_resume_once_and_dismisses_an_outdated_confirmation() {
    let mut app = test_app_with_active_goal();
    app.goal_state.goal.as_mut().unwrap().status = GoalStatus::Blocked;
    let snapshot = |goal| UiEvent::AgentState {
        goal_and_todos: Some((goal, TodoState::default())),
        plan_active: false,
        permission_preset: None,
        permission: None,
    };
    let mut planning = test_app_with_active_goal();
    planning.handle_worker_event(UiEvent::AgentState {
        goal_and_todos: Some((app.goal_state.clone(), TodoState::default())),
        plan_active: true,
        permission_preset: None,
        permission: None,
    });
    assert!(planning.goal_confirmation.is_none());
    for status in [
        GoalStatus::Active,
        GoalStatus::Completed,
        GoalStatus::BudgetLimited,
    ] {
        let mut other = test_app_with_active_goal();
        other.goal_state.goal.as_mut().unwrap().status = status;
        other.handle_worker_event(snapshot(other.goal_state.clone()));
        assert!(other.goal_confirmation.is_none(), "{status:?}");
    }
    app.handle_worker_event(snapshot(app.goal_state.clone()));
    assert!(matches!(
        app.goal_confirmation.as_ref().map(|prompt| &prompt.action),
        Some(GoalConfirmationAction::Resume)
    ));
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    confirm_goal(&mut app, &setting_tx);
    assert!(
        matches!(setting_rx.try_recv(), Ok(SessionSettingRequest::Goal(input))
        if input["action"] == "resume" && input["expected_goal_id"] == app.goal_state.current().unwrap().id)
    );

    app.handle_worker_event(snapshot(app.goal_state.clone()));
    assert!(app.goal_confirmation.is_none());
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal Another"
    ));
    let mut updated = app.goal_state.clone();
    updated.goal.as_mut().unwrap().id += 1;
    app.handle_agent_event(AgentEvent::GoalTodoStateChanged {
        goal: updated.clone(),
        todos: TodoState::default(),
    });
    assert!(app.goal_confirmation.is_none());
    app.handle_worker_event(UiEvent::GoalChanged {
        message: "Goal updated".to_owned(),
    });
    app.handle_worker_event(UiEvent::AgentState {
        goal_and_todos: None,
        plan_active: true,
        permission_preset: None,
        permission: None,
    });
    assert_eq!(app.goal_state, updated);
}

#[test]
fn startup_resources_list_context_skills_prompts_and_themes() {
    init_test_theme();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("AGENTS.md"), "instructions\n").unwrap();
    std::fs::write(workspace.path().join("CLAUDE.md"), "instructions\n").unwrap();
    let mut app = test_app();
    app.startup_context = Some(startup_context_files(Some(workspace.path())));
    app.handle_worker_event(UiEvent::PromptCommandsLoaded(json!({
        "commands": [
            {"name": "plan", "description": "Plan work", "source": "prompt"},
            {"name": "skill:review", "description": "Review a diff", "source": "skill"},
            {"name": "deploy", "description": "Deploy", "source": "plugin"},
        ],
    })));

    let resources = &app.startup_resources;
    let labels = resources
        .iter()
        .map(|(label, _)| label.as_str())
        .collect::<Vec<_>>();
    assert_eq!(labels, ["Context", "Skills", "Prompts", "Themes"]);
    assert_eq!(resources[0].1, ["AGENTS.md", "CLAUDE.md"]);
    assert_eq!(resources[1].1, ["review"]);
    assert_eq!(resources[2].1, ["plan"]);
    assert!(resources[3].1.iter().any(|name| name == "dark"));
    assert!(resources[3].1.iter().any(|name| name == "light"));
    assert!(
        startup_context_files(None).is_empty(),
        "an untrusted workspace loads no context files"
    );
}

#[test]
fn the_core_catalog_fills_prompt_completions_and_skill_commands_can_be_hidden() {
    let catalog = json!({
        "commands": [
            {"name": "plan", "description": "Plan work", "argumentHint": "[scope]", "source": "prompt"},
            {"name": "skill:review", "description": "Review a diff", "source": "skill"},
            {"name": "deploy", "description": "", "source": "plugin"},
        ],
    });
    let mut app = test_app();
    app.enable_skill_commands = true;
    app.handle_worker_event(UiEvent::PromptCommandsLoaded(catalog.clone()));
    let item = |app: &App, value: &str| {
        app.prompt_resource_items
            .iter()
            .find(|item| item.value == value)
            .map(|item| item.description.clone())
    };
    assert_eq!(item(&app, "plan").as_deref(), Some("[scope] · Plan work"));
    assert_eq!(item(&app, "skill:review").as_deref(), Some("Review a diff"));
    assert_eq!(item(&app, "deploy").as_deref(), Some("Plugin command"));

    app.enable_skill_commands = false;
    app.handle_worker_event(UiEvent::PromptCommandsLoaded(catalog));
    assert!(item(&app, "plan").is_some());
    assert!(
        !app.prompt_resource_items
            .iter()
            .any(|item| item.value.starts_with("skill:")),
        "turning skill commands off drops skill completions but keeps prompt templates"
    );
}

#[test]
fn context_reload_status_reports_changed_unchanged_and_failure() {
    let mut app = test_app();
    app.reload_status_pending = Some("Reloaded resources".to_owned());
    app.handle_worker_event(UiEvent::ContextReloadFinished {
        changed: true,
        error: None,
    });
    assert!(app.status.contains("Reloaded resources"));
    assert!(app.status.contains("context/instruction files reloaded"));

    app.reload_status_pending = Some("Reloaded resources".to_owned());
    app.handle_worker_event(UiEvent::ContextReloadFinished {
        changed: false,
        error: None,
    });
    assert!(app.status.contains("context/instruction files unchanged"));

    app.reload_status_pending = Some("Reloaded resources".to_owned());
    app.handle_worker_event(UiEvent::ContextReloadFinished {
        changed: false,
        error: Some("permission denied".to_owned()),
    });
    assert!(app.status.contains("were not reloaded"));
}

#[test]
fn remote_reload_installs_the_host_catalog_and_reports_context() {
    let mut app = test_app();
    app.reload_status_pending = Some("keybindings reloaded".to_owned());
    app.handle_worker_event(UiEvent::RemoteWorkspaceReloadFinished(Ok(
        vanora_core::protocol::ReloadWorkspaceResourcesResult {
            context_changed: true,
            command_catalog: json!({
                "commands": [{"name": "fresh", "description": "Fresh prompt", "source": "prompt"}],
            }),
        },
    )));
    assert_eq!(app.prompt_resource_items[0].value, "fresh");
    assert!(app.status.contains("context/instruction files reloaded"));
    assert!(app.status.contains("keybindings reloaded"));
    assert!(app.reload_status_pending.is_none());
}

#[test]
fn manual_compaction_leaves_the_prompt_available_for_the_next_draft() {
    let mut tab = test_tab(1);
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    tab.setting_tx = setting_tx;
    let command = "/compact keep decisions";

    assert_eq!(
        test_slash_dispatcher()(std::slice::from_mut(&mut tab), command),
        SubmissionOutcome::Handled
    );
    assert!(matches!(
        setting_rx.try_recv(),
        Ok(SessionSettingRequest::Compact(request))
            if request.custom_instructions.as_deref() == Some("keep decisions")
    ));
    let app = &mut tab.app;
    assert!(app.manual_compaction_pending);
    assert_eq!(app.state, RunState::Running);
    assert!(app.prompt.is_empty());

    handle_key(
        app,
        KeyEvent::new(KeyCode::Char('下'), KeyModifiers::NONE),
        80,
    );
    assert!(route_bracketed_paste(app, "一步"));
    assert_eq!(app.expanded_prompt(), "下一步");

    app.set_prompt(command.to_owned());
    app.handle_worker_event(UiEvent::ManualCompactionFinished {
        result: Some(CompactResult {
            summary: None,
            tokens_before: 1000,
            estimated_tokens_after: 400,
            first_kept_entry_id: None,
            retained_messages: 4,
            usage: None,
        }),
        error: None,
        uncertain: false,
    });
    assert_eq!(app.prompt, command);
    assert_eq!(app.state, RunState::Editing);
}

#[test]
fn reload_refuses_active_runs_and_compaction() {
    let mut app = test_app();
    assert_eq!(reload_block_reason(&app), None);

    app.state = RunState::Running;
    assert_eq!(
        reload_block_reason(&app),
        Some("Reload is unavailable while a run is active")
    );

    app.state = RunState::Editing;
    app.manual_compaction_pending = true;
    assert_eq!(
        reload_block_reason(&app),
        Some("Reload is unavailable while compaction is active")
    );

    app.manual_compaction_pending = false;
    app.bash_running = true;
    assert_eq!(
        reload_block_reason(&app),
        Some("Reload is unavailable while a bash command is running")
    );
    app.bash_running = false;

    assert_eq!(reload_warning_summary(&[]), "");
    assert_eq!(
        reload_warning_summary(&["theme bad".to_owned(), "key bad".to_owned()]),
        " · 2 warning(s): theme bad; key bad"
    );
}

#[tokio::test]
async fn find_opens_the_conversation_search_on_its_text() {
    let mut tabs = [test_tab(1)];
    tabs[0].app.state = RunState::Running;
    let mut mode = RemoteSessionMode {
        host: None,
        peer: RemotePeer::new("http://127.0.0.1:1", "test").unwrap(),
        access: RemoteAccess::Owner,
        model_catalog: Default::default(),
        keymap: keymap::KeymapCell::new(None),
        local: None,
    };
    let (event_tx, _) = mpsc::unbounded_channel();
    let mut sync_id = 1;
    tabs[0].app.set_prompt("/find  footer gap ".to_owned());
    let outcome = PromptSubmission::new("/find  footer gap ".to_owned()).dispatch(CommandContext {
        tabs: &mut tabs,
        active_tab: 0,
        mode: &mut mode,
        event_tx: &event_tx,
        next_tab_id: &mut 2,
        next_agent_setting_sync_id: &mut sync_id,
    });
    assert_eq!(outcome, SubmissionOutcome::Handled);
    let app = &tabs[0].app;
    assert_eq!(
        app.search.as_ref().map(|search| search.query.as_str()),
        Some("footer gap")
    );
    assert!(
        app.search_pending_refresh,
        "the matches are found once a frame reports the text"
    );
    assert!(app.prompt.is_empty(), "the command leaves the prompt");
}

#[tokio::test]
async fn search_opens_the_history_page_with_its_query() {
    init_test_theme();
    let directory = tempfile::tempdir().unwrap();
    let mut tabs = vec![test_tab(1)];
    // The agent may be working: the search reads other, saved sessions.
    tabs[0].app.state = RunState::Running;
    let mut mode = RemoteSessionMode {
        host: None,
        peer: RemotePeer::new("http://127.0.0.1:1", "test").unwrap(),
        access: RemoteAccess::Owner,
        model_catalog: Default::default(),
        keymap: keymap::KeymapCell::new(None),
        local: None,
    };
    let (event_tx, _) = mpsc::unbounded_channel();
    let mut next_tab_id = 2;
    let mut sync_id = 1;
    let mut active_tab = 0;
    let mut dispatch = |tabs: &mut Vec<Tab>,
                        active_tab: &mut usize,
                        mode: &mut RemoteSessionMode,
                        prompt: &str| {
        tabs[*active_tab].app.set_prompt(prompt.to_owned());
        let outcome = PromptSubmission::new(prompt.to_owned()).dispatch(CommandContext {
            tabs: tabs.as_mut_slice(),
            active_tab: *active_tab,
            mode,
            event_tx: &event_tx,
            next_tab_id: &mut next_tab_id,
            next_agent_setting_sync_id: &mut sync_id,
        });
        if let Some(query) = tabs[*active_tab].app.pending_history_search.take() {
            history_search::open_tab(tabs, active_tab, &mut next_tab_id, mode, &event_tx, &query);
        }
        outcome
    };

    // A tab without host access says why there is nothing to search.
    assert_eq!(
        dispatch(&mut tabs, &mut active_tab, &mut mode, "/search"),
        SubmissionOutcome::Handled
    );
    assert_eq!(tabs.len(), 1);
    assert!(tabs[0].app.history_search.is_none());
    assert!(
        tabs[0].app.status.starts_with("History search requires"),
        "{}",
        tabs[0].app.status
    );

    tabs[0].app.workspace_root = Some(directory.path().to_path_buf());
    tabs[0].app.remote_access = Some(RemoteAccess::Owner);
    tabs[0].remote_session_id = Some(SessionId::new().to_string());
    assert_eq!(
        dispatch(&mut tabs, &mut active_tab, &mut mode, "/search"),
        SubmissionOutcome::Handled
    );
    assert_eq!(tabs.len(), 2, "the search opens in a tab of its own");
    assert_eq!(active_tab, 1);
    assert!(
        tabs[0].app.history_search.is_none(),
        "the original session tab stays as it was"
    );
    assert!(tabs[1].history_search_tab);
    let browser = tabs[1].app.history_search.as_ref().expect("the page opens");
    assert!(
        browser.wake_at().is_some_and(|due| due <= Instant::now()),
        "an empty query lists sessions without waiting"
    );
    let (rows, _) = draw_rows(&tabs[1].app, &tabs, 80, 12);
    assert!(
        rows[7].contains("Searching saved sessions"),
        "the empty page immediately asks for every session: {rows:?}"
    );
    assert!(
        tabs[0].app.prompt.is_empty(),
        "the command leaves the prompt"
    );

    // A query is searched as the page opens, in its own tab again.
    active_tab = 0;
    assert_eq!(
        dispatch(
            &mut tabs,
            &mut active_tab,
            &mut mode,
            "/search  footer gap "
        ),
        SubmissionOutcome::Handled
    );
    assert_eq!(tabs.len(), 3);
    assert_eq!(active_tab, 2);
    let browser = tabs[2].app.history_search.as_ref().expect("the page opens");
    assert!(browser.wake_at().is_none(), "the query does not wait");
    let (rows, _) = draw_rows(&tabs[2].app, &tabs, 80, 12);
    assert!(
        rows[5].trim_start().starts_with("│ ⌕ footer gap▏"),
        "{rows:?}"
    );

    // A one-session share does not grant access to host-wide history search.
    active_tab = 0;
    tabs[0].app.remote_access = Some(RemoteAccess::Grant {
        grant_id: "grant".to_owned(),
        session_id: SessionId::new().to_string(),
        permission: vanora_core::remote::RemoteGrantPermission::Full,
        expires_at_ms: None,
        participant_name: None,
    });
    assert_eq!(
        dispatch(&mut tabs, &mut active_tab, &mut mode, "/search"),
        SubmissionOutcome::Blocked
    );
    assert!(tabs[0].app.pending_history_search.is_none());
}

#[test]
fn goal_editor_saves_literal_text_and_preserves_drafts_after_failure_or_cancel() {
    let (setting_tx, mut settings) = mpsc::unbounded_channel();
    let mut app = test_app_with_active_goal();
    let title = "--tokens 2 修復日本語";
    let goal = app.goal_state.goal.as_mut().unwrap();
    goal.title = title.into();
    let id = goal.id;
    app.set_prompt("a separate composer draft".into());
    handle_tui_goal_command(&mut app, Some(&setting_tx), "/goal edit");
    let editor = app.goal_editor.as_ref().unwrap();
    assert_eq!(editor.text.query, title);
    assert_eq!(editor.text.cursor, title.graphemes(true).count());
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    route_bracketed_paste(&mut app, "\nfinish these tests");
    let title = format!("{title}\nfinish these tests");
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Enter), 80),
        Action::SaveGoalEdit
    ));
    save_goal_edit(&mut app, &setting_tx);
    assert!(
        matches!(settings.try_recv(), Ok(SessionSettingRequest::Goal(input))
        if input == json!({"action":"edit","expected_goal_id":id,"objective":title}))
    );
    app.handle_worker_event(UiEvent::GoalEditFinished {
        goal_id: id,
        result: Err("file is unavailable".into()),
    });
    assert_eq!(app.goal_editor.as_ref().unwrap().text.query, title);
    app.state = RunState::Running;
    assert!(matches!(
        handle_key(&mut app, key(KeyCode::Esc), 80),
        Action::None
    ));
    assert!(app.goal_editor.is_none());
    assert_eq!(app.prompt, "a separate composer draft");
    assert_eq!(app.state, RunState::Running);
}

#[test]
fn file_backed_goal_editor_loads_the_full_objective_and_ignores_canceled_reads() {
    let (tx, mut settings) = mpsc::unbounded_channel();
    let mut app = test_app_with_active_goal();
    let goal = app.goal_state.goal.as_mut().unwrap();
    goal.objective_file = Some(uuid::Uuid::new_v4());
    let id = goal.id;
    let request_read = |app: &mut App| {
        handle_tui_goal_command(app, Some(&tx), "/goal edit");
    };
    let objective = "First line\n--tokens 7\n/goal clear";
    request_read(&mut app);
    assert!(
        matches!(settings.try_recv(), Ok(SessionSettingRequest::Goal(input)) if input == json!({"action":"read_objective","expected_goal_id":id}))
    );
    assert!(!prompt_editor_active(&app));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));
    app.handle_worker_event(UiEvent::GoalObjectiveLoaded {
        goal_id: id,
        result: Ok(objective.into()),
    });
    assert!(app.goal_editor.is_none());
    request_read(&mut app);
    assert!(settings.try_recv().is_ok());
    app.handle_worker_event(UiEvent::GoalObjectiveLoaded {
        goal_id: id,
        result: Err("Cannot read file".into()),
    });
    assert!(app.goal_editor.is_none());
    assert!(app.status.contains("Cannot read file"));
    request_read(&mut app);
    assert!(settings.try_recv().is_ok());
    app.handle_worker_event(UiEvent::GoalObjectiveLoaded {
        goal_id: id,
        result: Ok(objective.into()),
    });
    assert_eq!(app.goal_editor.as_ref().unwrap().text.query, objective);
    save_goal_edit(&mut app, &tx);
    assert!(
        matches!(settings.try_recv(), Ok(SessionSettingRequest::Goal(input)) if input["objective"] == objective && input["expected_goal_id"] == id)
    );
    app.handle_worker_event(UiEvent::GoalEditFinished {
        goal_id: id,
        result: Ok("Saved".into()),
    });
    assert!(app.goal_editor.is_none());

    request_read(&mut app);
    assert!(settings.try_recv().is_ok());
    let mut replacement = app.goal_state.clone();
    replacement.goal.as_mut().unwrap().id += 1;
    app.handle_worker_event(UiEvent::AgentState {
        goal_and_todos: Some((replacement, TodoState::default())),
        plan_active: false,
        permission_preset: None,
        permission: None,
    });
    app.handle_worker_event(UiEvent::GoalObjectiveLoaded {
        goal_id: id,
        result: Ok(objective.into()),
    });
    assert!(app.goal_editor.is_none());
    assert!(prompt_editor_active(&app));
}

#[test]
fn goal_creation_keeps_images_through_confirmation_and_expands_pasted_text() {
    let (setting_tx, mut settings) = mpsc::unbounded_channel();
    let mut app = test_app_with_active_goal();
    let image =
        RawImageContent::from_image_bytes(&STANDARD.decode(test_png_base64()).unwrap()).unwrap();
    app.pending_images.push(image.clone());
    app.set_prompt("/goal ".into());
    let pasted = "Review this change\n".repeat(20);
    app.insert_prompt_paste(&pasted);
    let Action::Submit(submission) = handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    ) else {
        panic!("expected command submission");
    };
    handle_tui_goal_command(&mut app, Some(&setting_tx), &submission.text);
    assert!(app.goal_confirmation.is_some());
    assert_eq!(app.pending_images.as_slice(), std::slice::from_ref(&image));
    confirm_goal(&mut app, &setting_tx);
    assert!(
        matches!(settings.try_recv(), Ok(SessionSettingRequest::Goal(input))
        if input["objective"] == pasted.trim() && input["images"] == json!([image.to_rpc_value()]))
    );
    app.handle_worker_event(UiEvent::GoalCreationFinished {
        result: Err("Disk full".into()),
    });
    assert_eq!(app.expanded_prompt().trim(), submission.text);
    assert_eq!(app.pending_images.as_slice(), std::slice::from_ref(&image));
    handle_tui_goal_command(&mut app, Some(&setting_tx), &submission.text);
    confirm_goal(&mut app, &setting_tx);
    assert!(matches!(
        settings.try_recv(),
        Ok(SessionSettingRequest::Goal(_))
    ));
    app.handle_worker_event(UiEvent::GoalCreationFinished {
        result: Ok("Goal updated".into()),
    });
    assert!(app.prompt.is_empty());
    assert!(app.pending_images.is_empty());
}

#[test]
fn goal_treats_a_folded_paste_of_a_control_word_as_objective_text() {
    let (tx, mut settings) = mpsc::unbounded_channel();
    let mut app = test_app();
    app.set_prompt("/goal ".into());
    app.insert_prompt_paste(&format!("pause{}", "\n".repeat(20)));
    assert!(!app.prompt_pastes.is_empty());
    let Action::Submit(submission) = handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        80,
    ) else {
        panic!("expected goal submission");
    };
    handle_tui_goal_command(&mut app, Some(&tx), &submission.text);
    assert!(
        matches!(settings.try_recv(), Ok(SessionSettingRequest::Goal(input)) if input == json!({"action":"set","objective":"pause"}))
    );
    app.handle_worker_event(UiEvent::GoalCreationFinished {
        result: Ok("Goal set".into()),
    });
    assert!(app.prompt.is_empty());
}

fn installed_tui_plugin_fixture(directory: &Path, id: &str) -> PathBuf {
    let root = directory.join("plugins").join(id);
    std::fs::create_dir_all(&root).unwrap();
    let manifest = json!({
        "apiVersion": 2,
        "id": id,
        "name": "Demo plugin",
        "version": "1.0.0",
        "runtime": { "kind": "wasm", "entry": "plugin.wasm" },
        "provides": ["demo.agent"],
        "configSchema": {
            "type": "object",
            "properties": { "greeting": { "type": "string", "default": "hi" } }
        }
    });
    std::fs::write(root.join("plugin.json"), manifest.to_string()).unwrap();
    std::fs::write(root.join("plugin.wasm"), b"fixture component").unwrap();
    let digest = test_plugin_digest(&root);
    std::fs::write(
        directory.join("plugins.lock"),
        json!({
            "lockVersion": 1,
            "plugins": {
                id: {
                    "version": "1.0.0",
                    "source": "test",
                    "sha256": digest,
                    "approvedPermissionsHash": "sha256:test",
                    "enabled": true
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    root
}

fn test_plugin_digest(root: &Path) -> String {
    fn collect(root: &Path, directory: &Path, files: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let file_type = entry.file_type().unwrap();
            if file_type.is_dir() {
                collect(root, &path, files);
            } else if file_type.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                files.push((relative, std::fs::read(&path).unwrap()));
            }
        }
    }
    let mut files = Vec::new();
    collect(root, root, &mut files);
    files.sort_by(|left, right| left.0.cmp(&right.0));
    let mut hasher = Sha256::new();
    hasher.update((files.len() as u64).to_le_bytes());
    for (relative, bytes) in files {
        hasher.update((relative.len() as u64).to_le_bytes());
        hasher.update(relative.as_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    let hex = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("sha256:{hex}")
}

fn host_fixture(user: &Path, im_path: &Path, workspace: &Path) -> HostContext {
    HostContext {
        plugin: "demo".to_owned(),
        user_config_dir: Some(user.to_path_buf()),
        im_path: im_path.to_path_buf(),
        cwd: workspace.to_string_lossy().into_owned(),
        workspace_root: Some(workspace.to_path_buf()),
        models: vec!["openai/gpt-4o".to_owned(), "anthropic/claude".to_owned()],
        model: Some("openai/gpt-4o".to_owned()),
        local: false,
        im_control: None,
        im_test: None,
    }
}

#[tokio::test]
async fn tui_plugin_setup_reads_config_channels_workspaces_and_models() {
    let user = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let workspace = project.path().canonicalize().unwrap();
    installed_tui_plugin_fixture(user.path(), "demo");
    let im_path = user.path().join("im.json");
    std::fs::write(
        &im_path,
        json!({
            "owners": ["telegram:owner"],
            "channels": [
                {
                    "name": "telegram",
                    "adapter": "telegram",
                    "managed": true,
                    "agentService": "demo.agent",
                    "presentationService": "demo.present",
                    "behaviorService": "demo.behavior"
                },
                { "name": "discord", "adapter": "discord", "enabled": false }
            ]
        })
        .to_string(),
    )
    .unwrap();
    WorkspaceTrustStore::new(user.path())
        .set(&workspace, true)
        .unwrap();

    let host = host_fixture(user.path(), &im_path, &workspace);
    let setup = host.run(HostOperation::PluginSetup).await.unwrap();

    assert_eq!(setup["config"], json!({ "greeting": "hi" }));
    let channels = setup["channels"].as_array().expect("channels");
    assert_eq!(channels.len(), 2);
    assert_eq!(channels[0]["name"], "telegram");
    assert_eq!(channels[0]["platform"], "telegram");
    assert_eq!(channels[0]["service"], "demo.agent");
    assert_eq!(channels[0]["agentService"], "demo.agent");
    assert_eq!(channels[0]["presentationService"], "demo.present");
    assert_eq!(channels[0]["behaviorService"], "demo.behavior");
    assert_eq!(channels[0]["enabled"], true);
    assert_eq!(channels[0]["managed"], true);
    assert_eq!(channels[0]["status"], Value::Null);
    assert_eq!(channels[1]["name"], "discord");
    assert_eq!(channels[1]["enabled"], false);

    let workspaces = setup["workspaces"].as_array().expect("workspaces");
    let current = workspaces
        .iter()
        .find(|row| row["current"] == true)
        .expect("the session workspace is listed as current");
    assert_eq!(current["cwd"], workspace.to_string_lossy().as_ref());
    assert_eq!(current["trusted"], true);
    assert_eq!(
        setup["models"],
        json!(["openai/gpt-4o", "anthropic/claude"])
    );
    assert_eq!(setup["model"], "openai/gpt-4o");
    assert_eq!(setup["dashboard"], Value::Null);
}

#[tokio::test]
async fn tui_plugin_apply_persists_config_and_rejects_background_mutation() {
    let user = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let workspace = project.path().canonicalize().unwrap();
    installed_tui_plugin_fixture(user.path(), "demo");
    let im_path = user.path().join("im.json");
    let host = host_fixture(user.path(), &im_path, &workspace);

    let apply = HostOperation::PluginApply {
        config: json!({ "greeting": "hello" }),
        bindings: None,
    };
    assert!(apply.ensure_user_initiated(true).is_ok());
    let error = apply
        .ensure_user_initiated(false)
        .expect_err("a delivered result must not mutate the host");
    assert!(format!("{error:#}").contains("direct user interaction"));

    let response = host.run(apply).await.unwrap();
    assert_eq!(response["applied"], true);
    assert_eq!(response["config"]["greeting"], "hello");
    assert_eq!(
        vanora_core::runtime::plugins::configure::read(user.path(), "demo")
            .unwrap()
            .get("greeting")
            .and_then(Value::as_str),
        Some("hello")
    );
}

#[test]
fn tui_plugin_host_operations_refuse_unsupported_params() {
    for request in [
        json!({
            "id": "setup",
            "operation": "pluginSetup",
            "params": { "path": "/etc/passwd" }
        }),
        json!({ "id": "setup", "operation": "pluginSetup", "limit": 4 }),
        json!({
            "id": "apply",
            "operation": "pluginApply",
            "params": { "config": {}, "credentials": "secret" }
        }),
        json!({
            "id": "apply",
            "operation": "pluginApply",
            "params": {
                "config": {},
                "bindings": {
                    "service": "demo.agent",
                    "channels": [],
                    "executable": "/bin/sh"
                }
            }
        }),
        json!({
            "id": "apply",
            "operation": "pluginApply",
            "params": { "bindings": { "service": "demo.agent", "channels": [] } }
        }),
        json!({
            "id": "message",
            "operation": "testMessage",
            "params": { "service": "demo.agent", "text": "hi", "path": "/tmp" }
        }),
        json!({
            "id": "message",
            "operation": "testMessage",
            "params": { "service": "demo.agent" }
        }),
    ] {
        assert!(
            HostRequest::parse_for_test(request.clone()).is_err(),
            "unsupported params were accepted: {request}"
        );
    }

    for request in [
        json!({ "id": "setup", "operation": "pluginSetup" }),
        json!({
            "id": "apply",
            "operation": "pluginApply",
            "params": { "config": { "greeting": "hi" } }
        }),
        json!({
            "id": "message",
            "operation": "testMessage",
            "params": { "service": "demo.agent", "text": "hello" }
        }),
    ] {
        assert!(
            HostRequest::parse_for_test(request.clone()).is_ok(),
            "valid host request was rejected: {request}"
        );
    }
}

#[rstest::rstest]
#[case::auto_compact("/auto-compact", AutoAgentSetting::Compaction, true)]
#[case::auto_retry("/auto-retry", AutoAgentSetting::Retry, true)]
#[case::ultracode("/ultracode", AutoAgentSetting::Ultracode, false)]
fn agent_setting_slash_commands_toggle_set_and_report_status(
    #[case] command: &str,
    #[case] setting: AutoAgentSetting,
    #[case] initial: bool,
) {
    let (setting_tx, mut settings) = mpsc::unbounded_channel();
    let mut app = test_app();
    let current = |app: &App| match setting {
        AutoAgentSetting::Compaction => app.auto_compaction_enabled,
        AutoAgentSetting::Retry => app.auto_retry_enabled,
        AutoAgentSetting::Ultracode => app.ultracode_enabled,
    };
    assert_eq!(current(&app), initial);

    // Bare command toggles the switch when idle.
    let toggled = !initial;
    assert!(handle_tui_agent_setting_command(
        &mut app,
        &setting_tx,
        command,
        1
    ));
    let Ok(SessionSettingRequest::Agent(request)) = settings.try_recv() else {
        panic!("expected Agent setting request for {command}");
    };
    assert!(request.setting == setting);
    assert_eq!(request.enabled, toggled);

    app.handle_worker_event(UiEvent::AgentSettingFinished {
        command: command.to_owned(),
        sync_id: 1,
        setting,
        enabled: Some(toggled),
        error: None,
        uncertain: false,
    });
    assert_eq!(current(&app), toggled);

    // `<cmd> status` and bare `<cmd>` mid-run report state without sending a write request.
    let expected_label = format!(
        "{}: {}",
        setting.label(),
        if toggled { "on" } else { "off" }
    );
    assert!(handle_tui_agent_setting_command(
        &mut app,
        &setting_tx,
        &format!("{command} status"),
        2
    ));
    assert!(settings.try_recv().is_err());
    assert!(app.status.contains(&expected_label), "{}", app.status);

    app.state = RunState::Running;
    assert!(handle_tui_agent_setting_command(
        &mut app,
        &setting_tx,
        command,
        3
    ));
    assert!(settings.try_recv().is_err());
    assert!(app.status.contains(&expected_label), "{}", app.status);
    app.state = RunState::Editing;

    // Explicit `on`/`off` sets the target value directly.
    let explicit_arg = if initial { "on" } else { "off" };
    assert!(handle_tui_agent_setting_command(
        &mut app,
        &setting_tx,
        &format!("{command} {explicit_arg}"),
        4
    ));
    let Ok(SessionSettingRequest::Agent(request)) = settings.try_recv() else {
        panic!("expected Agent setting request for {command} {explicit_arg}");
    };
    assert!(request.setting == setting);
    assert_eq!(request.enabled, initial);
}

#[test]
fn ultracode_launch_override_updates_state_and_opens_interactive_tui() {
    let mut app = test_app();
    assert!(!app.ultracode_enabled);

    // Launch override (sync_id == 0) updates app state even without a user sync_id.
    app.handle_worker_event(UiEvent::AgentSettingFinished {
        command: String::new(),
        sync_id: 0,
        setting: AutoAgentSetting::Ultracode,
        enabled: Some(true),
        error: None,
        uncertain: false,
    });
    assert!(app.ultracode_enabled);

    // `--ultracode` opens interactive TUI when no prompt is passed.
    assert!(crate::is_interactive_invocation(
        ["vanora", "--ultracode"].map(std::ffi::OsString::from)
    ));
}
