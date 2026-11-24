//! Slash commands: autocomplete, session info, sandbox, trust, goal, plan, export and reload.

use super::*;
use crate::slash_commands::{
    COMMANDS, CommandAccess, CommandContext, PromptSubmission, SubmissionOutcome, find_command,
};

#[test]
fn registered_slash_names_are_unique_and_aliases_share_a_command() {
    let mut names = HashSet::new();
    for command in COMMANDS {
        for name in command.names() {
            assert!(names.insert(name), "duplicate /{name}");
            assert!(std::ptr::eq(find_command(name).unwrap(), command));
        }
    }
    assert!(std::ptr::eq(
        find_command("think").unwrap(),
        find_command("thinking").unwrap()
    ));
    assert!(std::ptr::eq(
        find_command("followup").unwrap(),
        find_command("follow-up").unwrap()
    ));
    assert!(find_command("sidebar-new").is_none());

    assert!(matches!(
        PromptSubmission::new("/new".to_owned()).immediate_action(RunState::Editing),
        Some(Action::NewTab)
    ));
    assert!(matches!(
        PromptSubmission::new("/quit".to_owned()).immediate_action(RunState::Editing),
        Some(Action::Quit)
    ));
    assert!(
        PromptSubmission::new("/new title".to_owned())
            .immediate_action(RunState::Editing)
            .is_none()
    );
}

