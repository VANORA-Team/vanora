use std::collections::HashSet;

use crate::runtime::{BackgroundSubagentManager, PermissionMode};

#[test]
fn exposes_flat_orchestration_and_web_tools() {
    let names = super::definitions()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<HashSet<_>>();
    for name in [
        "agent",
        "task_list",
        "task_get",
        "task_stop",
        "send_message",
        "list_agents",
        "agent_workspaces",
        "workflow",
        "web_fetch",
        "web_search",
    ] {
        assert!(names.contains(name), "missing tool {name}");
    }
    assert!(
        !names.contains("subagent"),
        "the subagent umbrella must be gone"
    );
    let workflow = super::definitions()
        .into_iter()
        .find(|tool| tool.name == "workflow")
        .expect("workflow");
    assert!(
        workflow.input_schema.get("required").is_none(),
        "workflow must default to start"
    );
    assert!(
        workflow.description.contains("isolation: 'worktree'"),
        "workflow description must guide worktree isolation: {}",
        workflow.description
    );
    assert!(
        workflow.description.contains("_worktree"),
        "workflow description must document _worktree schema metadata: {}",
        workflow.description
    );
    let team_list = super::definitions()
        .into_iter()
        .find(|tool| tool.name == "team_session_list")
        .expect("team_session_list");
    assert!(
        team_list.description.contains("worktree"),
        "team_session_list description must mention worktrees: {}",
        team_list.description
    );
    let prompt = crate::runtime::agent::model_system_prompt(
        crate::runtime::agent::default_system_prompt(),
        &super::definitions(),
    );
    assert!(!prompt.contains("For substantial work"), "{prompt}");
    assert!(!prompt.contains("Use Team tools when"), "{prompt}");
    assert!(
        workflow
            .description
            .contains("Single steps default to the role")
    );
    assert!(team_list.description.contains("workspace paths"));
}

