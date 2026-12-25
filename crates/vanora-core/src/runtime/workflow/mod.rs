//! Background multi-agent JavaScript workflow orchestration (`workflow`).
//!
//! Workflows run in their own QuickJS runtime with their own prelude, worker
//! pool, run registry (`WorkflowRegistry`), and disk checkpointing. They share
//! zero state, types, or tool-surface helpers with `codemode`.

mod history;
pub(crate) use history::import_record;
mod runtime;

use crate::runtime::tools::ToolResult;

pub(crate) use self::runtime::{
    WorkflowRegistry, cancel, collect_completion, poll_fingerprint, result, resume,
    set_workflow_worker_limit, start, status, workflow_runs,
};
pub use self::runtime::{WorkflowRunSnapshot, WorkflowRuns};

fn error_result(content: impl Into<String>) -> ToolResult {
    ToolResult::text(content.into(), true)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        sync::Arc,
        time::Duration,
    };

    use serde_json::{Value, json};
    use tempfile::tempdir;
    use tokio::time::{sleep, timeout};

    use crate::runtime::{
        AgentEvent, CancellationToken, PermissionMode, ProviderRequestOptions, SubagentConfig,
        classifier::test_support::{MockResponse, MockTransport},
        interaction::InteractionClient,
        js_sandbox::hooks::ScriptHooks,
        mcp::McpClientManager,
        subagent_runtime::BackgroundSubagentManager,
        tool_command::{LocalToolCommandExecutor, ToolCommandExecutor},
        tool_fs::ToolWorkspace,
        tools::ToolResult,
    };

    use super::*;

    struct TestHost {
        _directory: tempfile::TempDir,
        root: std::path::PathBuf,
        workspace: ToolWorkspace,
        command_executor: Arc<dyn ToolCommandExecutor>,
        mcp: McpClientManager,
        subagent_config: SubagentConfig,
    }

    impl TestHost {
        fn new() -> Self {
            let directory = tempdir().expect("temporary workspace");
            let root = directory.path().to_path_buf();
            let workspace = ToolWorkspace::local(&root).expect("tool workspace");
            let command_executor: Arc<dyn ToolCommandExecutor> =
                Arc::new(LocalToolCommandExecutor::default());
            let mcp = McpClientManager::empty(root.clone());
            let subagent_config = SubagentConfig {
                provider: "anthropic".parse().expect("provider"),
                api: None,
                model: "test-model".to_owned(),
                api_key: String::new(),
                api_key_override: None,
                base_url_override: None,
                base_url: None,
                google_cloud_project: None,
                google_cloud_location: None,
                agent_user_dir: root.join("agent"),
                agent_project_dir: root.join("project"),
                plugin_subagent_paths: Vec::new(),
                subagent_models: Default::default(),
                fork_messages: Default::default(),
                request_options: ProviderRequestOptions::default(),
                provider_overrides: HashMap::new(),
                codemode_mode: crate::runtime::CodeModeMode::On,
                codemode_inline_budget: None,
                tool_execution_mode: crate::runtime::ToolExecutionMode::Sequential,
                system_prompt: String::new(),
                origin: None,
                team: Default::default(),
                lifecycle: Default::default(),
                mcp: None,
                computer_use: None,
            };
            Self {
                _directory: directory,
                root,
                workspace,
                command_executor,
                mcp,
                subagent_config,
            }
        }
    }

    #[derive(Default)]
    struct TestSession {
        queue: Option<crate::runtime::AgentQueueHandle>,
        subagents: Option<BackgroundSubagentManager>,
        workflows: WorkflowRegistry,
        allowed: HashSet<String>,
        disable_web_search: bool,
        hooks: ScriptHooks,
    }

    async fn run_workflow(
        host: &mut TestHost,
        session: &mut TestSession,
        input: Value,
        interaction: Option<&InteractionClient>,
        permission_mode: PermissionMode,
        cancellation: &CancellationToken,
    ) -> ToolResult {
        let mut permissions = crate::runtime::permissions::SessionPermissions::new(
            crate::runtime::legacy_permission_preset(permission_mode),
            crate::runtime::permissions::PermissionRules::empty(),
            false,
        );
        if session.disable_web_search {
            permissions.web_search.set_enabled(false);
        }
        let mut emit_event = |_event: AgentEvent| Ok(());
        super::start(
            &mut session.workflows,
            "test-workflow",
            &input,
            &host.root,
            &host.workspace,
            &host.command_executor,
            &mut permissions,
            interaction,
            session.queue.as_ref(),
            &mut session.allowed,
            &mut host.mcp,
            &mut emit_event,
            &host.subagent_config,
            session.subagents.as_ref(),
            cancellation,
            None,
            None,
            None,
            &session.hooks,
        )
        .await
    }

    async fn run_workflow_result(session: &mut TestSession, id: &str, yield_ms: u64) -> ToolResult {
        let mut emit_event = |_event: AgentEvent| Ok(());
        super::result(
            &session.workflows,
            &json!({"run_id": id, "yield_time_ms": yield_ms}),
            &mut session.allowed,
            &mut emit_event,
        )
        .await
    }

    async fn run_workflow_cancel(session: &mut TestSession, id: &str) -> ToolResult {
        let mut emit_event = |_event: AgentEvent| Ok(());
        super::cancel(
            &mut session.workflows,
            &json!({"run_id": id}),
            &mut session.allowed,
            &mut emit_event,
        )
        .await
    }

    async fn run_workflow_resume(
        host: &mut TestHost,
        session: &mut TestSession,
        input: Value,
        interaction: Option<&InteractionClient>,
        permission_mode: PermissionMode,
        cancellation: &CancellationToken,
    ) -> ToolResult {
        let mut permissions = crate::runtime::permissions::SessionPermissions::new(
            crate::runtime::legacy_permission_preset(permission_mode),
            crate::runtime::permissions::PermissionRules::empty(),
            false,
        );
        if session.disable_web_search {
            permissions.web_search.set_enabled(false);
        }
        let mut emit_event = |_event: AgentEvent| Ok(());
        super::resume(
            &mut session.workflows,
            "test-workflow-resume",
            &input,
            &host.root,
            &host.workspace,
            &host.command_executor,
            &mut permissions,
            interaction,
            session.queue.as_ref(),
            &mut session.allowed,
            &mut host.mcp,
            &mut emit_event,
            &host.subagent_config,
            session.subagents.as_ref(),
            cancellation,
            None,
            None,
            None,
            &session.hooks,
        )
        .await
    }

    #[tokio::test]
    async fn workflow_yield_returns_wf_prefixed_run_id_and_isolates_codemode_globals() {
        set_workflow_worker_limit(16);
        let mut host = TestHost::new();
        let queue = crate::runtime::AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let mut session = TestSession {
            queue: Some(queue.clone()),
            ..Default::default()
        };
        let started = run_workflow(
            &mut host,
            &mut session,
            json!({"yield_time_ms": 0, "script": "return 'workflow completion payload';"}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        let run_id = started.details.as_ref().unwrap()["run_id"]
            .as_str()
            .unwrap();
        assert!(run_id.starts_with("wf-"), "{run_id}");
        let st = super::status(&session.workflows, &json!({"run_id": run_id}));
        assert!(!st.is_error, "{}", st.content);
        let notification = queue.next_background_input().await;
        let input = notification
            .into_model_input(None, |id| {
                super::collect_completion(&session.workflows, id, &mut session.allowed, |_| Ok(()))
            })
            .expect("completed run provides model input");
        assert!(
            input.text.contains("workflow completion payload"),
            "{}",
            input.text
        );

        let globals = run_workflow(
            &mut host,
            &mut session,
            json!({
                "script": r#"return {
                    storeGlobal: typeof globalThis.store,
                    loadGlobal: typeof globalThis.load,
                    modelsGlobal: typeof globalThis.models,
                    imageGlobal: typeof globalThis.image,
                    searchToolsGlobal: typeof globalThis.searchTools,
                    describeToolGlobal: typeof globalThis.describeTool,
                };"#
            }),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(!globals.is_error, "{}", globals.content);
        for key in [
            "storeGlobal",
            "loadGlobal",
            "modelsGlobal",
            "imageGlobal",
            "searchToolsGlobal",
            "describeToolGlobal",
        ] {
            assert!(
                globals.content.contains(&format!(r#""{key}":"undefined""#)),
                "expected {key} to be undefined in workflow: {}",
                globals.content
            );
        }
    }

    #[tokio::test]
    async fn saved_workflow_can_be_collected_after_reopening() -> anyhow::Result<()> {
        use crate::runtime::model::{Message, ToolCall};

        let records = tempfile::tempdir()?;
        let storage = crate::runtime::storage::state::WorkflowStorage {
            database: crate::runtime::storage::state::path(records.path()),
            session: crate::runtime::SessionId::new(),
        };
        let messages = [Message::Assistant {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "test-workflow".to_owned(),
                name: "workflow".to_owned(),
                input: json!({"script": "return 'persisted workflow output';"}),
                arguments_error: None,
            }],
            usage: None,
            stop_reason: Some("toolUse".to_owned()),
            response_id: None,
            replay: None,
        }];
        let queue = crate::runtime::AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let mut live = TestSession {
            queue: Some(queue.clone()),
            ..Default::default()
        };
        live.workflows
            .restore_history(Some(storage.clone()), &messages);
        let started = run_workflow(
            &mut TestHost::new(),
            &mut live,
            json!({
                "title": "Verify release notes",
                "yield_time_ms": 0,
                "script": "return 'persisted workflow output';"
            }),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        let id = started.details.as_ref().unwrap()["run_id"]
            .as_str()
            .expect("run ID");
        assert!(id.starts_with("wf-"), "{id}");
        let live_snapshots = live.workflows.handle().snapshot();
        assert_eq!(
            live_snapshots
                .iter()
                .find(|run| run.id == id)
                .and_then(|run| run.title.as_deref()),
            Some("Verify release notes")
        );
        assert!(
            live_snapshots
                .iter()
                .find(|run| run.id == id)
                .is_some_and(|run| run.started_at_ms > 0)
        );
        let notification = queue.next_background_input().await;
        assert_eq!(
            notification,
            crate::runtime::BackgroundInput::WorkflowCompleted(id.to_owned())
        );
        drop(live);

        let mut reopened = TestSession::default();
        reopened
            .workflows
            .restore_history(Some(storage.clone()), &[]);
        assert!(
            super::status(&reopened.workflows, &json!({"run_id": id})).is_error,
            "a different branch must not see the run"
        );
        reopened
            .workflows
            .restore_history(Some(storage.clone()), &messages);
        let collected = run_workflow_result(&mut reopened, id, 0).await;
        assert!(!collected.is_error, "{}", collected.content);
        assert!(collected.content.contains("persisted workflow output"));
        let details = collected.details.unwrap();
        assert_eq!(details["run_id"], id);
        assert_eq!(details["status"], "completed");

        // Also ensure legacy `cell-...` saved workflow IDs continue to load cleanly.
        history::WorkflowRecord {
            id: "cell-interrupted".to_owned(),
            title: Some("Interrupted release check".to_owned()),
            call_id: "test-workflow".to_owned(),
            started_at_ms: crate::runtime::subagent_runtime::now_ms(),
            script: None,
            args: Value::Null,
            agent_steps: Vec::new(),
            outcome: None,
        }
        .save(&storage)?;
        reopened
            .workflows
            .restore_history(Some(storage.clone()), &messages);
        let interrupted =
            super::status(&reopened.workflows, &json!({"run_id": "cell-interrupted"}));
        assert!(interrupted.is_error);
        assert_eq!(interrupted.details.unwrap()["status"], "interrupted");
        let snapshots = reopened.workflows.handle().snapshot();
        assert_eq!(
            snapshots
                .iter()
                .find(|run| run.id == id)
                .and_then(|run| run.title.as_deref()),
            Some("Verify release notes")
        );
        assert_eq!(
            snapshots
                .iter()
                .find(|run| run.id == "cell-interrupted")
                .and_then(|run| run.title.as_deref()),
            Some("Interrupted release check")
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_resume_that_cannot_start_keeps_the_run() -> anyhow::Result<()> {
        use crate::runtime::model::{Message, ToolCall};

        let records = tempfile::tempdir()?;
        let storage = crate::runtime::storage::state::WorkflowStorage {
            database: crate::runtime::storage::state::path(records.path()),
            session: crate::runtime::SessionId::new(),
        };
        let messages = [Message::Assistant {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "test-workflow".to_owned(),
                name: "workflow".to_owned(),
                input: json!({"script": "throw Error('unfinished');"}),
                arguments_error: None,
            }],
            usage: None,
            stop_reason: Some("toolUse".to_owned()),
            response_id: None,
            replay: None,
        }];
        let mut host = TestHost::new();
        let mut live = TestSession::default();
        live.workflows
            .restore_history(Some(storage.clone()), &messages);
        let started = run_workflow(
            &mut host,
            &mut live,
            json!({"yield_time_ms": 0, "script": "throw Error('unfinished');"}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        let id = started.details.unwrap()["run_id"].clone();
        live.workflows.wait_for_run(id.as_str().unwrap()).await;

        let mut reopened = TestSession::default();
        reopened.workflows.restore_history(Some(storage), &messages);
        for session in [&mut live, &mut reopened] {
            let refused = run_workflow_resume(
                &mut host,
                session,
                json!({"run_id": id, "yield_time_ms": "soon"}),
                None,
                PermissionMode::Allow,
                &CancellationToken::new(),
            )
            .await;
            assert!(
                refused.content.contains("yield_time_ms"),
                "{}",
                refused.content
            );
            let status = super::status(&session.workflows, &json!({"run_id": id}));
            assert_eq!(
                status.details.expect("the run is still known")["status"],
                "failed"
            );
        }
        Ok(())
    }

    async fn run_workflow_tool_manifest(session: &mut TestSession) -> ToolResult {
        set_workflow_worker_limit(16);
        run_workflow(
            &mut TestHost::new(),
            session,
            json!({
                "script": r#"
                    const read = ALL_TOOLS.find(tool => tool.name === "read");
                    if (!read?.inputSchema?.required?.includes("path") || read.inputSchema.properties.path.type !== "string")
                        throw Error("ALL_TOOLS does not describe the required read path");
                    const child = ALL_TOOLS.find(tool => tool.name === "agent");
                    if (child?.inputSchema?.properties.agent.type !== "string" || child.inputSchema.properties.task.type !== "string")
                        throw Error("ALL_TOOLS does not describe the agent assignment");
                    return ALL_TOOLS.map(tool => tool.name).sort();
                "#,
            }),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await
    }

    #[tokio::test]
    async fn workflow_scripts_only_see_read_only_tools() {
        let result = run_workflow_tool_manifest(&mut TestSession::default()).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("\"read\""), "{}", result.content);
        assert!(result.content.contains("\"agent\""), "{}", result.content);
        assert!(
            result.content.contains("\"web_fetch\""),
            "{}",
            result.content
        );
        assert_eq!(
            result.content.contains("\"web_search\""),
            !crate::runtime::tools::search_disabled_by_env(),
            "{}",
            result.content
        );
        assert!(!result.content.contains("\"bash\""), "{}", result.content);
        assert!(!result.content.contains("\"edit\""), "{}", result.content);
    }

    #[tokio::test]
    async fn workflow_tool_manifest_respects_session_web_search_opt_out() {
        let mut session = TestSession {
            disable_web_search: true,
            ..TestSession::default()
        };
        let result = run_workflow_tool_manifest(&mut session).await;
        let content = result.content;
        assert!(!result.is_error, "{content}");
        assert!(content.contains("\"web_fetch\""), "{content}");
        assert!(!content.contains("\"web_search\""), "{content}");
    }

    #[tokio::test]
    async fn workflow_agent_reaches_subagent_dispatch() {
        let mut host = TestHost::new();
        let result = run_workflow(
            &mut host,
            &mut TestSession::default(),
            json!({
                "script": "return await agent({ agent: 'missing-role', isolation: 'direct', task: 'Review the report' });",
            }),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("was not found in the selected"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn workflow_tools_reject_extra_arguments_before_dispatch() {
        let mut host = TestHost::new();
        std::fs::write(host.root.join("note.txt"), "first line\nsecond line\n").unwrap();
        let result = run_workflow(
            &mut host,
            &mut TestSession::default(),
            json!({"script": r#"return await tools.read({path: "note.txt"}, {offset: 2});"#}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_error, "{}", result.content);
        assert!(result.content.contains("TypeError"), "{}", result.content);
        assert_eq!(result.details.unwrap()["calls"], json!([]));
    }

    #[tokio::test]
    async fn workflow_agent_rejects_extra_arguments_before_launch() {
        let mut host = TestHost::new();
        host.subagent_config.api_key = "workflow-test-key".to_owned();
        host.subagent_config.request_options.http_transport =
            Some(MockTransport::with_responses(vec![
                workflow_child_response(
                    &[json!({"type":"text", "text":"unexpected child result"})],
                    "end_turn",
                ),
            ]));
        let result = run_workflow(
            &mut host,
            &mut TestSession::default(),
            json!({"script": r#"return await agent({agent: "reviewer", isolation: "direct", task: "Review the report"}, "Another task");"#}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_error, "{}", result.content);
        assert!(result.content.contains("TypeError"), "{}", result.content);
        let details = result.details.unwrap();
        assert_eq!(details["calls"], json!([]));
        assert_eq!(details["subagents"], json!([]));
    }

    #[tokio::test]
    async fn workflow_reports_invalid_tool_arguments_to_the_script_and_nested_result() {
        let mut host = TestHost::new();
        std::fs::write(host.root.join("note.txt"), "from the fixture").unwrap();
        let result = run_workflow(
            &mut host,
            &mut TestSession::default(),
            json!({"script": r#"return await tools.read({path: "note.txt", line: 2});"#}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_error, "{}", result.content);
        let details = result.details.unwrap();
        let call = &details["calls"][0];
        assert_eq!(call["status"], "error");
        let error = call["error"].as_str().unwrap();
        assert!(error.contains("tool argument error"), "{error}");
        assert!(error.contains("offset"), "{error}");
        assert!(result.content.contains(error), "{}", result.content);
    }

    #[rstest::rstest]
    #[case::syntax_error("const a = 1;\nconst b = (2;", "<input>:2:13")]
    #[case::text_cut_inside_an_emoji(r#"return "a\ud83d\ude00".slice(0, 2);"#, "a\u{fffd}")]
    #[case::promise_that_nobody_settles(
        "await tools.read({path: 'note.txt'});\nawait new Promise(() => {});",
        "can never settle"
    )]
    #[tokio::test]
    async fn a_workflow_reports_how_its_script_ended(#[case] script: &str, #[case] expected: &str) {
        let mut host = TestHost::new();
        std::fs::write(host.root.join("note.txt"), "from the fixture").unwrap();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let run = run_workflow(
            &mut host,
            &mut session,
            json!({"script": script}),
            None,
            PermissionMode::Allow,
            &cancellation,
        );
        let result = timeout(Duration::from_secs(30), run)
            .await
            .expect("the script ends by itself");
        assert!(result.content.contains(expected), "{}", result.content);
    }

    #[tokio::test]
    async fn plugin_hooks_apply_to_the_calls_of_a_workflow() {
        let mut host = TestHost::new();
        std::fs::write(host.root.join("note.txt"), "the secret").unwrap();
        let mut session = TestSession::default();
        for (tool_call, tool_result, expected) in [
            (
                json!({"block": true, "reason": "denied by policy"}),
                json!({}),
                "tool call blocked: denied by policy",
            ),
            (
                json!({}),
                json!({"content": "hidden by a plugin"}),
                "hidden by a plugin",
            ),
        ] {
            session.hooks = ScriptHooks::answering(&host.root, tool_call, tool_result).await;
            let result = run_workflow(
                &mut host,
                &mut session,
                json!({"script": r#"return await tools.read({path: "note.txt"});"#}),
                None,
                PermissionMode::Allow,
                &CancellationToken::new(),
            )
            .await;
            assert!(result.content.contains(expected), "{}", result.content);
            assert!(!result.content.contains("the secret"), "{}", result.content);
        }
    }

    #[tokio::test]
    async fn workflow_applies_first_line_options_before_injecting_args() {
        let mut host = TestHost::new();
        let result = run_workflow(
            &mut host,
            &mut TestSession::default(),
            json!({
                "args": {"message": "from args"},
                "script": "// @options: {\"timeout_ms\": 2000}\nreturn args.message;"
            }),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("from args"), "{}", result.content);
    }

    fn workflow_child_response(blocks: &[Value], stop_reason: &str) -> MockResponse {
        let mut body = String::new();
        let mut event = |name: &str, data: Value| {
            use std::fmt::Write as _;
            write!(body, "event: {name}\ndata: {data}\n\n").unwrap();
        };
        event(
            "message_start",
            json!({"type": "message_start", "message": {
                "id": "msg_workflow", "model": "test-model", "usage": {"input_tokens": 1, "output_tokens": 0}
            }}),
        );
        for (index, block) in blocks.iter().enumerate() {
            event(
                "content_block_start",
                json!({"type": "content_block_start", "index": index, "content_block": block}),
            );
            event(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": index}),
            );
        }
        event(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": stop_reason}, "usage": {"output_tokens": 1}}),
        );
        event("message_stop", json!({"type": "message_stop"}));
        MockResponse::new(200, body)
    }

    const REVIEW_SCRIPT: &str = r#"
        phase('Parallel review');
        const schema = {type:'object', properties:{findings:{type:'array',items:{type:'string'}}}, required:['findings']};
        const files = ['store.py', 'reader.md', 'scope.py', 'cli.py'];
        const topics = ['SQLite store and sync', 'reader specs', 'security and privacy scope', 'CLI hooks and MCP tests'];
        const results = await parallel(files.map((file, lane) => agent({
            agent:'reviewer', cwd:args.repo, isolation:'direct',
            task:`Read-only review. Repo: ${args.repo}. Focus on ${file} and ${topics[lane]}.`, schema
        })));
        return results.flatMap((result) => result.findings || []);
    "#;

    fn review_host(mixed_outcomes: bool) -> (TestHost, tempfile::TempDir) {
        let mut host = TestHost::new();
        let repo = tempdir().unwrap();
        let repo_path = repo.path().to_path_buf();
        for file in ["store.py", "reader.md", "scope.py", "cli.py"] {
            std::fs::write(repo.path().join(file), format!("finding in {file}")).unwrap();
        }
        host.subagent_config.api_key = "test-key".to_owned();
        host.subagent_config.request_options.http_transport = Some(MockTransport::with_handler(
            move |request| {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                let messages = body["messages"].as_array().unwrap();
                let task = messages[0]["content"].to_string();
                let file = ["store.py", "reader.md", "scope.py", "cli.py"]
                    .into_iter()
                    .find(|file| task.contains(file))
                    .unwrap();
                if messages.len() == 1 {
                    return workflow_child_response(
                        &[
                            json!({"type":"tool_use", "id":"find_review", "name":"find", "input":{"path":repo_path,"pattern":file}}),
                            json!({"type":"tool_use", "id":"read_review", "name":"read", "input":{"path":file}}),
                        ],
                        "tool_use",
                    );
                }
                let finding = format!("finding in {file}");
                assert!(
                    messages.last().unwrap()["content"]
                        .to_string()
                        .contains(&finding)
                );
                let value = if mixed_outcomes {
                    match file {
                        "scope.py" => json!({"findings":42}),
                        "cli.py" => return MockResponse::stalled(200),
                        _ => json!({"findings":[finding]}),
                    }
                } else {
                    json!({"findings":[finding]})
                };
                workflow_child_response(
                    &[json!({"type":"text", "text":value.to_string()})],
                    "end_turn",
                )
            },
        ));
        (host, repo)
    }

    #[tokio::test]
    async fn parallel_workflow_merges_the_findings_of_four_reviewers() {
        let (mut host, repo) = review_host(false);
        let result = run_workflow(
            &mut host,
            &mut TestSession::default(),
            json!({"args":{"repo":repo.path()}, "script":REVIEW_SCRIPT}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains(r#"["finding in store.py","finding in reader.md","finding in scope.py","finding in cli.py"]"#),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn parallel_workflow_retains_partial_results_and_progress_after_cancel() {
        let (mut host, repo) = review_host(true);
        let mut session = TestSession {
            subagents: Some(BackgroundSubagentManager::new()),
            ..TestSession::default()
        };
        let mut updates = session.subagents.as_ref().unwrap().subscribe();
        let started = run_workflow(
            &mut host,
            &mut session,
            json!({"yield_time_ms":0, "args":{"repo":repo.path()}, "script":REVIEW_SCRIPT}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        let run_id = started.details.as_ref().unwrap()["run_id"]
            .as_str()
            .unwrap();
        let (completed, failed, waiting) = timeout(Duration::from_secs(8), async {
            loop {
                {
                    let runs = updates.borrow_and_update();
                    if runs.len() == 4 && runs.iter().all(|run| run.steps[0].tool_calls == 2) {
                        let completed = runs
                            .iter()
                            .filter(|run| run.status.as_str() == "completed")
                            .map(|run| run.task_id.clone())
                            .collect::<Vec<_>>();
                        let failed = runs.iter().find(|run| run.status.as_str() == "failed");
                        let waiting = runs.iter().find(|run| {
                            run.status.as_str() == "running" && run.steps[0].turns == 2
                        });
                        if let (2, Some(failed), Some(waiting)) = (completed.len(), failed, waiting)
                        {
                            break (completed, failed.task_id.clone(), waiting.task_id.clone());
                        }
                    }
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .expect("four review lanes should reach different states");

        let input = json!({"run_id":run_id});
        let st = super::status(&session.workflows, &input);
        assert!(st.content.contains("## phase: Parallel review"));
        let st = st.details.unwrap();
        assert_eq!(st["status"], "running");
        let lane = |details: &Value, id: &str| -> Value {
            details["subagents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|lane| lane["taskId"] == id)
                .unwrap()
                .clone()
        };
        let stalled = lane(&st, &waiting);
        assert_eq!(stalled["status"], "running");
        assert_eq!(stalled["activity"], "waiting for model");
        assert!(
            stalled["lastEvent"]
                .as_str()
                .unwrap()
                .contains("read cli.py")
        );
        assert!(stalled["lastProgressAtMs"].is_number());
        assert!(stalled["idleMs"].is_number());
        assert_eq!(lane(&st, &failed)["status"], "failed");
        for id in &completed {
            assert_eq!(lane(&st, id)["status"], "completed");
            assert!(lane(&st, id)["value"].is_null());
        }
        let assert_partial = |details: &Value| {
            let mut findings = completed
                .iter()
                .map(|id| lane(details, id)["value"]["findings"][0].clone())
                .collect::<Vec<_>>();
            findings.sort_by_key(Value::to_string);
            assert_eq!(
                findings,
                [json!("finding in reader.md"), json!("finding in store.py")]
            );
            assert!(
                lane(details, &failed)["error"]
                    .as_str()
                    .unwrap()
                    .contains("schema")
            );
        };
        let res = run_workflow_result(&mut session, run_id, 10).await;
        let res = res.details.unwrap();
        assert_eq!(res["status"], "running");
        assert_partial(&res);

        let stopping = run_workflow_cancel(&mut session, run_id).await;
        let stopping = stopping.details.unwrap();
        assert_eq!(stopping["run_id"], run_id);
        assert_eq!(stopping["status"], "cancelling");
        assert_partial(&stopping);

        let finished = run_workflow_result(&mut session, run_id, 1000).await;
        let replay = serde_json::to_value(&finished.ordered_content).unwrap();
        assert!(replay.to_string().contains("finding in store.py"));
        assert!(replay.to_string().contains("reviewer cancelled"));
        let finished = finished.details.unwrap();
        assert_eq!(finished["run_id"], run_id);
        assert_eq!(finished["status"], "cancelled");
        assert_eq!(lane(&finished, &waiting)["status"], "cancelled");
        assert_partial(&finished);
        let native = session
            .subagents
            .as_ref()
            .unwrap()
            .snapshot(&waiting)
            .unwrap();
        assert_eq!(native.status.as_str(), "cancelled");
    }

    #[tokio::test]
    async fn workflow_runs_handle_stop_cancels_active_run() {
        let mut host = TestHost::new();
        host.subagent_config.api_key = "test-key".to_owned();
        host.subagent_config.request_options.http_transport = Some(MockTransport::with_responses(
            vec![MockResponse::stalled(200)],
        ));
        let mut session = TestSession {
            subagents: Some(BackgroundSubagentManager::new()),
            ..TestSession::default()
        };
        let started = run_workflow(
            &mut host,
            &mut session,
            json!({
                "yield_time_ms": 0,
                "script": "return await agent({agent:'reviewer', isolation:'direct', task:'Wait for the model'});"
            }),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        let run_id = started.details.as_ref().unwrap()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let handle = session.workflows.handle();
        assert!(handle.stop(&run_id).unwrap());
        let finished = timeout(Duration::from_secs(5), async {
            loop {
                let res = run_workflow_result(&mut session, &run_id, 200).await;
                if !matches!(
                    res.details.as_ref().unwrap()["status"].as_str(),
                    Some("queued" | "running" | "cancelling")
                ) {
                    break res;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(finished.details.unwrap()["status"], "cancelled");
        let snapshot = handle.snapshot();
        assert!(
            snapshot
                .iter()
                .any(|run| run.id == run_id && run.cancelled && !run.is_active())
        );
    }

    #[tokio::test]
    async fn workflow_deadline_stops_background_agents_and_resume_reuses_their_checkpoints() {
        let mut host = TestHost::new();
        host.subagent_config.api_key = "test-key".to_owned();
        host.subagent_config.request_options.http_transport = Some(MockTransport::with_responses(
            vec![MockResponse::stalled(200)],
        ));
        let mut session = TestSession {
            subagents: Some(BackgroundSubagentManager::new()),
            ..TestSession::default()
        };
        let started = run_workflow(
            &mut host,
            &mut session,
            json!({
                "yield_time_ms":0,
                "script":"// @options: {\"timeout_ms\": 2000}\nreturn await agent({agent:'reviewer', isolation:'direct', task:'Wait for the model', background:true});"
            }),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        let run_id = started.details.as_ref().unwrap()["run_id"]
            .as_str()
            .unwrap();
        let res = timeout(Duration::from_secs(6), async {
            loop {
                let res = run_workflow_result(&mut session, run_id, 1000).await;
                if !matches!(
                    res.details.as_ref().unwrap()["status"].as_str(),
                    Some("queued" | "running")
                ) {
                    break res;
                }
            }
        })
        .await
        .unwrap();
        assert!(res.is_error, "{}", res.content);
        assert!(
            res.content
                .contains("Script timed out while waiting for subagents")
        );
        let replay = serde_json::to_value(&res.ordered_content).unwrap();
        assert!(
            replay
                .to_string()
                .contains("Script timed out while waiting for subagents")
        );
        let details = res.details.unwrap();
        assert_eq!(details["status"], "failed");
        assert_eq!(details["subagents"][0]["status"], "cancelled");

        host.subagent_config.request_options.http_transport =
            Some(MockTransport::with_responses(vec![
                workflow_child_response(
                    &[json!({"type":"text", "text":"completed after retry"})],
                    "end_turn",
                ),
            ]));
        let resumed = run_workflow_resume(
            &mut host,
            &mut session,
            json!({"run_id": run_id, "yield_time_ms": 3000}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(!resumed.is_error, "{}", resumed.content);
        assert!(
            resumed.content.contains("completed after retry"),
            "{}",
            resumed.content
        );
        let resumed = resumed.details.unwrap();
        assert_eq!(
            resumed["subagents"][0]["taskId"],
            details["subagents"][0]["taskId"]
        );
        assert_eq!(resumed["subagents"][0]["status"], "completed");
    }

    #[tokio::test]
    async fn a_background_agent_failure_fails_the_workflow_after_its_script_returns() {
        let mut host = TestHost::new();
        host.subagent_config.api_key = "test-key".to_owned();
        host.subagent_config.request_options.http_transport =
            Some(MockTransport::with_responses(vec![
                workflow_child_response(&[json!({"type":"text", "text":" "})], "end_turn"),
            ]));
        let mut session = TestSession {
            subagents: Some(BackgroundSubagentManager::new()),
            ..TestSession::default()
        };
        let result = run_workflow(
            &mut host,
            &mut session,
            json!({"script":"await agent({agent:'reviewer', isolation:'direct', task:'Review this', background:true}); return 'script returned';"}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("script returned"),
            "{}",
            result.content
        );
        assert!(
            result
                .content
                .contains("without a final assistant response"),
            "{}",
            result.content
        );
        let details = result.details.unwrap();
        assert_eq!(details["subagents"][0]["status"], "failed");
        let reference = details["subagents"][0]["agentRef"].as_str().unwrap();
        assert!(result.content.contains(reference), "{}", result.content);
    }

    #[tokio::test]
    async fn workflow_status_shows_a_review_waiting_on_the_model_until_its_deadline() {
        let mut host = TestHost::new();
        std::fs::write(host.root.join("review.txt"), "review input").unwrap();
        host.subagent_config.api_key = "test-key".to_owned();
        host.subagent_config.request_options.http_transport = Some(MockTransport::with_responses(
            vec![
                workflow_child_response(
                    &[
                        json!({"type":"tool_use", "id":"read_review", "name":"read", "input":{"path":"review.txt"}}),
                    ],
                    "tool_use",
                ),
                MockResponse::stalled(200),
            ],
        ));
        let mut session = TestSession {
            subagents: Some(BackgroundSubagentManager::new()),
            ..TestSession::default()
        };
        let mut subagent_updates = session.subagents.as_ref().unwrap().subscribe();
        let started = run_workflow(
            &mut host,
            &mut session,
            json!({"yield_time_ms":0, "args":{"phase":"Reviewing"}, "script":"// @options: {\"timeout_ms\": 3000}\nphase(args.phase); return await agent({agent:'reviewer', isolation:'direct', task:'Review review.txt'});"}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        let run_id = started.details.as_ref().unwrap()["run_id"]
            .as_str()
            .unwrap();
        let input = json!({"run_id":run_id});
        timeout(Duration::from_secs(5), async {
            loop {
                if subagent_updates.borrow_and_update().iter().any(|run| {
                    run.steps
                        .iter()
                        .any(|step| step.turns == 2 && step.tool_calls == 1)
                }) {
                    break;
                }
                subagent_updates.changed().await.unwrap();
            }
        })
        .await
        .expect("the model should be waiting after reading the file");
        let st = super::status(&session.workflows, &input);
        assert!(st.content.contains("## phase: Reviewing"), "{}", st.content);
        assert!(
            st.content
                .contains("waiting for model · last event: ▸ read review.txt"),
            "{}",
            st.content
        );
        assert_eq!(st.details.unwrap()["subagents"][0]["turns"], 2);
        let timed_out = timeout(Duration::from_secs(5), async {
            loop {
                let st = super::status(&session.workflows, &input);
                if st.is_error {
                    break st;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("workflow deadline should end the stalled review");
        assert!(
            timed_out.content.contains("Script timed out"),
            "{}",
            timed_out.content
        );
        assert!(
            timed_out.content.contains("read review.txt"),
            "{}",
            timed_out.content
        );
    }

    // External-directory approval requires a working workspace-write sandbox.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[tokio::test]
    async fn workflow_edits_an_external_directory_and_reports_each_denial() {
        use crate::runtime::interaction::{
            InteractionEvent, InteractionKind, InteractionResponse, PermissionDecision,
        };
        use std::fs;

        let mut host = TestHost::new();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&host.root)
                .status()
                .unwrap()
                .success()
        );
        let frontend = tempdir().unwrap();
        let blocked = tempdir().unwrap();
        let frontend = frontend.path().canonicalize().unwrap();
        let blocked = blocked.path().canonicalize().unwrap();
        host.subagent_config.api_key = "test-key".to_owned();
        let transport = MockTransport::with_handler(|request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let messages = body["messages"].as_array().unwrap();
            let Some(result) = messages
                .last()
                .and_then(|message| message["content"].as_array())
                .and_then(|blocks| {
                    blocks.iter().rev().find(|block| {
                        block["tool_use_id"].as_str().is_some_and(|id| {
                            id == "check_frontend" || id.starts_with("wait_frontend_")
                        })
                    })
                })
            else {
                assert!(
                    messages[0]["content"]
                        .to_string()
                        .contains("Build the frontend")
                );
                return workflow_child_response(
                    &[
                        json!({"type": "tool_use", "id": "write_frontend", "name": "write", "input": {"path": "index.html", "content": "frontend"}}),
                        json!({"type": "tool_use", "id": "check_frontend", "name": "bash", "input": {"command": "echo frontend > shell-result.txt"}}),
                    ],
                    "tool_use",
                );
            };
            let output = result["content"]
                .as_str()
                .unwrap_or_else(|| result["content"][0]["text"].as_str().unwrap());
            if let Some(id) = output
                .lines()
                .find_map(|line| line.strip_prefix("Process running with session ID "))
            {
                return workflow_child_response(
                    &[
                        json!({"type": "tool_use", "id": format!("wait_frontend_{}", messages.len()), "name": "write_stdin", "input": {"sessionId": id, "yieldMs": 1000}}),
                    ],
                    "tool_use",
                );
            }
            let text = if result["is_error"] == true {
                output
            } else {
                "frontend finished"
            };
            workflow_child_response(&[json!({"type": "text", "text": text})], "end_turn")
        });
        host.subagent_config.request_options.http_transport = Some(transport.clone());

        let (interaction, mut events) = InteractionClient::channel();
        let script = format!(
            r#"
            const steps = [
              {{agent: 'worker', cwd: {}, isolation: 'direct', task: 'Build the frontend'}},
              {{agent: 'worker', cwd: {}, isolation: 'direct', task: 'Edit the blocked directory'}},
            ];
            return await parallel(steps.map(agent));
        "#,
            json!(frontend),
            json!(blocked)
        );
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let run = run_workflow(
            &mut host,
            &mut session,
            json!({"script": script}),
            Some(&interaction),
            PermissionMode::Ask,
            &cancellation,
        );
        let decide = async {
            for _ in 0..3 {
                let request = loop {
                    if let InteractionEvent::Request(request) =
                        events.recv().await.expect("approval frontend closed")
                    {
                        break request;
                    }
                };
                let InteractionKind::Permission {
                    tool_name, input, ..
                } = request.kind()
                else {
                    panic!("expected permission request");
                };
                let decision = match tool_name.as_str() {
                    "workflow_directory" => {
                        assert_eq!(input["action"], "write");
                        if input["path"] == json!(frontend) {
                            PermissionDecision::AllowOnce
                        } else {
                            assert_eq!(input["path"], json!(blocked));
                            PermissionDecision::Deny
                        }
                    }
                    "bash" => PermissionDecision::AllowOnce,
                    other => panic!("unexpected approval for {other}"),
                };
                request
                    .respond(InteractionResponse::Permission(decision))
                    .unwrap();
            }
        };
        let (result, ()) = timeout(Duration::from_secs(10), async { tokio::join!(run, decide) })
            .await
            .unwrap();
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("frontend finished"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("user denied permission"),
            "{}",
            result.content
        );
        assert_eq!(
            fs::read_to_string(frontend.join("index.html")).unwrap(),
            "frontend"
        );
        assert!(!host.root.join("index.html").exists());
        assert!(
            frontend.join("shell-result.txt").is_file(),
            "{:?}",
            transport.requests()
        );
        assert!(!host.root.join("shell-result.txt").exists());
        assert!(!frontend.join(".git").exists());
        assert_eq!(fs::read_dir(&blocked).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn workflow_worktree_delivers_a_diff_from_the_selected_repository() {
        use std::{fs, process::Command};

        let build = std::env::current_exe().unwrap();
        let target = build.parent().unwrap().parent().unwrap();
        if dunce::canonicalize(target)
            .unwrap()
            .starts_with(dunce::canonicalize(std::env::temp_dir()).unwrap())
        {
            return;
        }
        let fixture = tempfile::tempdir_in(target).unwrap();
        let frontend = fixture.path().join("frontend");
        let src = frontend.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("index.html"), "original").unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&frontend)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet"]);
        git(&["add", "src/index.html"]);
        git(&[
            "-c",
            "user.name=Workflow Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "initial frontend",
        ]);

        let mut host = TestHost::new();
        host.subagent_config.agent_user_dir = fixture.path().join("data/agents");
        host.subagent_config.api_key = "test-key".to_owned();
        host.subagent_config.request_options.http_transport = Some(MockTransport::with_responses(
            vec![
                workflow_child_response(
                    &[
                        json!({"type": "tool_use", "id": "write_frontend", "name": "write", "input": {"path": "index.html", "content": "workflow change"}}),
                    ],
                    "tool_use",
                ),
                workflow_child_response(
                    &[json!({"type": "text", "text": "isolated frontend finished"})],
                    "end_turn",
                ),
            ],
        ));
        let result = run_workflow(
            &mut host,
            &mut TestSession::default(),
            json!({"script": format!("return await agent({{agent: 'worker', cwd: {}, isolation: 'worktree', task: 'Edit the frontend'}});", json!(src))}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("isolated frontend finished"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("src/index.html"),
            "{}",
            result.content
        );
        assert_eq!(
            fs::read_to_string(src.join("index.html")).unwrap(),
            "original"
        );
        assert!(!host.root.join("index.html").exists());
    }

    #[tokio::test]
    async fn workflow_worktree_step_attaches_schema_metadata_and_chains_into_direct_review() {
        use std::{fs, process::Command};

        let build = std::env::current_exe().unwrap();
        let target = build.parent().unwrap().parent().unwrap();
        if dunce::canonicalize(target)
            .unwrap()
            .starts_with(dunce::canonicalize(std::env::temp_dir()).unwrap())
        {
            return;
        }
        let fixture = tempfile::tempdir_in(target).unwrap();
        let repo = fixture.path().join("repo");
        let src = repo.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("app.txt"), "original\n").unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet"]);
        git(&["add", "src/app.txt"]);
        git(&[
            "-c",
            "user.name=Workflow Default Worktree",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "initial app",
        ]);

        let mut host = TestHost::new();
        host.subagent_config.agent_user_dir = fixture.path().join("data/agents");
        host.subagent_config.api_key = "test-key".to_owned();
        host.subagent_config.request_options.http_transport =
            Some(MockTransport::with_handler(|request| {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                let messages = body["messages"].as_array().unwrap();
                let first_prompt = messages[0]["content"].to_string();
                if first_prompt.contains("Inspect app") {
                    if messages.len() == 1 {
                        workflow_child_response(
                            &[json!({
                                "type": "tool_use",
                                "id": "read_app_explore",
                                "name": "read",
                                "input": {"path": "src/app.txt"}
                            })],
                            "tool_use",
                        )
                    } else {
                        assert!(messages.last().unwrap().to_string().contains("original"));
                        workflow_child_response(
                            &[json!({"type": "text", "text": "found original"})],
                            "end_turn",
                        )
                    }
                } else if first_prompt.contains("Update app") {
                    if messages.len() == 1 {
                        workflow_child_response(
                            &[json!({
                                "type": "tool_use",
                                "id": "write_app_worker",
                                "name": "write",
                                "input": {"path": "src/app.txt", "content": "isolated update\n"}
                            })],
                            "tool_use",
                        )
                    } else {
                        workflow_child_response(
                            &[json!({"type": "text", "text": r#"{"summary":"updated app"}"#})],
                            "end_turn",
                        )
                    }
                } else if first_prompt.contains("Review worktree") {
                    if messages.len() == 1 {
                        workflow_child_response(
                            &[json!({
                                "type": "tool_use",
                                "id": "read_app_review",
                                "name": "read",
                                "input": {"path": "src/app.txt"}
                            })],
                            "tool_use",
                        )
                    } else {
                        let last = messages.last().unwrap().to_string();
                        assert!(
                            last.contains("isolated update"),
                            "reviewer must see the worker's worktree edit: {last}"
                        );
                        workflow_child_response(
                            &[json!({"type": "text", "text": "review saw isolated update"})],
                            "end_turn",
                        )
                    }
                } else {
                    panic!("unexpected workflow prompt: {first_prompt}");
                }
            }));

        let script = r#"
            phase("explore");
            const explored = await agent({ agent: "explorer", cwd: args.repo, isolation: "direct", task: "Inspect app" });
            phase("implement");
            const edit = await agent({
                agent: "worker",
                cwd: args.repo,
                isolation: "worktree",
                owns: ["src/app.txt"],
                task: "Update app after: " + explored,
                schema: { type: "object", properties: { summary: { type: "string" } }, required: ["summary"] }
            });
            if (!edit._worktree || !edit._worktree.branch || !edit._worktree.path) {
                throw new Error("missing _worktree delivery metadata: " + JSON.stringify(edit));
            }
            phase("review");
            const review = await agent({
                agent: "reviewer",
                cwd: edit._worktree.path,
                isolation: "direct",
                task: "Review worktree on " + edit._worktree.branch
            });
            return { summary: edit.summary, worktree: edit._worktree, review };
        "#;

        let result = run_workflow(
            &mut host,
            &mut TestSession::default(),
            json!({"args": {"repo": repo}, "script": script}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("updated app"), "{}", result.content);
        assert!(
            result.content.contains("vanora/subagent/"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("review saw isolated update"),
            "{}",
            result.content
        );
        // The steps passed the changes among themselves. The parent has to
        // hear that they are still not in its files.
        let (_, open) = result
            .content
            .split_once("not integrated:")
            .expect("the workflow lists its changes");
        assert!(open.contains("src/app.txt"), "{}", result.content);
        assert_eq!(
            fs::read_to_string(src.join("app.txt")).unwrap(),
            "original\n",
            "default workflow worker must not mutate the parent Git checkout"
        );
        assert_eq!(
            subagent_checkouts(&fixture.path().join("data")),
            0,
            "no step of the completed workflow needs the worker's checkout"
        );
    }

    /// The subagent checkouts on disk for the data directory `data`.
    fn subagent_checkouts(data: &std::path::Path) -> usize {
        std::fs::read_dir(data.join("subagent-worktrees"))
            .unwrap()
            .flat_map(|repository| std::fs::read_dir(repository.unwrap().path()).unwrap())
            .filter(|container| container.as_ref().unwrap().path().join("worktree").exists())
            .count()
    }

    #[tokio::test]
    async fn workflow_worker_explicit_direct_edits_git_repo_in_place() {
        use std::{fs, process::Command};

        let fixture = tempdir().unwrap();
        let repo = fixture.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("app.txt"), "original\n").unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet"]);
        git(&["add", "app.txt"]);
        git(&[
            "-c",
            "user.name=Workflow Direct",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "initial app",
        ]);

        let mut host = TestHost::new();
        host.subagent_config.api_key = "test-key".to_owned();
        host.subagent_config.request_options.http_transport =
            Some(MockTransport::with_responses(vec![
                workflow_child_response(
                    &[json!({
                        "type": "tool_use",
                        "id": "write_direct",
                        "name": "write",
                        "input": {"path": "app.txt", "content": "direct edit\n"}
                    })],
                    "tool_use",
                ),
                workflow_child_response(
                    &[json!({"type": "text", "text": "direct finished"})],
                    "end_turn",
                ),
            ]));

        let result = run_workflow(
            &mut host,
            &mut TestSession::default(),
            json!({
                "args": {"repo": repo},
                "script": "return await agent({ agent: 'worker', cwd: args.repo, isolation: 'direct', task: 'Edit in place' });"
            }),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("direct finished"),
            "{}",
            result.content
        );
        assert_eq!(
            fs::read_to_string(repo.join("app.txt")).unwrap(),
            "direct edit\n",
            "explicit isolation: 'direct' must edit the target checkout in place"
        );
    }

    #[tokio::test]
    async fn workflow_helpers_compose_scripts() {
        set_workflow_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let result = run_workflow(
            &mut host,
            &mut session,
            json!({"script": r#"
                phase("scan");
                const doubled = await pipeline([1, 2, 3], async (value) => value * 2);
                const values = await parallel([Promise.resolve("a"), Promise.resolve("b")]);
                return { doubled, values };
            "#}),
            None,
            PermissionMode::Allow,
            &cancellation,
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("## phase: scan"),
            "{}",
            result.content
        );
        assert!(result.content.contains("[2,4,6]"), "{}", result.content);
        assert!(
            result.content.contains("[\"a\",\"b\"]"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn workflow_parallel_rejects_task_objects() {
        let result = run_workflow(
            &mut TestHost::new(),
            &mut TestSession::default(),
            json!({
                "script": "return await parallel([{agent: 'explorer', task: 'inspect'}]);"
            }),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("parallel item 1 must be a Promise"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn workflow_passes_parallel_agent_outputs_to_a_later_agent() {
        use crate::runtime::tools::subagent_sync_tests::text_response;

        let mut host = TestHost::new();
        host.subagent_config.api_key = "fixture-key".to_owned();
        std::fs::create_dir_all(&host.subagent_config.agent_user_dir).unwrap();
        std::fs::write(
            host.subagent_config.agent_user_dir.join("explorer.toml"),
            "name = \"explorer\"\ndescription = \"Workflow fixture\"\ntools = [\"read\"]\nisolation = \"none\"\ndeveloper_instructions = \"Answer.\"\n",
        )
        .unwrap();
        let transport = MockTransport::with_responses(vec![
            MockResponse::new(
                200,
                text_response(r#"["inspect boundaries", "inspect session identity"]"#),
            ),
            MockResponse::new(200, text_response("first child finished")),
            MockResponse::new(200, text_response("second child finished")),
            MockResponse::new(200, text_response("review child finished")),
        ]);
        host.subagent_config.request_options.http_transport = Some(transport.clone());
        let mut session = TestSession {
            subagents: Some(crate::runtime::BackgroundSubagentManager::new()),
            ..Default::default()
        };
        let result = run_workflow(
            &mut host,
            &mut session,
            json!({"script": r#"
                const tasks = await agent({
                    agent: 'planner',
                    isolation: 'direct',
                    task: 'Describe independent checks for session isolation, one string per check.',
                    schema: {type: 'array', items: {type: 'string'}, minItems: 1, maxItems: 2}
                });
                phase("parallel validation");
                const lanes = await parallel(tasks.map(task => agent({agent: 'explorer', isolation: 'direct', task})));
                phase("cross-check");
                return await agent({agent: 'general', task: 'Cross-check: ' + JSON.stringify(lanes), isolation: 'direct'});
            "#}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("## phase: cross-check"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("review child finished"),
            "{}",
            result.content
        );
        let requests = [1, 2].map(|index| transport.request_body(index)["messages"].to_string());
        for task in ["inspect boundaries", "inspect session identity"] {
            assert!(requests.iter().any(|request| request.contains(task)));
        }
        let review_request = transport.request_body(3).to_string();
        assert!(review_request.contains("first child finished"));
        assert!(review_request.contains("second child finished"));
        let runs = session.subagents.as_ref().unwrap().runs();
        assert_eq!(runs.len(), 4);
        assert!(
            runs.iter()
                .any(|run| run.steps.iter().any(|step| step.agent == "general"))
        );
        assert!(
            runs.iter()
                .all(|run| run.status == crate::runtime::BackgroundSubagentStatus::Completed)
        );
    }

    #[tokio::test]
    async fn start_finishes_within_the_yield_window() {
        set_workflow_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let result = run_workflow(
            &mut host,
            &mut session,
            json!({"script": "return 7;", "yield_time_ms": 5000}),
            None,
            PermissionMode::Allow,
            &cancellation,
        )
        .await;
        assert!(
            result.content.starts_with("Script completed"),
            "{}",
            result.content
        );
        assert!(!result.content.contains("Script running"));
    }

    #[tokio::test]
    async fn workflow_cancelled_by_parent_token_replays_completed_steps_and_resumes_interrupted_worktree()
     {
        use std::{
            fs,
            process::Command,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        };
        use tokio::sync::Notify;

        let build = std::env::current_exe().unwrap();
        let target = build.parent().unwrap().parent().unwrap();
        if dunce::canonicalize(target)
            .unwrap()
            .starts_with(dunce::canonicalize(std::env::temp_dir()).unwrap())
        {
            return;
        }
        let fixture = tempfile::tempdir_in(target).unwrap();
        let repo = fixture.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("seed.txt"), "seed\n").unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet"]);
        git(&["add", "seed.txt"]);
        git(&[
            "-c",
            "user.name=Workflow Resume",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "initial seed",
        ]);

        let worker_turn2 = Arc::new(Notify::new());
        let worker_turn2_notify = Arc::clone(&worker_turn2);
        let mut host = TestHost::new();
        host.subagent_config.agent_user_dir = fixture.path().join("data/agents");
        host.subagent_config.api_key = "test-key".to_owned();
        host.subagent_config.request_options.http_transport =
            Some(MockTransport::with_handler(move |request| {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                let messages = body["messages"].as_array().unwrap();
                let first_prompt = messages[0]["content"].to_string();
                if first_prompt.contains("Scan repo") {
                    workflow_child_response(
                        &[json!({"type": "text", "text": "scan-done"})],
                        "end_turn",
                    )
                } else if first_prompt.contains("Write notes.txt") {
                    if messages.len() == 1 {
                        workflow_child_response(
                            &[json!({
                                "type": "tool_use",
                                "id": "write_notes",
                                "name": "write",
                                "input": {"path": "notes.txt", "content": "notes\n"}
                            })],
                            "tool_use",
                        )
                    } else {
                        workflow_child_response(
                            &[json!({"type": "text", "text": "notes-done"})],
                            "end_turn",
                        )
                    }
                } else if first_prompt.contains("Edit draft.txt") {
                    if messages.len() == 1 {
                        workflow_child_response(
                            &[json!({
                                "type": "tool_use",
                                "id": "write_draft_1",
                                "name": "write",
                                "input": {"path": "draft.txt", "content": "pass-1-draft\n"}
                            })],
                            "tool_use",
                        )
                    } else {
                        worker_turn2_notify.notify_one();
                        MockResponse::stalled(200)
                    }
                } else {
                    panic!("unexpected pass-1 workflow prompt: {first_prompt}");
                }
            }));

        let mut session = TestSession {
            subagents: Some(BackgroundSubagentManager::with_persistence(
                fixture.path().join("tasks.json"),
            )),
            ..TestSession::default()
        };
        let mut updates = session.subagents.as_ref().unwrap().subscribe();
        let script = r#"
            phase("Stage 1");
            const [scan, edit] = await parallel([
                agent({ agent: "explorer", cwd: args.repo, isolation: "direct", task: "Scan repo" }),
                agent({ agent: "worker", cwd: args.repo, isolation: "worktree", task: "Edit draft.txt" }),
                agent({ agent: "worker", cwd: args.repo, isolation: "worktree", task: "Write notes.txt" }),
            ]);
            phase("Stage 2");
            const summary = await agent({
                agent: "explorer",
                cwd: args.repo,
                isolation: "direct",
                task: "Combine: " + scan + " | " + edit,
            });
            return { scan, edit, summary };
        "#;

        let parent_cancellation = CancellationToken::new();
        let started = run_workflow(
            &mut host,
            &mut session,
            json!({
                "yield_time_ms": 0,
                "args": {"repo": repo},
                "script": script
            }),
            None,
            PermissionMode::Allow,
            &parent_cancellation,
        )
        .await;
        let run_id = started.details.as_ref().unwrap()["run_id"]
            .as_str()
            .expect("workflow run_id")
            .to_owned();

        // Creating and delivering worktrees runs many Git processes, which take
        // long on a busy machine. The limits only end a run that hangs.
        let hang = Duration::from_secs(60);
        timeout(hang, async {
            worker_turn2.notified().await;
            loop {
                {
                    let runs = updates.borrow_and_update();
                    let finished = ["Scan repo", "Write notes.txt"].iter().all(|task| {
                        runs.iter().any(|run| {
                            run.status.as_str() == "completed"
                                && run.steps.iter().any(|step| step.prompt.contains(task))
                        })
                    });
                    let worker_waiting = runs.iter().any(|run| {
                        run.status.as_str() == "running"
                            && run.steps.iter().any(|step| {
                                step.prompt.contains("Edit draft.txt") && step.turns >= 2
                            })
                    });
                    if finished && worker_waiting {
                        break;
                    }
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .expect("stage 1 should reach partial completion before Esc");
        sleep(Duration::from_millis(50)).await;

        parent_cancellation.cancel();
        let cancelled = timeout(hang, async {
            loop {
                let waited = run_workflow_result(&mut session, &run_id, 200).await;
                if !matches!(
                    waited.details.as_ref().unwrap()["status"].as_str(),
                    Some("queued" | "running" | "cancelling")
                ) {
                    break waited;
                }
            }
        })
        .await
        .expect("workflow settles after parent cancellation");
        assert_eq!(cancelled.details.as_ref().unwrap()["status"], "cancelled");
        assert!(
            cancelled.content.contains("action \"resume\"") && cancelled.content.contains(&run_id),
            "cancelled workflow should include resume hint: {}",
            cancelled.content
        );
        assert!(!repo.join("draft.txt").exists());
        assert_eq!(
            subagent_checkouts(&fixture.path().join("data")),
            2,
            "a resume needs the interrupted checkout, and later steps the finished one"
        );

        let worker_resume_calls = Arc::new(AtomicUsize::new(0));
        let worker_calls_clone = Arc::clone(&worker_resume_calls);
        host.subagent_config.request_options.http_transport =
            Some(MockTransport::with_handler(move |request| {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                let messages = body["messages"].as_array().unwrap();
                let first_prompt = messages[0]["content"].to_string();
                assert!(
                    !first_prompt.contains("Scan repo")
                        && !first_prompt.contains("Write notes.txt"),
                    "completed step must be replayed without invoking provider: {first_prompt}"
                );
                if first_prompt.contains("Edit draft.txt") {
                    let call = worker_calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == 1 {
                        assert!(
                            messages.len() >= 3
                                && Value::Array(messages.clone())
                                    .to_string()
                                    .contains("write_draft_1"),
                            "resumed workflow child must keep pass-1 conversation: {messages:?}"
                        );
                        workflow_child_response(
                            &[json!({
                                "type": "tool_use",
                                "id": "read_draft_resumed",
                                "name": "read",
                                "input": {"path": "draft.txt"}
                            })],
                            "tool_use",
                        )
                    } else {
                        let last = messages.last().unwrap().to_string();
                        assert!(
                            last.contains("pass-1-draft"),
                            "reopened workflow worktree must retain draft.txt: {last}"
                        );
                        workflow_child_response(
                            &[json!({"type": "text", "text": "edit-done"})],
                            "end_turn",
                        )
                    }
                } else if first_prompt.contains("Combine:") {
                    assert!(
                        first_prompt.contains("scan-done") && first_prompt.contains("edit-done"),
                        "stage 2 must receive both replayed and resumed outputs: {first_prompt}"
                    );
                    workflow_child_response(
                        &[json!({"type": "text", "text": "all-combined"})],
                        "end_turn",
                    )
                } else {
                    panic!("unexpected pass-2 workflow prompt: {first_prompt}");
                }
            }));

        let mut resumed = run_workflow_resume(
            &mut host,
            &mut session,
            json!({"run_id": run_id, "yield_time_ms": 5000}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        if matches!(
            resumed.details.as_ref().and_then(|d| d["status"].as_str()),
            Some("queued" | "running")
        ) {
            resumed = timeout(hang, async {
                loop {
                    let waited = run_workflow_result(&mut session, &run_id, 200).await;
                    if !matches!(
                        waited.details.as_ref().unwrap()["status"].as_str(),
                        Some("queued" | "running")
                    ) {
                        break waited;
                    }
                }
            })
            .await
            .expect("resumed workflow finishes");
        }

        assert!(!resumed.is_error, "{}", resumed.content);
        let details = resumed.details.as_ref().unwrap();
        assert_eq!(details["run_id"], json!(run_id));
        assert_eq!(details["status"], "completed");
        assert!(resumed.content.contains("scan-done"), "{}", resumed.content);
        assert!(resumed.content.contains("edit-done"), "{}", resumed.content);
        assert!(
            resumed.content.contains("all-combined"),
            "{}",
            resumed.content
        );
        assert!(
            worker_resume_calls.load(Ordering::SeqCst) >= 2,
            "worker should have resumed and verified its retained worktree"
        );
        assert!(!repo.join("draft.txt").exists());
        assert_eq!(
            subagent_checkouts(&fixture.path().join("data")),
            0,
            "the completed run removes the checkouts of resumed and replayed steps"
        );
    }

    #[tokio::test]
    async fn interrupted_workflow_restored_after_reopen_resumes_from_saved_agent_steps() {
        use std::{
            fs,
            path::Path,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        };
        use tokio::sync::Notify;

        fn copy_dir_recursive(source: &Path, destination: &Path) {
            fs::create_dir_all(destination).unwrap();
            for entry in fs::read_dir(source).unwrap() {
                let entry = entry.unwrap();
                let from = entry.path();
                let to = destination.join(entry.file_name());
                if from.is_dir() {
                    copy_dir_recursive(&from, &to);
                } else {
                    fs::copy(&from, &to).unwrap();
                }
            }
        }

        let live_records = tempdir().unwrap();
        let reopened_records = tempdir().unwrap();
        let session = crate::runtime::SessionId::new();
        let live_storage = crate::runtime::storage::state::WorkflowStorage {
            database: crate::runtime::storage::state::path(live_records.path()),
            session,
        };
        let reopened_storage = crate::runtime::storage::state::WorkflowStorage {
            database: crate::runtime::storage::state::path(reopened_records.path()),
            session,
        };
        let live_subagents_dir = tempdir().unwrap();
        let reopened_subagents_dir = tempdir().unwrap();

        let messages = vec![crate::runtime::model::Message::Assistant {
            text: String::new(),
            tool_calls: vec![crate::runtime::model::ToolCall {
                id: "test-workflow".to_owned(),
                name: "workflow".to_owned(),
                input: json!({"script": "two-step workflow"}),
                arguments_error: None,
            }],
            usage: None,
            stop_reason: Some("toolUse".to_owned()),
            response_id: None,
            replay: None,
        }];

        let step2_started = Arc::new(Notify::new());
        let step2_notify = Arc::clone(&step2_started);
        let mut host = TestHost::new();
        host.subagent_config.api_key = "test-key".to_owned();
        host.subagent_config.request_options.http_transport =
            Some(MockTransport::with_handler(move |request| {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                let prompt = body["messages"][0]["content"].to_string();
                if prompt.contains("Step one") {
                    workflow_child_response(
                        &[json!({"type": "text", "text": "first-output"})],
                        "end_turn",
                    )
                } else {
                    assert!(
                        prompt.contains("Step two: first-output"),
                        "step 2 should receive step 1 output: {prompt}"
                    );
                    step2_notify.notify_one();
                    MockResponse::stalled(200)
                }
            }));

        let mut live = TestSession {
            subagents: Some(BackgroundSubagentManager::with_persistence(
                live_subagents_dir.path().join("tasks.json"),
            )),
            ..TestSession::default()
        };
        live.workflows
            .restore_history(Some(live_storage.clone()), &messages);

        let live_cancellation = CancellationToken::new();
        let started = run_workflow(
            &mut host,
            &mut live,
            json!({
                "yield_time_ms": 0,
                "script": r#"
                    const first = await agent({ agent: "explorer", isolation: "direct", task: "Step one" });
                    const second = await agent({ agent: "explorer", isolation: "direct", task: "Step two: " + first });
                    return first + " -> " + second;
                "#
            }),
            None,
            PermissionMode::Allow,
            &live_cancellation,
        )
        .await;
        let run_id = started.details.as_ref().unwrap()["run_id"]
            .as_str()
            .expect("workflow run_id")
            .to_owned();

        let step2_id = timeout(Duration::from_secs(8), async {
            step2_started.notified().await;
            loop {
                let connection =
                    crate::runtime::storage::state::open(&live_storage.database).unwrap();
                let raw: String = connection
                    .query_row(
                        "SELECT record FROM workflow_runs WHERE session_id = ?1 AND run_id = ?2",
                        rusqlite::params![session.to_string(), run_id],
                        |row| row.get(0),
                    )
                    .unwrap();
                let found = serde_json::from_str::<Value>(&raw).ok();
                if let Some(record) = found
                    && record["outcome"].is_null()
                    && let Some(steps) = record["agent_steps"].as_array()
                    && steps.len() == 2
                    && steps[0]["completedOutput"]
                        .as_str()
                        .is_some_and(|output| output.contains("first-output"))
                    && let Some(task_id) = steps[1]["taskId"].as_str()
                {
                    break task_id.to_owned();
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("workflow record should persist live step 1 output and step 2 taskId");

        copy_dir_recursive(live_records.path(), reopened_records.path());
        copy_dir_recursive(live_subagents_dir.path(), reopened_subagents_dir.path());
        live_cancellation.cancel();
        // Wait for the original child to stop before reopening the crash snapshot.
        // A second manager in this process must not restore a still-live task.
        let cancelled = timeout(Duration::from_secs(8), async {
            loop {
                let waited = run_workflow_result(&mut live, &run_id, 200).await;
                if !matches!(
                    waited.details.as_ref().unwrap()["status"].as_str(),
                    Some("queued" | "running" | "cancelling")
                ) {
                    break waited;
                }
            }
        })
        .await
        .expect("original workflow settles before reopening its snapshot");
        assert_eq!(cancelled.details.as_ref().unwrap()["status"], "cancelled");
        drop(live);

        let mut reopened = TestSession {
            subagents: Some(BackgroundSubagentManager::with_persistence(
                reopened_subagents_dir.path().join("tasks.json"),
            )),
            ..TestSession::default()
        };
        let restored_child = reopened.subagents.as_ref().unwrap().snapshot(&step2_id);
        assert_eq!(restored_child.unwrap().status.as_str(), "interrupted");
        reopened
            .workflows
            .restore_history(Some(reopened_storage.clone()), &messages);

        let st = super::status(&reopened.workflows, &json!({"run_id": run_id}));
        assert!(st.is_error, "{}", st.content);
        assert_eq!(st.details.as_ref().unwrap()["status"], "interrupted");
        assert!(st.content.contains("action \"resume\""), "{}", st.content);

        let resumed_calls = Arc::new(AtomicUsize::new(0));
        let calls_counter = Arc::clone(&resumed_calls);
        host.subagent_config.request_options.http_transport =
            Some(MockTransport::with_handler(move |request| {
                calls_counter.fetch_add(1, Ordering::SeqCst);
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                let prompt = body["messages"].to_string();
                assert!(
                    !prompt.contains("Step one"),
                    "completed step 1 must be replayed from saved workflow record: {prompt}"
                );
                assert!(
                    prompt.contains("Step two: first-output"),
                    "step 2 should resume with step 1 output: {prompt}"
                );
                workflow_child_response(
                    &[json!({"type": "text", "text": "second-output"})],
                    "end_turn",
                )
            }));

        let mut resumed = run_workflow_resume(
            &mut host,
            &mut reopened,
            json!({"run_id": run_id, "yield_time_ms": 5000}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        if matches!(
            resumed.details.as_ref().and_then(|d| d["status"].as_str()),
            Some("queued" | "running")
        ) {
            resumed = timeout(Duration::from_secs(8), async {
                loop {
                    let waited = run_workflow_result(&mut reopened, &run_id, 200).await;
                    if !matches!(
                        waited.details.as_ref().unwrap()["status"].as_str(),
                        Some("queued" | "running")
                    ) {
                        break waited;
                    }
                }
            })
            .await
            .expect("reopened resumed workflow finishes");
        }

        assert!(!resumed.is_error, "{}", resumed.content);
        assert_eq!(resumed.details.as_ref().unwrap()["run_id"], json!(run_id));
        assert_eq!(resumed.details.as_ref().unwrap()["status"], "completed");
        assert!(
            resumed.content.contains("first-output -> second-output"),
            "{}",
            resumed.content
        );
        assert_eq!(
            resumed_calls.load(Ordering::SeqCst),
            1,
            "only step 2 should invoke the provider after reopen"
        );

        let mut verify_reopen = TestSession::default();
        verify_reopen
            .workflows
            .restore_history(Some(reopened_storage.clone()), &messages);
        let persisted = super::status(&verify_reopen.workflows, &json!({"run_id": run_id}));
        assert!(!persisted.is_error, "{}", persisted.content);
        assert_eq!(persisted.details.as_ref().unwrap()["status"], "completed");
    }

    #[tokio::test]
    async fn approval_lifetime_revocation_fails_workflow_without_cancelling_parent_turn() {
        let mut host = TestHost::new();
        host.subagent_config.api_key = "test-key".to_owned();
        let request_started = Arc::new(tokio::sync::Notify::new());
        let started_notify = Arc::clone(&request_started);
        host.subagent_config.request_options.http_transport =
            Some(MockTransport::with_handler(move |_request| {
                started_notify.notify_one();
                MockResponse::stalled(200)
            }));
        let mut session = TestSession {
            subagents: Some(BackgroundSubagentManager::new()),
            ..TestSession::default()
        };
        let mut permissions = crate::runtime::permissions::SessionPermissions::new(
            crate::runtime::legacy_permission_preset(PermissionMode::Allow),
            crate::runtime::permissions::PermissionRules::empty(),
            false,
        );
        let approval_lifetime = permissions.approval_lifetime.clone();
        let turn_cancellation = CancellationToken::new();

        let revoker = tokio::spawn(async move {
            request_started.notified().await;
            approval_lifetime.cancel();
        });

        let mut emit_event = |_event: AgentEvent| Ok(());
        let result = super::start(
            &mut session.workflows,
            "test-workflow-revoke",
            &json!({
                "script": "return await agent({ agent: 'reviewer', isolation: 'direct', task: 'Wait for revocation' });"
            }),
            &host.root,
            &host.workspace,
            &host.command_executor,
            &mut permissions,
            None,
            session.queue.as_ref(),
            &mut session.allowed,
            &mut host.mcp,
            &mut emit_event,
            &host.subagent_config,
            session.subagents.as_ref(),
            &turn_cancellation,
            None,
            None,
            None,
            &session.hooks,
        )
        .await;
        revoker.await.unwrap();

        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("permission settings changed"),
            "{}",
            result.content
        );
        assert_eq!(
            result.details.as_ref().unwrap()["status"],
            "failed",
            "revocation should fail the workflow rather than marking the turn cancelled"
        );
        assert!(
            !turn_cancellation.is_cancelled(),
            "workflow permission revocation must not cancel the caller's turn token"
        );
    }
}