#[tokio::test]
async fn registered_slash_arguments_use_the_existing_handlers() {
    let mut tabs = [test_tab(1)];
    let (queue_tx, mut queue_rx) = mpsc::unbounded_channel();
    let (setting_tx, mut setting_rx) = mpsc::unbounded_channel();
    tabs[0].queue_tx = queue_tx;
    tabs[0].setting_tx = setting_tx;
    tabs[0].app.state = RunState::Running;
    let mut mode = SessionMode::Remote(Box::new(RemoteSessionMode {
        host: None,
        client: RemoteServerClient::new("http://127.0.0.1:1", "test").unwrap(),
        access: RemoteAccess::Owner,
        model_catalog: RemoteModelCatalog::default(),
        keymap: keymap::KeymapCell::new(None),
    }));
    let (event_tx, _) = mpsc::unbounded_channel();
    let mut sync_id = 1;
    let mut dispatch = |tabs: &mut [Tab], prompt: &str| {
        tabs[0].app.set_prompt(prompt.to_owned());
        PromptSubmission::new(prompt.to_owned()).dispatch(CommandContext {
            tabs,
            active_tab: 0,
            mode: &mut mode,
            event_tx: &event_tx,
            next_agent_setting_sync_id: &mut sync_id,
        })
    };

    assert_eq!(dispatch(&mut tabs, "/sidebar"), SubmissionOutcome::Handled);
    assert!(tabs[0].app.sidebar_forced);
    assert_eq!(
        dispatch(&mut tabs, "/sidebar close"),
        SubmissionOutcome::Handled
    );
    assert!(!tabs[0].app.sidebar_forced);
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
    assert_eq!(dispatch(&mut tabs, "/followup"), SubmissionOutcome::Handled);
    assert!(tabs[0].app.status.contains("Use /follow-up <message>"));

    tabs[0].app.model_switch_pending = true;
    assert_eq!(
        dispatch(&mut tabs, "/followup queued"),
        SubmissionOutcome::Blocked
    );
    assert!(queue_rx.try_recv().is_err());
    assert_eq!(dispatch(&mut tabs, "/sidebar"), SubmissionOutcome::Handled);

    tabs[0].app.model_switch_pending = false;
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
    tabs[0].local_resources = Some(LocalTabResources {
        directory: directory.path().to_owned(),
        agent_user_dir: directory.path().to_owned(),
        prompt_paths: Vec::new(),
        skill_paths: Vec::new(),
        templates: Arc::new(PromptTemplates::default()),
        skills: Arc::new(SkillCatalog::default()),
        plugin_commands: Vec::new(),
    });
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

    assert_eq!(dispatch(&mut tabs, "/copy"), SubmissionOutcome::Handled);
    assert_eq!(tabs[0].app.status, "No assistant message to copy");
    assert_eq!(
        dispatch(&mut tabs, "/follow-up idle"),
        SubmissionOutcome::Blocked
    );
    for command in ["/new title", "/quit extra", "/steer idle"] {
        assert_eq!(dispatch(&mut tabs, command), SubmissionOutcome::Blocked);
    }
    assert_eq!(
        dispatch(&mut tabs, "text\n/reload"),
        SubmissionOutcome::Prompt
    );
    tabs[0].app.remote_access = Some(RemoteAccess::Owner);
    assert_eq!(dispatch(&mut tabs, "/team"), SubmissionOutcome::Blocked);
    assert_eq!(
        dispatch(&mut tabs, "/workflows"),
        SubmissionOutcome::Blocked
    );
    let suggestions = prompt_command_suggestions("", CommandAccess::from(&tabs[0].app), &[]);
    assert!(
        suggestions
            .iter()
            .all(|item| item.value != "team" && item.value != "workflows")
    );
    assert!(queue_rx.try_recv().is_err());

    tabs[0].app.remote_access = Some(RemoteAccess::Grant {
        grant_id: "view-grant".to_owned(),
        session_id: "session".to_owned(),
        permission: RemoteGrantPermission::View,
        expires_at_ms: None,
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
    assert_eq!(dispatch(&mut tabs, "/todos"), SubmissionOutcome::Handled);
}

#[test]
fn registered_argument_completion_works_for_subcommands_and_aliases() {
    let mut app = test_app();
    app.state = RunState::Running;
    app.set_prompt("/team st".to_owned());
    let (event_tx, _) = mpsc::unbounded_channel();
    schedule_prompt_autocomplete(&mut app, 1, None, &event_tx, true);
    assert_eq!(app.prompt, "/team stop");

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

#[test]
fn slash_completion_follows_a_registered_subcommand() {
    let mut app = test_app();
    app.set_prompt("/sandbox suggest a".to_owned());
    let (event_tx, _) = mpsc::unbounded_channel();
    schedule_prompt_autocomplete(&mut app, 1, None, &event_tx, false);
    let menu = app.prompt_autocomplete_menu.as_ref().unwrap();
    assert_eq!(
        menu.items
            .iter()
            .map(|item| item.value.as_str())
            .collect::<Vec<_>>(),
        ["add"]
    );
}

#[test]
fn prompt_template_and_skill_items_join_slash_autocomplete() {
    let resources = vec![
        PromptAutocompleteItem {
            value: "plan-review".to_owned(),
            label: "/plan-review".to_owned(),
            description: "Plan work before editing".to_owned(),
            is_directory: false,
        },
        PromptAutocompleteItem {
            value: "skill:review".to_owned(),
            label: "/skill:review".to_owned(),
            description: "Review a diff".to_owned(),
            is_directory: false,
        },
    ];
    let matches = prompt_command_suggestions("pl", RunState::Editing, &resources);
    assert!(matches.iter().any(|item| {
        item.value == "plan-review"
            && item.label == "/plan-review"
            && item.description.contains("Plan work")
    }));

    let matches = prompt_command_suggestions("skill:", RunState::Editing, &resources);
    assert!(
        matches
            .iter()
            .any(|item| { item.value == "skill:review" && item.label == "/skill:review" })
    );

    let matches = prompt_command_suggestions("model", RunState::Editing, &resources);
    assert!(matches.iter().any(|item| item.value == "model"));
}

#[test]
fn plugin_commands_join_slash_autocomplete() {
    let command = PluginCommandSpec {
        plugin: "grill".into(),
        name: "grill-me".to_owned(),
        description: "Interview the user".to_owned(),
        argument_hint: Some("<topic>".to_owned()),
    };
    let items = plugin_prompt_autocomplete_items(std::iter::once(&command));
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].value, "grill-me");
    assert_eq!(items[0].label, "/grill-me");
    assert!(items[0].description.contains("<topic>"));
    assert!(
        prompt_command_suggestions("grill", RunState::Editing, &items)
            .iter()
            .any(|item| item.value == "grill-me")
    );
}

fn without_theme_markers(text: &str) -> String {
    let mut plain = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('\u{e000}') {
        plain.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('\u{e001}') else {
            return plain;
        };
        rest = &rest[start + end + '\u{e001}'.len_utf8()..];
    }
    plain.push_str(rest);
    plain
}

#[test]
fn session_info_reports_the_session_file_or_in_memory_storage() {
    let stats = vanora_core::SessionStatsSnapshot {
        session_id: Some("session-1".to_owned()),
        ..vanora_core::SessionStatsSnapshot::default()
    };
    let mut transcript = Transcript::default();
    append_session_info(
        &mut transcript,
        Some("demo"),
        Some(Path::new("/sessions/session-1.jsonl")),
        &stats,
    );
    let text = without_theme_markers(&transcript.text);
    assert!(text.contains("File: /sessions/session-1.jsonl"), "{text}");

    let mut transcript = Transcript::default();
    append_session_info(
        &mut transcript,
        None,
        None,
        &vanora_core::SessionStatsSnapshot::default(),
    );
    let text = without_theme_markers(&transcript.text);
    assert!(text.contains("File: In-memory"), "{text}");
}

#[test]
fn session_info_splits_the_prompt_into_cached_and_uncached_tokens_and_reports_cost() {
    let stats = vanora_core::SessionStatsSnapshot {
        tokens: vanora_core::SessionStatsTokens {
            input: 1_000,
            output: 200,
            cache_read: 600,
            cache_write: 100,
            total: 1_900,
        },
        cost: 1.5,
        ..vanora_core::SessionStatsSnapshot::default()
    };
    let mut transcript = Transcript::default();
    append_session_info(&mut transcript, None, None, &stats);

    let text = without_theme_markers(&transcript.text);
    assert!(text.contains("Input: 1,700"), "{text}");
    assert!(text.contains("  Cached: 600 (35.3%)"), "{text}");
    assert!(
        text.contains("  Uncached: 1,100 (100 written to cache)"),
        "{text}"
    );
    assert!(text.contains("Output: 200"), "{text}");
    assert!(text.contains("Cost\nTotal: $1.500"), "{text}");

    // A free session reports no cost section, and without a cache there is no
    // cached/uncached split.
    let mut transcript = Transcript::default();
    append_session_info(
        &mut transcript,
        None,
        None,
        &vanora_core::SessionStatsSnapshot {
            tokens: vanora_core::SessionStatsTokens {
                input: 40,
                ..vanora_core::SessionStatsTokens::default()
            },
            ..vanora_core::SessionStatsSnapshot::default()
        },
    );
    let text = transcript.text.as_str();
    assert!(!text.contains("Cost"), "{text}");
    assert!(!text.contains("  Cached:"), "{text}");
    assert!(!text.contains("  Uncached:"), "{text}");
}

#[test]
fn session_info_lists_cost_per_model_and_hides_cache_rebilled_without_data() {
    let mut stats = vanora_core::SessionStatsSnapshot {
        cost: 2.25,
        ..vanora_core::SessionStatsSnapshot::default()
    };
    stats
        .cost_by_model
        .insert("anthropic/claude".to_owned(), 2.0);
    stats.cost_by_model.insert("openai/gpt".to_owned(), 0.25);
    let mut transcript = Transcript::default();
    append_session_info(&mut transcript, None, None, &stats);

    let text = without_theme_markers(&transcript.text);
    // Ascending provider/model order, indented like the cached/uncached rows.
    assert!(
        text.contains("Cost\nTotal: $2.250\n  anthropic/claude: $2.000\n  openai/gpt: $0.250\n"),
        "{text}"
    );
    assert!(!text.contains("Cache Re-billed"), "{text}");

    // A re-billed cache cost appears only when the session recorded one.
    let stats = vanora_core::SessionStatsSnapshot {
        cache_rebilled: 0.125,
        ..stats
    };
    let mut transcript = Transcript::default();
    append_session_info(&mut transcript, None, None, &stats);
    let text = without_theme_markers(&transcript.text);
    assert!(text.contains("\n  openai/gpt: $0.250\n"), "{text}");
    assert!(text.contains("Cache Re-billed: $0.125\n"), "{text}");

    // A cost without a model breakdown keeps the total as the only cost row.
    let mut transcript = Transcript::default();
    append_session_info(
        &mut transcript,
        None,
        None,
        &vanora_core::SessionStatsSnapshot {
            cost: 0.5,
            ..vanora_core::SessionStatsSnapshot::default()
        },
    );
    let text = without_theme_markers(&transcript.text);
    assert!(text.contains("Cost\nTotal: $0.500\n"), "{text}");
    assert!(!text.lines().any(|line| line.starts_with("  ")), "{text}");
}

#[test]
fn logout_command_parses_the_supported_argument_forms() {
    assert_eq!(
        parse_logout_command("/logout"),
        Some(Ok(TuiLogoutCommand::List))
    );
    assert_eq!(
        parse_logout_command("  /logout   openai  "),
        Some(Ok(TuiLogoutCommand::Provider("openai".to_owned())))
    );
    assert_eq!(parse_logout_command("/logoutx"), None);
    assert_eq!(parse_logout_command("logout"), None);
    assert_eq!(
        parse_logout_command("/logout openai extra"),
        Some(Err("Use /logout or /logout <provider>".to_owned()))
    );
}

#[test]
fn sandbox_command_parses_its_subcommands() {
    use vanora_core::sandbox_admin::InstallOperation;

    assert_eq!(SandboxAction::parse(""), Ok(SandboxAction::Status));
    assert_eq!(SandboxAction::parse(" status "), Ok(SandboxAction::Status));
    assert_eq!(
        SandboxAction::parse("upgrade"),
        Ok(SandboxAction::Install(InstallOperation::Upgrade))
    );
    assert_eq!(
        SandboxAction::parse("suggest add"),
        Ok(SandboxAction::Suggest { add: true })
    );
    assert_eq!(SandboxAction::parse("trust"), Ok(SandboxAction::Trust));
    assert!(SandboxAction::parse("install now").is_err());
    assert!(SandboxAction::parse("frobnicate").is_err());
}

#[test]
fn sandbox_command_refuses_usage_errors_and_remote_tabs_without_running() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut app = test_app();

    assert!(!handle_tui_sandbox_command(
        &mut app,
        1,
        false,
        &event_tx,
        "/sandboxes"
    ));

    assert!(handle_tui_sandbox_command(
        &mut app,
        1,
        false,
        &event_tx,
        "/sandbox frobnicate"
    ));
    assert!(app.status.starts_with("Usage: /sandbox"), "{}", app.status);
    assert!(!app.sandbox_command_pending);

    assert!(handle_tui_sandbox_command(
        &mut app,
        1,
        true,
        &event_tx,
        "/sandbox install"
    ));
    assert!(app.status.contains("vanora sandbox"), "{}", app.status);
    assert!(!app.sandbox_command_pending);
    assert!(event_rx.try_recv().is_err());
}