#[tokio::test]
async fn team_session_list_includes_teammate_workspace_paths() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("team");
    let main_ws = dir.path().join("repo");
    let wt_ws = dir.path().join("wt-feature");
    std::fs::create_dir_all(&main_ws).unwrap();
    std::fs::create_dir_all(&wt_ws).unwrap();
    let lead = crate::runtime::team::TeamMembership::for_test(&base, &main_ws);
    let mate = crate::runtime::team::TeamMembership::for_test(&base, &wt_ws);
    lead.join("lead-session", Some("shared-crew")).unwrap();
    mate.join("mate-session", Some("shared-crew")).unwrap();

    let workspace = crate::runtime::tool_fs::ToolWorkspace::local(&main_ws).unwrap();
    let executor: std::sync::Arc<dyn crate::runtime::tool_command::ToolCommandExecutor> =
        std::sync::Arc::new(crate::runtime::tool_command::LocalToolCommandExecutor::default());
    let mut permissions = crate::runtime::permissions::SessionPermissions::new(
        crate::runtime::legacy_permission_preset(PermissionMode::Allow),
        crate::runtime::permissions::PermissionRules::empty(),
        false,
    );
    let mut allowed = HashSet::new();
    let mut mcp = crate::runtime::mcp::McpClientManager::empty(main_ws.clone());
    let mut goal = crate::runtime::GoalState::default();
    let mut todos = crate::runtime::TodoState::default();
    let mut store = crate::runtime::codemode::CodeModeStore::new();
    let mut workflows = crate::runtime::workflow::WorkflowRegistry::default();
    let config = crate::runtime::SubagentConfig {
        provider: "anthropic".parse().unwrap(),
        api: None,
        model: "test-model".to_owned(),
        api_key: String::new(),
        api_key_override: None,
        base_url_override: None,
        base_url: None,
        google_cloud_project: None,
        google_cloud_location: None,
        agent_user_dir: dir.path().join("agents"),
        agent_project_dir: main_ws.join(".vanora/agents"),
        plugin_subagent_paths: Vec::new(),
        subagent_models: Default::default(),
        fork_messages: Default::default(),
        request_options: crate::runtime::ProviderRequestOptions::default(),
        provider_overrides: std::collections::HashMap::new(),
        codemode_mode: crate::runtime::CodeModeMode::On,
        codemode_inline_budget: None,
        tool_execution_mode: crate::runtime::ToolExecutionMode::Sequential,
        system_prompt: String::new(),
        origin: None,
        team: lead.clone(),
    };
    let call = crate::runtime::model::ToolCall {
        id: "call-team-list".to_owned(),
        name: "team_session_list".to_owned(),
        input: serde_json::json!({}),
        arguments_error: None,
    };
    let mut persist_goal = |_: &crate::runtime::GoalState| Ok(());
    let mut persist_todos = |_: &crate::runtime::TodoState| Ok(());
    let mut persist_plan = |_: &crate::runtime::permissions::PlanState| Ok(());
    let mut emit_event = |_: crate::runtime::AgentEvent| Ok(());
    let mut persist_store = |_: &crate::runtime::codemode::StoreWrites| Ok(());
    let mut execution_started_at = None;
    let cancellation = crate::runtime::CancellationToken::new();
    let result = super::execute(super::ToolExecuteContext {
        call: &call,
        root: &main_ws,
        workspace: &workspace,
        command_executor: &executor,
        desktop: None,
        permissions: &mut permissions,
        reviewer: None,
        interaction: None,
        queue: None,
        session_allowed_tools: &mut allowed,
        mcp: &mut mcp,
        goal: &mut goal,
        todos: &mut todos,
        persist_goal: &mut persist_goal,
        persist_todos: &mut persist_todos,
        publish_preview: None,
        persist_plan: &mut persist_plan,
        emit_event: &mut emit_event,
        codemode_store: &mut store,
        workflows: &mut workflows,
        persist_codemode_store: &mut persist_store,
        subagent_config: &config,
        background_subagents: None,
        cancellation: &cancellation,
        allowed_tools: None,
        model_image_resize: None,
        execution_started_at: &mut execution_started_at,
        plugins: None,
        session_id: "lead-session",
        session_search: None,
        plugin_actions: None,
        multi_user_mode: crate::runtime::multi_user::SuperAgentTurnMode::SingleUser,
    })
    .await;
    assert!(!result.is_error, "{}", result.content);
    assert!(
        result.content.contains("mate-session"),
        "{}",
        result.content
    );
    assert!(
        result
            .content
            .contains(&format!("workspace={}", wt_ws.display())),
        "team_session_list should report teammate workspace: {}",
        result.content
    );
}

