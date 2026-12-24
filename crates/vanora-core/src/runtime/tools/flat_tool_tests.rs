use std::collections::HashSet;

use crate::runtime::{BackgroundSubagentManager, PermissionMode};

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

    let mut config = super::subagent_sync_tests::sync_test_config(
        &main_ws,
        crate::runtime::classifier::test_support::MockTransport::with_responses(Vec::new()),
    );
    config.team = lead;
    let result = execute_flat_tool(
        "team_session_list",
        serde_json::json!({}),
        &main_ws,
        &config,
        None,
        "lead-session",
    )
    .await;
    assert!(!result.is_error, "{}", result.content);
    assert!(
        result.content.contains("mate-session"),
        "{}",
        result.content
    );
    assert!(
        result.content.contains(wt_ws.to_str().unwrap()),
        "team_session_list should report the teammate workspace: {}",
        result.content
    );
}

#[tokio::test]
async fn team_session_create_opens_a_teammate_through_the_core_and_sends_its_task() {
    use crate::runtime::team::{TeamMemberCreator, TeamMemberRequest, TeamMembership};
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    /// Stands in for the Core, which is what opens a teammate: a session of its own, with a
    /// membership of its own, joined to the team the creator is in.
    struct RecordingCore {
        base: std::path::PathBuf,
        workspace: std::path::PathBuf,
        requests: Mutex<Vec<TeamMemberRequest>>,
    }

    impl TeamMemberCreator for RecordingCore {
        fn create_member(
            self: Arc<Self>,
            request: TeamMemberRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send>>
        {
            self.requests.lock().expect("requests").push(request);
            let teammate = TeamMembership::for_test(&self.base, &self.workspace);
            Box::pin(async move {
                teammate.join("mate-session", None)?;
                Ok("mate-session".to_owned())
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("team");
    let ws = dir.path().join("repo");
    std::fs::create_dir_all(&ws).unwrap();
    let lead = TeamMembership::for_test(&base, &ws);
    let core = Arc::new(RecordingCore {
        base: base.clone(),
        workspace: ws.clone(),
        requests: Mutex::new(Vec::new()),
    });
    lead.set_creator(Arc::downgrade(
        &(core.clone() as Arc<dyn TeamMemberCreator>),
    ));
    let mut config = super::subagent_sync_tests::sync_test_config(
        &ws,
        crate::runtime::classifier::test_support::MockTransport::with_responses(Vec::new()),
    );
    config.team = lead.clone();

    // A teammate with a task: the Core is asked for it, and the task waits in its mailbox.
    let created = execute_flat_tool(
        "team_session_create",
        json!({"name": "Reviewer", "task": "Review parser.rs"}),
        &ws,
        &config,
        None,
        "lead-session",
    )
    .await;
    assert!(!created.is_error, "{}", created.content);
    assert!(
        created.content.contains("mate-session"),
        "{}",
        created.content
    );
    // Creating one made this session a member, and the task is its mail to the teammate.
    let (_, root) = lead.current("lead-session").expect("the creator joined");
    let mail = crate::runtime::team::drain(&root, "mate-session").unwrap();
    assert_eq!(mail.len(), 1);
    assert_eq!(mail[0].from, "lead-session");
    assert_eq!(mail[0].text, "Review parser.rs");
    {
        let requests = core.requests.lock().expect("requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].creator, "lead-session");
        assert_eq!(requests[0].name.as_deref(), Some("Reviewer"));
        assert_eq!(requests[0].workspace, None);
    }

    // Without a Core to ask, no teammate is created.
    config.team = TeamMembership::for_test(&base, &ws);
    let refused = execute_flat_tool(
        "team_session_create",
        json!({}),
        &ws,
        &config,
        None,
        "solo-session",
    )
    .await;
    assert!(refused.is_error, "{}", refused.content);
    assert!(refused.content.contains("Core"), "{}", refused.content);
}

#[tokio::test]
async fn a_team_task_owner_can_share_subagent_outcomes() -> anyhow::Result<()> {
    use crate::runtime::classifier::test_support::{MockResponse, MockTransport};
    use crate::runtime::team::TeamMembership;
    use serde_json::json;

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let base = root.join("teams");
    let lead = TeamMembership::for_test(&base, root);
    let mate = TeamMembership::for_test(&base, root);
    let outsider = TeamMembership::for_test(&base, root);
    let manager = BackgroundSubagentManager::with_persistence(root.join("tasks.json"));
    let transport = MockTransport::with_handler(|request| {
        let prompt = String::from_utf8_lossy(request.body.as_deref().unwrap());
        let text = if prompt.contains("Report runtime findings") {
            "Runtime findings were verified"
        } else {
            " "
        };
        MockResponse::new(200, super::subagent_sync_tests::text_response(text))
    });
    let config = super::subagent_sync_tests::sync_test_config(root, transport);
    let team_call = async |name: &str, input, membership: &TeamMembership, session: &str| {
        let mut config = config.clone();
        config.team = membership.clone();
        config.request_options.session_id = Some(session.to_owned());
        execute_flat_tool(name, input, root, &config, Some(&manager), session).await
    };

    let dispatch_result = team_call(
        "agent",
        json!({"tasks":[
            {"agent":"explorer", "task":"Report runtime findings"},
            {"agent":"explorer", "task":"Report TUI findings"}
        ]}),
        &mate,
        "mate",
    )
    .await;
    let details = dispatch_result.details.expect("dispatch details");
    let dispatch = details["taskId"].as_str().expect("dispatch reference");
    manager
        .wait(dispatch, &crate::runtime::CancellationToken::new(), None)
        .await?;

    let created = team_call(
        "team_task_create",
        json!({"title":"Audit Vanora"}),
        &lead,
        "lead",
    )
    .await;
    assert!(!created.is_error, "{}", created.content);
    let link = json!({"id":"team-1", "dispatch":dispatch});
    let update = team_call(
        "team_task_update",
        json!({"id":"team-1", "title":"Review runtime"}),
        &lead,
        "lead",
    )
    .await;
    assert!(!update.is_error, "{}", update.content);
    for invalid in [
        json!({"dispatch":","}),
        json!({"dispatch":dispatch, "owner":"mate"}),
        json!({"owner":"self"}),
    ] {
        let mut input = invalid.clone();
        input["id"] = json!("team-1");
        input["title"] = json!("Rejected update");
        let rejected = team_call("team_task_update", input, &mate, "mate").await;
        assert!(rejected.is_error, "{invalid}: {}", rejected.content);
    }
    let claimed = team_call("team_task_claim", json!({"id":"team-1"}), &mate, "mate").await;
    assert!(!claimed.is_error, "{}", claimed.content);
    let foreign = team_call("team_task_update", link.clone(), &lead, "lead").await;
    assert!(foreign.is_error, "{}", foreign.content);
    let linked = team_call("team_task_update", link, &mate, "mate").await;
    assert!(!linked.is_error, "{}", linked.content);

    let shared = team_call("team_task_list", json!({}), &lead, "lead").await;
    assert!(
        shared.content.contains("Runtime findings were verified"),
        "{}",
        shared.content
    );
    assert!(
        shared
            .content
            .contains("without a final assistant response"),
        "{}",
        shared.content
    );
    for index in 1..=2 {
        assert!(
            shared.content.contains(&format!("{dispatch}/{index}")),
            "{}",
            shared.content
        );
    }
    let assigned = team_call(
        "team_task_update",
        json!({"id":"team-1","owner":"lead"}),
        &mate,
        "mate",
    )
    .await;
    assert!(!assigned.is_error, "{}", assigned.content);
    let unshared = team_call("team_task_list", json!({}), &outsider, "outsider").await;
    assert!(
        unshared.content.contains("Review runtime")
            && unshared.content.contains("owner=lead")
            && !unshared.content.contains(dispatch),
        "{}",
        unshared.content
    );
    Ok(())
}

async fn execute_flat_tool(
    name: &str,
    input: serde_json::Value,
    root: &std::path::Path,
    config: &crate::runtime::SubagentConfig,
    subagents: Option<&BackgroundSubagentManager>,
    session_id: &str,
) -> super::ToolResult {
    let workspace = crate::runtime::tool_fs::ToolWorkspace::local(root).unwrap();
    let executor: std::sync::Arc<dyn crate::runtime::tool_command::ToolCommandExecutor> =
        std::sync::Arc::new(crate::runtime::tool_command::LocalToolCommandExecutor::default());
    let call = crate::runtime::model::ToolCall {
        id: "flat-tool-call".to_owned(),
        name: name.to_owned(),
        input,
        arguments_error: None,
    };
    super::execute(super::ToolExecuteContext {
        call: &call,
        input_schema: None,
        root,
        workspace: &workspace,
        command_executor: &executor,
        desktop: None,
        codex_clock: false,
        permissions: &mut crate::runtime::permissions::SessionPermissions::new(
            crate::runtime::legacy_permission_preset(PermissionMode::Allow),
            crate::runtime::permissions::PermissionRules::empty(),
            false,
        ),
        reviewer: None,
        interaction: None,
        queue: None,
        steering: &Default::default(),
        session_allowed_tools: &mut HashSet::new(),
        mcp: &mut crate::runtime::mcp::McpClientManager::empty(root.to_path_buf()),
        goal: &mut crate::runtime::GoalState::default(),
        todos: &mut crate::runtime::TodoState::default(),
        persist_goal: &mut |_: &crate::runtime::GoalState| Ok(()),
        persist_todos: &mut |_: &crate::runtime::TodoState| Ok(()),
        publish_preview: None,
        persist_plan: &mut |_: &crate::runtime::permissions::PlanState| Ok(()),
        emit_event: &mut |_: crate::runtime::AgentEvent| Ok(()),
        codemode_store: &mut crate::runtime::codemode::CodeModeStore::new(),
        workflows: &mut crate::runtime::workflow::WorkflowRegistry::default(),
        persist_codemode_store: &mut |_: &crate::runtime::codemode::StoreWrites| Ok(()),
        subagent_config: config,
        background_subagents: subagents,
        cancellation: &crate::runtime::CancellationToken::new(),
        allowed_tools: None,
        model_image_resize: None,
        execution_started_at: &mut None,
        plugins: None,
        session_id,
        session_search: None,
        plugin_actions: None,
        multi_user_mode: crate::runtime::multi_user::SuperAgentTurnMode::SingleUser,
    })
    .await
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
        report_due: false,
    };
    let registration = manager.begin_run(start, false).expect("run registration");
    let roster = super::sibling_roster(&manager, None);
    assert!(roster.contains(registration.run.task_id()), "{roster}");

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
        report_due: false,
    };
    let owned_registration = manager.begin_run(owned, false).expect("owned registration");
    let foreign_roster = super::sibling_roster(&manager, Some("session-b"));
    assert!(
        !foreign_roster.contains(owned_registration.run.task_id()),
        "sibling roster must exclude runs belonging to another session: {foreign_roster}"
    );
    let (foreign_list, _) = super::list_subagent_runs(Some(&manager), Some("session-b"))
        .await
        .unwrap();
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