#[test]
fn sandbox_command_results_land_in_the_transcript() {
    let mut app = test_app();
    app.sandbox_command_pending = true;
    app.handle_worker_event(UiEvent::SandboxCommandProgress(
        "Approve the Windows UAC prompt".to_owned(),
    ));
    assert_eq!(app.status, "Approve the Windows UAC prompt");
    app.handle_worker_event(UiEvent::SandboxCommandFinished {
        markdown: Some("### Sandbox\r\n\r\n**Ready**\r\n".to_owned()),
        status: "Sandbox ready (workspace-write)".to_owned(),
    });
    assert!(!app.sandbox_command_pending);
    assert_eq!(app.status, "Sandbox ready (workspace-write)");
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
    assert!(rendered.contains("### Keyboard Shortcuts"), "{rendered}");
    assert!(
        rendered.contains("**Navigation**\n\n| Key | Action |\n| --- | --- |"),
        "{rendered}"
    );
    assert!(
        rendered.contains("| `F2` | Search the transcript |"),
        "{rendered}"
    );
    assert!(!rendered.contains("Ctrl+Shift+F"), "{rendered}");
    assert!(rendered.contains("| `Ctrl+P` | Next model |"), "{rendered}");
    assert!(!rendered.contains("\n- "), "{rendered}");
    let _ = std::fs::remove_file(path);
}