#[tokio::test]
async fn sibling_roster_lists_runs_with_task_ids() {
    let manager = BackgroundSubagentManager::new();
    let start = crate::runtime::subagent_runtime::BackgroundSubagentStart {
        kind: crate::runtime::subagent_runtime::BackgroundSubagentKind::Single,
        tasks: vec![
            crate::runtime::subagent_runtime::BackgroundSubagentTaskSpec {
                agent: "worker".to_owned(),
                prompt: "inspect".to_owned(),
                cwd: None,
                isolation: None,
                owns: Vec::new(),
                context: crate::runtime::SubagentContext::Fresh,
                model: None,
                model_source: None,
                schema: None,
            },
        ],
        parent_session_id: None,
        origin: None,
    };
    let registration = manager.begin_run(start, false).expect("run registration");
    let roster = super::sibling_roster(&manager, None);
    assert!(roster.contains(registration.run.task_id()), "{roster}");
    assert!(roster.contains("worker"), "{roster}");
    assert!(roster.contains("running"), "{roster}");
    assert!(!roster.contains("owns=["), "{roster}");

    let owned = crate::runtime::subagent_runtime::BackgroundSubagentStart {
        kind: crate::runtime::subagent_runtime::BackgroundSubagentKind::Single,
        tasks: vec![
            crate::runtime::subagent_runtime::BackgroundSubagentTaskSpec {
                agent: "worker".to_owned(),
                prompt: "edit core".to_owned(),
                cwd: None,
                isolation: None,
                owns: vec!["crates/vanora-core".to_owned()],
                context: crate::runtime::SubagentContext::Fresh,
                model: None,
                model_source: None,
                schema: None,
            },
        ],
        parent_session_id: Some("session-a".to_owned()),
        origin: None,
    };
    let owned_registration = manager.begin_run(owned, false).expect("owned registration");
    let roster = super::sibling_roster(&manager, Some("session-a"));
    assert!(
        roster.contains("owns=[crates/vanora-core]"),
        "sibling roster should include owns: {roster}"
    );
    let foreign_roster = super::sibling_roster(&manager, Some("session-b"));
    assert!(
        !foreign_roster.contains(owned_registration.run.task_id()),
        "sibling roster must exclude runs belonging to another session: {foreign_roster}"
    );
    let (foreign_list, _) = super::list_subagent_runs(Some(&manager), Some("session-b")).unwrap();
    assert!(
        !foreign_list.contains(owned_registration.run.task_id()),
        "task_list must exclude runs belonging to another session: {foreign_list}"
    );
    assert!(
        super::ensure_subagent_belongs_to_session(
            owned_registration.run.task_id(),
            Some("session-a"),
            Some("session-b"),
        )
        .is_err()
    );
    let allowed = HashSet::from(["agent".to_owned()]);
    assert!(
        super::definitions_for_with_plugins(Some(&allowed), None, true).is_err(),
        "definitions_for_with_plugins must reject parent-only tool names"
    );
    let snapshot = manager.snapshot(owned_registration.run.task_id()).unwrap();
    let progress = super::format_subagent_step_progress(&snapshot.steps[0], snapshot.status);
    assert!(
        progress.contains("owns [crates/vanora-core]"),
        "task_get progress should include owns: {progress}"
    );
}

#[test]
fn child_agents_can_message_but_not_spawn() {
    let messaging = ["send_message", "task_list", "task_get", "list_agents"]
        .into_iter()
        .map(str::to_owned)
        .collect::<HashSet<_>>();
    assert!(super::definitions_for(Some(&messaging)).is_ok());
    let spawning = HashSet::from(["agent".to_owned()]);
    assert!(super::definitions_for(Some(&spawning)).is_err());
}

#[test]
fn uses_the_turn_limit_as_an_exclusive_bound() {
    assert!(!super::turn_limit_exceeded(1, Some(1)));
    assert!(super::turn_limit_exceeded(2, Some(1)));
    assert!(!super::turn_limit_exceeded(100, None));
}

#[test]
fn maps_definition_permission_and_effort() {
    let mut definition = crate::runtime::subagents::SubagentDefinition {
        id: "test".to_owned(),
        name: "test".to_owned(),
        builtin: false,
        description: String::new(),
        tools: Vec::new(),
        model: None,
        isolation: crate::runtime::subagents::SubagentIsolation::Worktree,
        disallowed_tools: Vec::new(),
        permission_mode: None,
        max_turns: None,
        effort: None,
        instructions: String::new(),
    };
    definition.permission_mode = Some("read-only".to_owned());
    assert_eq!(
        super::definition_permission_mode(&definition, PermissionMode::Allow).unwrap(),
        PermissionMode::ReadOnly
    );
    definition.permission_mode = Some("unknown".to_owned());
    assert!(super::definition_permission_mode(&definition, PermissionMode::Allow).is_err());

    definition.effort = Some("high".to_owned());
    assert_eq!(
        super::definition_thinking_level(&definition).unwrap(),
        Some(crate::runtime::provider::ThinkingLevel::High)
    );
    definition.effort = Some("turbo".to_owned());
    assert!(super::definition_thinking_level(&definition).is_err());
}