#[test]
fn slash_autocomplete_includes_settings_import_and_reload() {
    let settings = prompt_command_suggestions("settings", RunState::Editing, &[]);
    assert!(
        settings
            .iter()
            .any(|item| item.value == "settings" && item.label == "/settings")
    );

    let import = prompt_command_suggestions("import", RunState::Editing, &[]);
    assert!(import.iter().any(|item| {
        item.value == "import"
            && item.label == "/import"
            && item.description.starts_with("<path> · ")
    }));

    let reload = prompt_command_suggestions("reload", RunState::Editing, &[]);
    assert!(
        reload
            .iter()
            .any(|item| item.value == "reload" && item.label == "/reload")
    );
}

#[test]
fn slash_autocomplete_includes_orchestration_and_diagnostic_commands() {
    let editing = prompt_command_suggestions("", RunState::Editing, &[]);
    let running = prompt_command_suggestions("", RunState::Running, &[]);
    for items in [&editing, &running] {
        for name in ["sidebar", "tasks", "team", "workflows"] {
            let label = format!("/{name}");
            assert!(items.iter().any(|item| item.label == label), "{label}");
        }
    }
    for name in ["debug", "plan", "think"] {
        assert!(editing.iter().any(|item| item.value == name), "/{name}");
        assert!(!running.iter().any(|item| item.value == name), "/{name}");
    }
    for name in ["follow-up", "steer"] {
        assert!(running.iter().any(|item| item.value == name), "/{name}");
    }
}

#[test]
fn slash_autocomplete_includes_trust() {
    let trust = prompt_command_suggestions("trust", RunState::Editing, &[]);
    assert!(trust.iter().any(|item| {
        item.value == "trust"
            && item.label == "/trust"
            && item.description == "Save project trust decision for future sessions"
    }));
}

fn write_test_project_plugin(workspace: &Path, name: &str) {
    let plugin = workspace.join(".vanora/plugins").join(name);
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.json"),
        json!({
            "apiVersion": 1,
            "name": name,
            "version": "0.1.0",
            "runtime": { "kind": "inprocess-quickjs", "entry": "index.js" }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(plugin.join("index.js"), "module.exports = function () {};").unwrap();
}

#[test]
fn trust_command_reports_when_the_project_has_no_plugins() {
    let workspace = tempfile::tempdir().unwrap();
    let settings_path = workspace.path().join("settings.json");
    let mut app = test_app();
    app.workspace_root = Some(workspace.path().to_path_buf());

    assert!(handle_tui_trust_command(&mut app, &settings_path, "/trust"));

    assert_eq!(app.status, "No project plugins to trust");
    assert!(app.trust_picker.is_none());
    assert!(!settings_path.exists());
}

#[test]
fn trust_command_opens_the_picker_without_saving() {
    let workspace = tempfile::tempdir().unwrap();
    write_test_project_plugin(workspace.path(), "demo");
    let settings_path = workspace.path().join("settings.json");
    std::fs::write(&settings_path, r#"{"theme":"light"}"#).unwrap();
    let mut app = test_app();
    app.workspace_root = Some(workspace.path().to_path_buf());

    assert!(handle_tui_trust_command(&mut app, &settings_path, "/trust"));

    let picker = app.trust_picker.as_ref().expect("the picker opens");
    assert_eq!(picker.plugins.len(), 1);
    assert_eq!(picker.plugins[0].name, "demo");
    assert!(!picker.plugins[0].trusted);
    assert!(!picker.session_trusted);
    assert_eq!(picker.saved_decision(), TrustSavedDecision::Untrusted);
    let value: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(
        value,
        json!({ "theme": "light" }),
        "/trust opens the picker without writing trustedPlugins"
    );
}

#[test]
fn trust_command_trust_option_saves_every_project_hash() {
    let workspace = tempfile::tempdir().unwrap();
    write_test_project_plugin(workspace.path(), "demo");
    let settings_path = workspace.path().join("settings.json");
    std::fs::write(
        &settings_path,
        r#"{"theme":"light","trustedPlugins":{"old":"sha256:old"}}"#,
    )
    .unwrap();
    let mut app = test_app();
    app.workspace_root = Some(workspace.path().to_path_buf());
    assert!(handle_tui_trust_command(&mut app, &settings_path, "/trust"));
    let mut picker = app.trust_picker.take().expect("the picker opens");
    picker.selected = 0;

    let status = picker.save(&settings_path).unwrap();

    assert_eq!(status, "Trusted 1 project plugin(s) for future sessions");
    let value: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(value["theme"], "light");
    assert_eq!(value["trustedPlugins"]["old"], "sha256:old");
    assert!(
        value["trustedPlugins"]["demo"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
}

#[test]
fn trust_command_dont_trust_option_removes_the_project_plugins() {
    let workspace = tempfile::tempdir().unwrap();
    write_test_project_plugin(workspace.path(), "demo");
    let settings_path = workspace.path().join("settings.json");
    std::fs::write(
        &settings_path,
        r#"{"theme":"light","trustedPlugins":{"old":"sha256:old","demo":"sha256:stale"}}"#,
    )
    .unwrap();
    let mut app = test_app();
    app.workspace_root = Some(workspace.path().to_path_buf());
    assert!(handle_tui_trust_command(&mut app, &settings_path, "/trust"));
    let mut picker = app.trust_picker.take().expect("the picker opens");
    picker.selected = 1;

    let status = picker.save(&settings_path).unwrap();

    assert_eq!(status, "Untrusted 1 project plugin(s) for future sessions");
    let value: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(value["theme"], "light");
    assert_eq!(value["trustedPlugins"]["old"], "sha256:old");
    assert!(
        value["trustedPlugins"].get("demo").is_none(),
        "Don't trust removes only the current project's plugin names"
    );
}

#[test]
fn trust_picker_reports_a_partially_trusted_project() {
    let workspace = tempfile::tempdir().unwrap();
    write_test_project_plugin(workspace.path(), "alpha");
    write_test_project_plugin(workspace.path(), "beta");
    let hashes = vanora_core::plugins::project_plugin_hashes(workspace.path()).unwrap();
    let trusted = [hashes[0].clone()].into_iter().collect::<BTreeMap<_, _>>();

    let picker = TrustPicker::new(workspace.path().to_path_buf(), hashes, &trusted);

    assert_eq!(picker.saved_decision(), TrustSavedDecision::Partial);
    assert!(!picker.option_is_saved(0));
    assert!(!picker.option_is_saved(1));
    assert!(
        !picker.session_trusted,
        "only a fully trusted hash set marks the open session trusted"
    );
    assert!(picker.plugins[0].trusted);
    assert!(!picker.plugins[1].trusted);
}

#[test]
fn trust_picker_escape_closes_without_writing() {
    let workspace = tempfile::tempdir().unwrap();
    write_test_project_plugin(workspace.path(), "demo");
    let settings_path = workspace.path().join("settings.json");
    std::fs::write(&settings_path, r#"{"theme":"light"}"#).unwrap();
    let mut app = test_app();
    app.workspace_root = Some(workspace.path().to_path_buf());
    assert!(handle_tui_trust_command(&mut app, &settings_path, "/trust"));

    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            80
        ),
        Action::None
    ));

    assert!(app.trust_picker.is_none());
    assert_eq!(app.status, "Project trust unchanged");
    let value: Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(value, json!({ "theme": "light" }));
}

#[test]
fn export_path_selects_jsonl_only_for_jsonl_suffix() {
    assert!(is_jsonl_export_path("session.jsonl"));
    assert!(is_jsonl_export_path("archive/SESSION.JSONL"));
    assert!(!is_jsonl_export_path("session.html"));
    assert!(!is_jsonl_export_path("session"));
    assert!(!is_jsonl_export_path("session.jsonl.html"));
}

#[test]
fn importing_an_exported_session_starts_a_resume() {
    let source_directory = tempfile::tempdir().unwrap();
    let target_directory = tempfile::tempdir().unwrap();
    let source = SessionStore::project(source_directory.path());
    let metadata = vanora_core::SessionMetadata::new(json!({
        "provider": "openai",
        "api": "openai-responses",
        "model": "gpt-4o-mini",
        "cwd": source_directory.path(),
    }));
    let created = source.create(metadata).unwrap();
    source
        .append(
            created.id,
            "message",
            json!({"role": "user", "content": "hi"}),
        )
        .unwrap();
    let mut export = Vec::new();
    source.export_jsonl(created.id, &mut export).unwrap();
    let path = source_directory.path().join("export.jsonl");
    std::fs::write(&path, &export).unwrap();

    let target = SessionStore::project(target_directory.path());
    let mut app = test_app();
    assert!(handle_tui_import_command(
        &mut app,
        Some(&target),
        &format!("/import {}", path.display())
    ));
    assert_eq!(
        app.pending_resume_session,
        Some(SessionResumeTarget::Id(created.id))
    );
    assert!(app.status.contains("Imported"), "{}", app.status);

    let mut app = test_app();
    assert!(handle_tui_import_command(
        &mut app,
        Some(&target),
        "/import /nonexistent/session.jsonl"
    ));
    assert!(app.status.contains("Could not import"), "{}", app.status);
}

#[test]
fn goal_command_parses_the_codex_command_surface() {
    assert!(matches!(
        parse_tui_goal_command("/goal"),
        Some(Ok(TuiGoalCommand::Show))
    ));
    assert!(matches!(
        parse_tui_goal_command("  /goal  "),
        Some(Ok(TuiGoalCommand::Show))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal clear"),
        Some(Ok(TuiGoalCommand::Clear))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal pause"),
        Some(Ok(TuiGoalCommand::Pause))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal resume"),
        Some(Ok(TuiGoalCommand::Resume))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal edit"),
        Some(Ok(TuiGoalCommand::Edit {
            objective: None,
            options
        })) if options.token_budget.is_none() && options.automatic_turn_limit.is_none()
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal improve benchmark coverage"),
        Some(Ok(TuiGoalCommand::Set(objective, _))) if objective == "improve benchmark coverage"
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal --tokens 1500 --turns 30 improve benchmark coverage"),
        Some(Ok(TuiGoalCommand::Set(objective, options)))
            if objective == "improve benchmark coverage"
            && options.token_budget == Some(1500)
            && options.automatic_turn_limit == Some(30)
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal --turns 30 --tokens 1500 improve coverage"),
        Some(Ok(TuiGoalCommand::Set(_, options)))
            if options.token_budget == Some(1500)
            && options.automatic_turn_limit == Some(30)
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal --tokens zero improve coverage"),
        Some(Err(_))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal --tokens"),
        Some(Err(_))
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal edit --tokens 25000"),
        Some(Ok(TuiGoalCommand::Edit {
            objective: None,
            options
        })) if options.token_budget == Some(25000)
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal edit keep the scope"),
        Some(Ok(TuiGoalCommand::Edit {
            objective: Some(objective),
            ..
        })) if objective == "keep the scope"
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal editor"),
        Some(Ok(TuiGoalCommand::Set(objective, _))) if objective == "editor"
    ));
    assert!(matches!(
        parse_tui_goal_command("/goal help"),
        Some(Err(message)) if message == GOAL_USAGE
    ));
    assert!(parse_tui_goal_command("/goals").is_none());
    assert!(parse_tui_goal_command("/todos").is_none());
    assert!(parse_tui_goal_command("goal").is_none());
}

#[test]
fn goal_command_opens_scrolls_and_closes_the_goal_panel() {
    let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app_with_active_goal();
    app.prompt = "/goal".to_owned();
    app.cursor = app.prompt.len();
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal"
    ));
    assert!(app.show_goal);
    assert!(app.prompt.is_empty());
    assert_eq!(app.status, "Goal · ↑/↓ scroll · PgUp/PgDn page · Esc close");

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
        80,
    );
    assert_eq!(app.goal_scroll_from_bottom, 5);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
        80,
    );
    assert_eq!(app.goal_scroll_from_bottom, 0);

    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert!(!app.show_goal);
    assert_eq!(app.status, "Closed goal");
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
        Ok(SessionSettingRequest::Plan(input)) if input["action"] == "on"
    ));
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
fn goal_command_requests_codex_lifecycle_actions() {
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

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal edit tighten the scope"
    ));
    match setting_rx.try_recv().expect("edit request") {
        SessionSettingRequest::Goal(input) => {
            assert_eq!(input["action"], "edit");
            assert_eq!(input["objective"], "tighten the scope");
        }
        _ => panic!("expected a goal request"),
    }
    assert_eq!(app.status, "Updating goal…");

    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal --tokens 50000 --turns 40 improve benchmark coverage"
    ));
    match setting_rx.try_recv().expect("budgeted set request") {
        SessionSettingRequest::Goal(input) => {
            assert_eq!(input["action"], "set");
            assert_eq!(input["token_budget"], 50000);
            assert_eq!(input["automatic_turn_limit"], 40);
        }
        _ => panic!("expected a goal request"),
    }
}

#[test]
fn goal_command_reports_missing_goals_and_guards_editing() {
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
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal edit"
    ));
    assert_eq!(app.prompt, "/goal edit Ship /goal");
    assert_eq!(app.cursor, app.prompt.len());
    assert!(setting_rx.try_recv().is_err());

    let mut app = test_app_with_active_goal();
    app.state = RunState::Running;
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal pause"
    ));
    assert!(
        app.status.contains("after the current turn"),
        "{}",
        app.status
    );
    assert!(setting_rx.try_recv().is_err());
}

#[test]
fn goal_and_todos_panels_are_mutually_exclusive() {
    let (setting_tx, _setting_rx) = mpsc::unbounded_channel();
    let mut app = test_app_with_active_goal();
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal"
    ));
    assert!(handle_tui_todos_command(&mut app, "/todos"));
    assert!(app.show_todos);
    assert!(!app.show_goal);
    assert!(handle_tui_goal_command(
        &mut app,
        Some(&setting_tx),
        "/goal"
    ));
    assert!(app.show_goal);
    assert!(!app.show_todos);

    assert!(handle_tui_usage_command(&mut app, "/usage", ""));
    assert!(app.show_usage && !app.show_goal && !app.show_todos);
    assert!(handle_tui_todos_command(&mut app, "/todos"));
    assert!(app.show_todos && !app.show_usage, "one page at a time");
}

#[test]
fn the_usage_page_holds_the_token_details_the_band_leaves_out() {
    init_test_theme();
    let tabs = vec![crate::widgets::equivalence::test_tab(
        1,
        "Session 1",
        RunState::Editing,
    )];
    let mut app = test_app();
    app.state = RunState::Editing;
    app.current_model_value = Some("anthropic/claude-opus-4-5".to_owned());
    app.session_usage = Some(SessionUsageTotals {
        input: 48_200,
        output: 6_150,
        cache_read: 212_000,
        cache_write: 18_400,
        cost: 0.4821,
    });
    app.last_cache_hit_rate = Some(76.4);
    app.context_window = Some(200_000);
    app.context_percent = Some(38.6);

    assert!(
        !handle_tui_usage_command(&mut app, "/usage tokens", "tokens"),
        "an argument leaves the dispatcher to say /usage takes none"
    );
    assert!(!app.show_usage);
    assert!(handle_tui_usage_command(&mut app, "/usage", ""));
    assert!(app.show_usage);
    let rows = render_usage_panel(&app)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>();
    for expected in [
        "  └ Model        claude-opus-4-5 (anthropic)",
        "    Spend        $0.482",
        "    Cache        76% of the last request's prompt came from the cache",
        "    Context      39% of 200,000 tokens · automatic compaction",
        "  └ Input        48,200",
        "    Output       6,150",
        "    Cache read   212,000",
        "    Cache write  18,400",
        "    Total        284,750",
    ] {
        assert!(
            rows.iter().any(|row| row.starts_with(expected)),
            "{expected:?} missing from {rows:?}"
        );
    }
    assert!(
        rows.iter()
            .any(|row| row.starts_with("    Speed        no response timed yet")),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.starts_with("    Plan         no quota reported by this provider")),
        "{rows:?}"
    );
    let now = 1_764_000_000;
    let quota = vanora_core::PlanQuota {
        plan: Some("plus".to_owned()),
        windows: vec![
            vanora_core::PlanQuotaWindow {
                used_percent: 23.0,
                window_minutes: Some(300),
                resets_at: Some(now + 2 * 3_600 + 14 * 60),
            },
            vanora_core::PlanQuotaWindow {
                used_percent: 61.0,
                window_minutes: Some(10_080),
                resets_at: Some(now + 3 * 86_400 + 4 * 3_600),
            },
        ],
    };
    let plan = crate::line_text(&text::line(plan_quota_spans(&quota, now)));
    assert_eq!(
        plan,
        "plus · 5h 77% left, resets in 2h 14m · 7d 39% left, resets in 3d 4h"
    );
    let first_token = Instant::now();
    for (tokens, seconds) in [(900, 20), (300, 10)] {
        app.token_speed.start();
        app.token_speed.first_token(first_token);
        app.token_speed
            .finish(tokens, first_token + Duration::from_secs(seconds));
    }
    let rows = render_usage_panel(&app)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>();
    assert!(
        rows.iter().any(|row| row.starts_with(
            "    Speed        30 tok/s on the last response · 40 tok/s over 2 responses"
        )),
        "the last response and the average: {rows:?}"
    );

    // The page takes the transcript's rows, and Esc gives them back.
    let (frame, _) = draw_rows(&app, &tabs, 80, 24);
    assert!(
        frame.iter().any(|row| row.contains("Tokens this session")),
        "{frame:?}"
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        80,
    );
    assert!(!app.show_usage);
}

#[test]
fn goal_panel_shows_the_goal_details_and_a_placeholder() {
    init_test_theme();
    let app = test_app_with_active_goal();
    let text = strip_ansi(&text::to_ansi(&render_goal_panel(&app)));
    assert!(text.contains("Goal"), "{text}");
    assert!(text.contains("active"), "{text}");
    assert!(text.contains("Objective: Ship /goal"), "{text}");
    assert!(text.contains("Progress: Panel wired"), "{text}");
    assert!(
        text.contains("Success: cargo test --package vanora-tui passes"),
        "{text}"
    );
    assert!(
        text.contains("Commands: /goal edit, /goal pause, /goal clear"),
        "{text}"
    );
    assert!(!text.contains("Plan"), "{text}");

    let empty = strip_ansi(&text::to_ansi(&render_goal_panel(&test_app())));
    assert!(empty.contains("No goal is currently set."), "{empty}");
    assert!(empty.contains("Set one with"), "{empty}");
}

#[test]
fn startup_resources_list_context_skills_prompts_and_themes() {
    init_test_theme();
    let base =
        std::env::temp_dir().join(format!("vanora-startup-resources-{}", uuid::Uuid::new_v4()));
    let workspace = base.join("project");
    let agent_user_dir = base.join("vanora/agents");
    std::fs::create_dir_all(workspace.join(".vanora/prompts")).unwrap();
    std::fs::create_dir_all(workspace.join(".vanora/skills/review")).unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "instructions\n").unwrap();
    std::fs::write(workspace.join("CLAUDE.md"), "instructions\n").unwrap();
    std::fs::write(
        workspace.join(".vanora/prompts/plan.md"),
        "---\ndescription: Plan work\n---\nPlan the change.\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join(".vanora/skills/review/SKILL.md"),
        "---\nname: review\ndescription: Review a diff\n---\nReview.\n",
    )
    .unwrap();

    let (templates, catalog) = discover_prompt_resources(&workspace, &agent_user_dir, &[], &[]);
    let resources = startup_resources(&workspace, &templates, &catalog);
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

    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn reload_rediscovers_prompt_templates_and_skills() {
    let base = std::env::temp_dir().join(format!("vanora-reload-{}", uuid::Uuid::new_v4()));
    let workspace = base.join("project");
    let agent_user_dir = base.join("vanora/agents");
    let prompts = base.join("vanora/prompts");
    let skills = base.join("vanora/skills");
    std::fs::create_dir_all(&prompts).unwrap();
    std::fs::create_dir_all(&skills).unwrap();
    std::fs::create_dir_all(workspace.join(".vanora/prompts")).unwrap();
    std::fs::create_dir_all(workspace.join(".vanora/skills/review")).unwrap();
    std::fs::write(
        workspace.join(".vanora/prompts/plan.md"),
        "---\ndescription: Plan work\n---\nPlan the change.\n",
    )
    .unwrap();
    std::fs::write(
        workspace.join(".vanora/skills/review/SKILL.md"),
        "---\nname: review\ndescription: Review a diff\n---\nReview.\n",
    )
    .unwrap();

    let (templates, catalog) = discover_prompt_resources(&workspace, &agent_user_dir, &[], &[]);
    assert!(templates.commands().any(|command| command.name == "plan"));
    assert!(catalog.iter().any(|skill| skill.name == "review"));

    std::fs::write(
        workspace.join(".vanora/prompts/ship.md"),
        "---\ndescription: Ship work\n---\nShip it.\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace.join(".vanora/skills/ship")).unwrap();
    std::fs::write(
        workspace.join(".vanora/skills/ship/SKILL.md"),
        "---\nname: ship\ndescription: Ship a change\n---\nShip.\n",
    )
    .unwrap();
    let (templates, catalog) = discover_prompt_resources(&workspace, &agent_user_dir, &[], &[]);
    let items = prompt_resource_autocomplete_items(templates.commands(), catalog.iter(), true);
    assert!(items.iter().any(|item| item.value == "plan"));
    assert!(items.iter().any(|item| item.value == "ship"));
    assert!(items.iter().any(|item| item.value == "skill:review"));
    assert!(items.iter().any(|item| item.value == "skill:ship"));

    let without_skills =
        prompt_resource_autocomplete_items(templates.commands(), catalog.iter(), false);
    assert!(without_skills.iter().any(|item| item.value == "plan"));
    assert!(without_skills.iter().any(|item| item.value == "ship"));
    assert!(
        !without_skills
            .iter()
            .any(|item| item.value.starts_with("skill:")),
        "disable_skill_commands drops skill completions but keeps prompt templates"
    );

    std::fs::remove_dir_all(&base).unwrap();
}
#[test]
fn settings_resource_paths_are_discovered_with_project_precedence() {
    let base = std::env::temp_dir().join(format!("vanora-resource-paths-{}", uuid::Uuid::new_v4()));
    let workspace = base.join("project");
    let agent_user_dir = base.join("vanora/agents");
    let configured_prompts = base.join("configured/prompts");
    let configured_skills = base.join("configured/skills");
    std::fs::create_dir_all(workspace.join(".vanora/prompts")).unwrap();
    std::fs::create_dir_all(workspace.join(".vanora/skills/project-skill")).unwrap();
    std::fs::create_dir_all(&configured_prompts).unwrap();
    std::fs::create_dir_all(&configured_skills).unwrap();
    std::fs::write(
        workspace.join(".vanora/prompts/ship.md"),
        "---\ndescription: Project ship\n---\nProject ship.",
    )
    .unwrap();
    std::fs::write(
        workspace.join(".vanora/skills/project-skill/SKILL.md"),
        "---\nname: project-skill\ndescription: Project skill\n---\nProject.",
    )
    .unwrap();
    std::fs::write(configured_prompts.join("ship.md"), "Configured ship.").unwrap();
    std::fs::write(configured_prompts.join("review.md"), "Configured review.").unwrap();
    std::fs::write(
        configured_skills.join("configured.md"),
        "---\nname: configured\ndescription: Configured skill\n---\nConfigured.",
    )
    .unwrap();

    let (templates, catalog) = discover_prompt_resources(
        &workspace,
        &agent_user_dir,
        std::slice::from_ref(&configured_prompts),
        std::slice::from_ref(&configured_skills),
    );
    assert!(templates.commands().any(|command| command.name == "review"));
    assert!(catalog.iter().any(|skill| skill.name == "configured"));
    // Project resources win over the additional settings paths.
    assert_eq!(
        templates
            .commands()
            .find(|command| command.name == "ship")
            .unwrap()
            .description,
        "Project ship"
    );
    assert!(catalog.iter().any(|skill| skill.name == "project-skill"));

    std::fs::remove_dir_all(&base).unwrap();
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
