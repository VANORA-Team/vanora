//! Fixed built-in JavaScript tool orchestration.
//!
//! The QuickJS context is created without a module loader or host libraries.
//! Scripts can reach Rust only through tool calls sent back to `tools::execute`,
//! so every nested call uses the normal permission and cancellation path.

mod declarations;
mod js;
mod output;
mod runtime;
mod workflow_history;

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tools::ToolResult;

pub use self::runtime::{WorkflowCellSnapshot, WorkflowCells};
pub(crate) use self::{
    declarations::{apply_model_tool_descriptions, create_description, search_tool_specs},
    runtime::{
        CellRegistry, ScriptKind, execute, execute_resume, execute_terminate, execute_wait,
        normalize_script_workers, set_codemode_worker_limit, set_workflow_worker_limit,
        workflow_cells, workflow_status,
    },
};

const MAX_STORE_VALUE_CHARS: usize = 256 * 1024;
const MAX_STORE_TOTAL_CHARS: usize = 1024 * 1024;

pub(crate) type CodeModeStore = BTreeMap<String, Value>;

/// Branch-local changes written by one successful CodeMode script.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoreWrites {
    #[serde(default)]
    pub set: CodeModeStore,
    #[serde(default, rename = "delete")]
    pub deleted: Vec<String>,
}

impl StoreWrites {
    pub(crate) fn is_empty(&self) -> bool {
        self.set.is_empty() && self.deleted.is_empty()
    }
}

pub(crate) fn apply_store_writes(store: &mut CodeModeStore, writes: &StoreWrites) {
    for key in &writes.deleted {
        store.remove(key);
    }
    store.extend(writes.set.clone());
}

fn validate_store(store: &CodeModeStore) -> Result<()> {
    let mut total = 0usize;
    for (key, value) in store {
        let serialized = serde_json::to_string(value)?;
        let value_chars = serialized.encode_utf16().count();
        if value_chars > MAX_STORE_VALUE_CHARS {
            bail!(
                "store({key:?}) value has {value_chars} characters of JSON, more than the limit of {MAX_STORE_VALUE_CHARS}"
            );
        }
        total = total
            .saturating_add(key.encode_utf16().count())
            .saturating_add(value_chars);
    }
    if total > MAX_STORE_TOTAL_CHARS {
        bail!(
            "store is full: stored values would exceed {MAX_STORE_TOTAL_CHARS} characters of JSON"
        );
    }
    Ok(())
}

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

    use crate::{
        AgentEvent, CancellationToken, GoalState, PermissionMode, ProviderRequestOptions,
        SubagentConfig, TodoState,
        classifier::test_support::{MockResponse, MockTransport},
        interaction::{InteractionClient, InteractionEvent, InteractionResponse},
        mcp::McpClientManager,
        subagent_runtime::BackgroundSubagentManager,
        tool_command::{LocalToolCommandExecutor, ToolCommandExecutor},
        tool_fs::ToolWorkspace,
        tools::ToolResult,
    };

    use super::*;
    use super::{declarations::tool_output_schema, runtime::parse_script_workers};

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
                subagent_models: Default::default(),
                fork_messages: Default::default(),
                request_options: ProviderRequestOptions::default(),
                provider_overrides: HashMap::new(),
                codemode_mode: crate::CodeModeMode::On,
                codemode_inline_budget: None,
                tool_execution_mode: crate::ToolExecutionMode::Sequential,
                system_prompt: String::new(),
                origin: None,
                team: Default::default(),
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
        queue: Option<crate::AgentQueueHandle>,
        subagents: Option<BackgroundSubagentManager>,
        cells: super::CellRegistry,
        goal: GoalState,
        todos: TodoState,
        allowed: HashSet<String>,
        store: CodeModeStore,
        disable_web_search: bool,
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_codemode(
        host: &mut TestHost,
        session: &mut TestSession,
        input: Value,
        interaction: Option<&InteractionClient>,
        permission_mode: PermissionMode,
        cancellation: &CancellationToken,
    ) -> ToolResult {
        let mut permissions = crate::permissions::SessionPermissions::new(
            crate::legacy_permission_preset(permission_mode),
            crate::permissions::PermissionRules::empty(),
            false,
        );
        if session.disable_web_search {
            permissions.web_search.set_enabled(false);
        }
        let mut persist_goal = |_goal: &GoalState| Ok(());
        let mut persist_todos = |_todos: &TodoState| Ok(());
        let mut persist_plan = |_plan: &crate::permissions::PlanState| Ok(());
        let mut emit_event = |_event: AgentEvent| Ok(());
        let mut persist_store = |_writes: &StoreWrites| Ok(());
        let kind = if input.get("workflow").and_then(Value::as_bool) == Some(true) {
            super::ScriptKind::Workflow
        } else {
            super::ScriptKind::CodeMode
        };
        crate::codemode::execute(
            &mut session.cells,
            kind,
            "test-codemode",
            &input,
            &host.root,
            &host.workspace,
            &host.command_executor,
            &mut permissions,
            interaction,
            session.queue.as_ref(),
            &mut session.allowed,
            &mut host.mcp,
            &mut session.goal,
            &mut session.todos,
            &mut persist_goal,
            &mut persist_todos,
            &mut persist_plan,
            &mut emit_event,
            &mut session.store,
            &mut persist_store,
            &host.subagent_config,
            session.subagents.as_ref(),
            cancellation,
            None,
            None,
            None,
        )
        .await
    }

    async fn run_script_wait(
        kind: super::ScriptKind,
        session: &mut TestSession,
        id: &str,
        yield_ms: u64,
        interaction: Option<&InteractionClient>,
        permission_mode: PermissionMode,
    ) -> ToolResult {
        let mut persist_goal = |_goal: &GoalState| Ok(());
        let mut persist_todos = |_todos: &TodoState| Ok(());
        let mut emit_event = |_event: AgentEvent| Ok(());
        let mut persist_store = |_writes: &StoreWrites| Ok(());
        crate::codemode::execute_wait(
            &session.cells,
            kind,
            &json!({(if kind == super::ScriptKind::Workflow { "run_id" } else { "cell_id" }): id, "yield_time_ms": yield_ms}),
            permission_mode,
            interaction,
            &mut session.allowed,
            &mut session.goal,
            &mut session.todos,
            &mut persist_goal,
            &mut persist_todos,
            &mut emit_event,
            &mut session.store,
            &mut persist_store,
        )
        .await
    }

    async fn run_script_terminate(
        kind: super::ScriptKind,
        session: &mut TestSession,
        id: &str,
        interaction: Option<&InteractionClient>,
        permission_mode: PermissionMode,
    ) -> ToolResult {
        let mut persist_goal = |_goal: &GoalState| Ok(());
        let mut persist_todos = |_todos: &TodoState| Ok(());
        let mut emit_event = |_event: AgentEvent| Ok(());
        let mut persist_store = |_writes: &StoreWrites| Ok(());
        crate::codemode::execute_terminate(
            &mut session.cells,
            kind,
            &json!({(if kind == super::ScriptKind::Workflow { "run_id" } else { "cell_id" }): id}),
            permission_mode,
            interaction,
            &mut session.allowed,
            &mut session.goal,
            &mut session.todos,
            &mut persist_goal,
            &mut persist_todos,
            &mut emit_event,
            &mut session.store,
            &mut persist_store,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_workflow_resume(
        host: &mut TestHost,
        session: &mut TestSession,
        input: Value,
        interaction: Option<&InteractionClient>,
        permission_mode: PermissionMode,
        cancellation: &CancellationToken,
    ) -> ToolResult {
        let mut permissions = crate::permissions::SessionPermissions::new(
            crate::legacy_permission_preset(permission_mode),
            crate::permissions::PermissionRules::empty(),
            false,
        );
        if session.disable_web_search {
            permissions.web_search.set_enabled(false);
        }
        let mut persist_goal = |_goal: &GoalState| Ok(());
        let mut persist_todos = |_todos: &TodoState| Ok(());
        let mut persist_plan = |_plan: &crate::permissions::PlanState| Ok(());
        let mut emit_event = |_event: AgentEvent| Ok(());
        let mut persist_store = |_writes: &StoreWrites| Ok(());
        crate::codemode::execute_resume(
            &mut session.cells,
            "test-codemode-resume",
            &input,
            &host.root,
            &host.workspace,
            &host.command_executor,
            &mut permissions,
            interaction,
            session.queue.as_ref(),
            &mut session.allowed,
            &mut host.mcp,
            &mut session.goal,
            &mut session.todos,
            &mut persist_goal,
            &mut persist_todos,
            &mut persist_plan,
            &mut emit_event,
            &mut session.store,
            &mut persist_store,
            &host.subagent_config,
            session.subagents.as_ref(),
            cancellation,
            None,
            None,
            None,
        )
        .await
    }

    fn result_cell_id(result: &ToolResult) -> String {
        result
            .details
            .as_ref()
            .and_then(|details| details.get("cell_id"))
            .and_then(Value::as_str)
            .expect("running result includes a cell id")
            .to_owned()
    }

    #[test]
    fn description_matches_the_json_input_schema() {
        let description = create_description(&[], None, None);
        assert!(description.contains("JSON object"), "{description}");
        assert!(description.contains("`code` field"), "{description}");
        assert!(!description.contains("raw JavaScript"), "{description}");
        assert!(
            !description.contains("not JSON"),
            "the description must not contradict the registered schema: {description}"
        );

        let codemode = crate::tools::definitions()
            .into_iter()
            .find(|tool| tool.name == "codemode")
            .expect("codemode is registered");
        assert_eq!(
            codemode.input_schema["required"],
            serde_json::json!(["code"])
        );
        assert_eq!(
            codemode.input_schema["properties"]["code"]["type"],
            serde_json::json!("string")
        );
    }

    #[test]
    fn bash_declaration_describes_exited_and_running_results() {
        let schema = tool_output_schema("bash");
        let variants = schema["oneOf"].as_array().expect("bash output is a union");
        assert_eq!(variants.len(), 2);
        assert!(
            variants.iter().any(|variant| {
                variant["required"]
                    .as_array()
                    .is_some_and(|required| required.contains(&json!("exit_code")))
            }),
            "the exited shape needs an exit code: {schema}"
        );
        assert!(
            variants.iter().any(|variant| {
                variant["required"]
                    .as_array()
                    .is_some_and(|required| required.contains(&json!("session_id")))
            }),
            "the running shape needs a session id: {schema}"
        );
        let declaration = crate::codemode_declarations::render_tool_signature(
            "bash",
            &json!({"type": "object", "properties": {}}),
            &schema,
        );
        assert!(declaration.contains("session_id"), "{declaration}");
        assert!(declaration.contains("exit_code"), "{declaration}");
        assert!(declaration.contains(" | "), "{declaration}");
    }

    #[test]
    fn worker_count_parsing_is_bounded() {
        assert_eq!(parse_script_workers("1"), Some(1));
        assert_eq!(parse_script_workers(" 7 "), Some(7));
        assert_eq!(parse_script_workers("16"), Some(16));
        assert_eq!(parse_script_workers("0"), Some(1));
        assert_eq!(parse_script_workers("99"), Some(16));
        assert_eq!(parse_script_workers("nope"), None);
    }

    #[tokio::test]
    async fn bare_codemode_waits_for_completion() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let result = run_codemode(
            &mut host,
            &mut session,
            json!({"code": r#"return "hello";"#}),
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
        assert!(result.content.contains("hello"), "{}", result.content);
        assert!(!result.content.contains("Script running"));
    }

    #[tokio::test]
    async fn codemode_only_keeps_model_lifecycle_controls() {
        let host = TestHost::new();
        let specs = crate::agent::current_model_tool_specs(
            &[],
            &host.mcp,
            None,
            None,
            crate::CodeModeMode::Only,
            None,
            false,
        )
        .unwrap();
        for name in [
            "codemode",
            "codemode_wait",
            "codemode_terminate",
            "workflow",
        ] {
            assert!(specs.iter().any(|tool| tool.name == name), "{name}");
        }
        for name in ["agent", "read", "todo"] {
            assert!(specs.iter().all(|tool| tool.name != name), "{name}");
        }
    }

    #[tokio::test]
    async fn workflow_yield_returns_a_run_id_for_workflow_controls() {
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let started = run_codemode(
            &mut host,
            &mut session,
            json!({"workflow": true, "yield_time_ms": 0, "code": "return 7;"}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        let run_id = started.details.as_ref().unwrap()["run_id"]
            .as_str()
            .unwrap();
        let status = crate::codemode::workflow_status(&session.cells, &json!({"run_id": run_id}));
        assert!(!status.is_error, "{}", status.content);
        let wrong_tool = run_script_wait(
            super::ScriptKind::CodeMode,
            &mut session,
            run_id,
            0,
            None,
            PermissionMode::Allow,
        )
        .await;
        assert!(wrong_tool.content.contains("unknown or expired"));
    }

    #[tokio::test]
    async fn saved_workflow_can_be_collected_after_reopening() -> anyhow::Result<()> {
        use crate::model::{Message, ToolCall};

        let records = tempfile::tempdir()?;
        let messages = [Message::Assistant {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "test-codemode".to_owned(),
                name: "workflow".to_owned(),
                input: json!({"script": "return 'persisted workflow output';"}),
                arguments_error: None,
            }],
            usage: None,
            stop_reason: Some("toolUse".to_owned()),
            response_id: None,
            replay: None,
        }];
        let queue = crate::AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let mut live = TestSession {
            queue: Some(queue.clone()),
            ..Default::default()
        };
        live.cells
            .restore_workflow_history(Some(records.path().to_path_buf()), &messages);
        let started = run_codemode(
            &mut TestHost::new(),
            &mut live,
            json!({
                "workflow": true,
                "title": "Verify release notes",
                "yield_time_ms": 0,
                "code": "return 'persisted workflow output';"
            }),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        let id = started.details.as_ref().unwrap()["run_id"]
            .as_str()
            .expect("run ID");
        let live_snapshots = live.cells.handle().snapshot();
        assert_eq!(
            live_snapshots
                .iter()
                .find(|cell| cell.id == id)
                .and_then(|cell| cell.title.as_deref()),
            Some("Verify release notes")
        );
        assert!(
            live_snapshots
                .iter()
                .find(|cell| cell.id == id)
                .is_some_and(|cell| cell.started_at_ms > 0)
        );
        let notification = timeout(Duration::from_secs(5), queue.next_background_input()).await?;
        assert!(matches!(
            notification,
            crate::BackgroundInput::Notification(text) if text.contains(&format!("{id} finished"))
        ));
        drop(live);

        let mut reopened = TestSession::default();
        reopened
            .cells
            .restore_workflow_history(Some(records.path().to_path_buf()), &[]);
        assert!(
            workflow_status(&reopened.cells, &json!({"run_id": id})).is_error,
            "a different branch must not see the run"
        );
        reopened
            .cells
            .restore_workflow_history(Some(records.path().to_path_buf()), &messages);
        let result = run_script_wait(
            ScriptKind::Workflow,
            &mut reopened,
            id,
            0,
            None,
            PermissionMode::Allow,
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("persisted workflow output"));
        let details = result.details.unwrap();
        assert_eq!(details["run_id"], id);
        assert_eq!(details["status"], "completed");

        workflow_history::WorkflowRecord {
            id: "cell-interrupted".to_owned(),
            title: Some("Interrupted release check".to_owned()),
            call_id: "test-codemode".to_owned(),
            started_at_ms: crate::subagent_runtime::now_ms(),
            script: None,
            args: Value::Null,
            agent_steps: Vec::new(),
            outcome: None,
        }
        .save(records.path())?;
        reopened
            .cells
            .restore_workflow_history(Some(records.path().to_path_buf()), &messages);
        let interrupted = workflow_status(&reopened.cells, &json!({"run_id": "cell-interrupted"}));
        assert!(interrupted.is_error);
        assert_eq!(interrupted.details.unwrap()["status"], "interrupted");
        let snapshots = reopened.cells.handle().snapshot();
        assert_eq!(
            snapshots
                .iter()
                .find(|cell| cell.id == id)
                .and_then(|cell| cell.title.as_deref()),
            Some("Verify release notes")
        );
        assert_eq!(
            snapshots
                .iter()
                .find(|cell| cell.id == "cell-interrupted")
                .and_then(|cell| cell.title.as_deref()),
            Some("Interrupted release check")
        );
        Ok(())
    }

    async fn run_workflow_tool_manifest(session: &mut TestSession) -> ToolResult {
        set_workflow_worker_limit(16);
        run_codemode(
            &mut TestHost::new(),
            session,
            json!({
                "code": "return ALL_TOOLS.map((tool) => tool.name).sort();",
                "workflow": true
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
            !crate::tools::search_disabled_by_env(),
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
        let result = run_codemode(
            &mut host,
            &mut TestSession::default(),
            json!({
                "code": "return await agent({ agent: 'missing-role', task: 'Review the report' });",
                "workflow": true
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
    async fn workflow_applies_first_line_options_before_injecting_args() {
        let mut host = TestHost::new();
        let result = run_codemode(
            &mut host,
            &mut TestSession::default(),
            json!({
                "workflow": true,
                "args": {"message": "from args"},
                "code": "// @options: {\"timeout_ms\": 2000}\nreturn args.message;"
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
        let result = run_codemode(
            &mut host,
            &mut TestSession::default(),
            json!({"workflow":true, "args":{"repo":repo.path()}, "code":REVIEW_SCRIPT}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains(r#"["finding in store.py","finding in reader.md","finding in scope.py","finding in cli.py"]"#),
            "{}", result.content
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
        let started = run_codemode(
            &mut host, &mut session,
            json!({"workflow":true, "yield_time_ms":0, "args":{"repo":repo.path()}, "code":REVIEW_SCRIPT}),
            None, PermissionMode::Allow, &CancellationToken::new(),
        ).await;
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
        let status = crate::codemode::workflow_status(&session.cells, &input);
        assert!(status.content.contains("## phase: Parallel review"));
        let status = status.details.unwrap();
        assert_eq!(status["status"], "running");
        let lane = |details: &Value, id: &str| -> Value {
            details["subagents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|lane| lane["taskId"] == id)
                .unwrap()
                .clone()
        };
        let stalled = lane(&status, &waiting);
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
        assert_eq!(lane(&status, &failed)["status"], "failed");
        for id in &completed {
            assert_eq!(lane(&status, id)["status"], "completed");
            assert!(lane(&status, id)["value"].is_null());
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
        let result = run_script_wait(
            super::ScriptKind::Workflow,
            &mut session,
            run_id,
            10,
            None,
            PermissionMode::Allow,
        )
        .await;
        let result = result.details.unwrap();
        assert_eq!(result["status"], "running");
        assert_partial(&result);

        let stopping = run_script_terminate(
            super::ScriptKind::Workflow,
            &mut session,
            run_id,
            None,
            PermissionMode::Allow,
        )
        .await;
        let stopping = stopping.details.unwrap();
        assert_eq!(stopping["run_id"], run_id);
        assert_eq!(stopping["status"], "cancelling");
        assert_partial(&stopping);

        let finished = run_script_wait(
            super::ScriptKind::Workflow,
            &mut session,
            run_id,
            1000,
            None,
            PermissionMode::Allow,
        )
        .await;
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
    async fn workflow_deadline_also_stops_explicit_background_steps() {
        let mut host = TestHost::new();
        host.subagent_config.api_key = "test-key".to_owned();
        host.subagent_config.request_options.http_transport = Some(MockTransport::with_responses(
            vec![MockResponse::stalled(200)],
        ));
        let mut session = TestSession {
            subagents: Some(BackgroundSubagentManager::new()),
            ..TestSession::default()
        };
        let started = run_codemode(
            &mut host,
            &mut session,
            json!({
                "workflow":true,
                "yield_time_ms":0,
                "code":"// @options: {\"timeout_ms\": 2000}\nreturn await agent({agent:'reviewer', task:'Wait for the model', background:true});"
            }),
            None, PermissionMode::Allow, &CancellationToken::new(),
        ).await;
        let run_id = started.details.as_ref().unwrap()["run_id"]
            .as_str()
            .unwrap();
        let result = timeout(Duration::from_secs(6), async {
            loop {
                let result = run_script_wait(
                    super::ScriptKind::Workflow,
                    &mut session,
                    run_id,
                    1000,
                    None,
                    PermissionMode::Allow,
                )
                .await;
                if !matches!(
                    result.details.as_ref().unwrap()["status"].as_str(),
                    Some("queued" | "running")
                ) {
                    break result;
                }
            }
        })
        .await
        .unwrap();
        assert!(result.is_error, "{}", result.content);
        assert!(
            result
                .content
                .contains("Script timed out while waiting for subagents")
        );
        let replay = serde_json::to_value(&result.ordered_content).unwrap();
        assert!(
            replay
                .to_string()
                .contains("Script timed out while waiting for subagents")
        );
        let details = result.details.unwrap();
        assert_eq!(details["status"], "failed");
        assert_eq!(details["subagents"][0]["status"], "cancelled");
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
        let started = run_codemode(
            &mut host, &mut session,
            json!({"workflow":true, "yield_time_ms":0, "args":{"phase":"Reviewing"}, "code":"// @options: {\"timeout_ms\": 3000}\nphase(args.phase); return await agent({agent:'reviewer', task:'Review review.txt'});"}),
            None, PermissionMode::Allow, &CancellationToken::new(),
        ).await;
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
        let status = crate::codemode::workflow_status(&session.cells, &input);
        assert!(
            status.content.contains("## phase: Reviewing"),
            "{}",
            status.content
        );
        assert!(
            status
                .content
                .contains("waiting for model · last event: ▸ read review.txt"),
            "{}",
            status.content
        );
        assert_eq!(status.details.unwrap()["subagents"][0]["turns"], 2);
        let timed_out = timeout(Duration::from_secs(5), async {
            loop {
                let status = crate::codemode::workflow_status(&session.cells, &input);
                if status.is_error {
                    break status;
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

    #[tokio::test]
    async fn workflow_edits_an_external_directory_and_reports_each_denial() {
        use crate::interaction::{InteractionKind, PermissionDecision};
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
        let code = format!(
            r#"
            const steps = [
              {{agent: 'worker', cwd: {}, task: 'Build the frontend'}},
              {{agent: 'worker', cwd: {}, task: 'Edit the blocked directory'}},
            ];
            return await parallel(steps.map(agent));
        "#,
            json!(frontend),
            json!(blocked)
        );
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let run = run_codemode(
            &mut host,
            &mut session,
            json!({"code": code, "workflow": true}),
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
        let result = run_codemode(
            &mut host, &mut TestSession::default(),
            json!({"workflow": true, "code": format!("return await agent({{agent: 'worker', cwd: {}, isolation: 'worktree', task: 'Edit the frontend'}});", json!(src))}),
            None, PermissionMode::Allow, &CancellationToken::new(),
        ).await;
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
    async fn workflow_worker_defaults_to_isolated_worktree_and_attaches_schema_metadata() {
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
            const explored = await agent({ agent: "explorer", cwd: args.repo, task: "Inspect app" });
            phase("implement");
            const edit = await agent({
                agent: "worker",
                cwd: args.repo,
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

        let result = run_codemode(
            &mut host,
            &mut TestSession::default(),
            json!({"workflow": true, "args": {"repo": repo}, "code": script}),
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
        assert_eq!(
            fs::read_to_string(src.join("app.txt")).unwrap(),
            "original\n",
            "default workflow worker must not mutate the parent Git checkout"
        );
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

        let result = run_codemode(
            &mut host,
            &mut TestSession::default(),
            json!({
                "workflow": true,
                "args": {"repo": repo},
                "code": "return await agent({ agent: 'worker', cwd: args.repo, isolation: 'direct', task: 'Edit in place' });"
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
    async fn script_goal_uses_model_action_rules() {
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        session.goal.policy.persisted = true;
        let result = run_codemode(
            &mut host,
            &mut session,
            json!({"code": "return await tools.goal({ action: 'clear' });"}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("only the user can"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn workflow_helpers_compose_scripts() {
        set_workflow_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let result = run_codemode(
            &mut host,
            &mut session,
            json!({"workflow": true, "code": r#"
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
        let result = run_codemode(
            &mut TestHost::new(),
            &mut TestSession::default(),
            json!({
                "workflow": true,
                "code": "return await parallel([{agent: 'explorer', task: 'inspect'}]);"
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
        use crate::classifier::test_support::{MockResponse, MockTransport};
        use crate::tools::subagent_sync_tests::text_response;

        let mut host = TestHost::new();
        host.subagent_config.api_key = "fixture-key".to_owned();
        std::fs::create_dir_all(&host.subagent_config.agent_user_dir).unwrap();
        std::fs::write(
            host.subagent_config.agent_user_dir.join("explorer.toml"),
            "name = \"explorer\"\ndescription = \"Workflow fixture\"\ntools = [\"read\"]\nisolation = \"none\"\ndeveloper_instructions = \"Answer.\"\n",
        ).unwrap();
        let transport = MockTransport::with_responses(vec![
            MockResponse::new(200, text_response("first child finished")),
            MockResponse::new(200, text_response("second child finished")),
            MockResponse::new(200, text_response("review child finished")),
        ]);
        host.subagent_config.request_options.http_transport = Some(transport.clone());
        let mut session = TestSession {
            subagents: Some(crate::BackgroundSubagentManager::new()),
            ..Default::default()
        };
        let result = run_codemode(
            &mut host,
            &mut session,
            json!({"workflow": true, "code": r#"
                phase("parallel validation");
                const lanes = await parallel([
                    agent({agent: 'explorer', task: 'inspect boundaries'}),
                    agent({agent: 'explorer', task: 'inspect session identity'})
                ]);
                phase("cross-check");
                return await agent({agent: 'explorer', task: 'Cross-check: ' + JSON.stringify(lanes)});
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
        assert_eq!(transport.request_count(), 3);
        let review_request = transport.request_body(2).to_string();
        assert!(review_request.contains("first child finished"));
        assert!(review_request.contains("second child finished"));
        let runs = session.subagents.as_ref().unwrap().runs();
        assert_eq!(runs.len(), 3);
        assert!(
            runs.iter()
                .all(|run| run.status == crate::BackgroundSubagentStatus::Completed)
        );
    }

    #[tokio::test]
    async fn workflow_without_bridge_calls_returns_the_script_result() {
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        for _ in 0..16 {
            let result = run_codemode(
                &mut host,
                &mut session,
                json!({"workflow": true, "code": "phase('finished'); return 'done';"}),
                None,
                PermissionMode::Allow,
                &cancellation,
            )
            .await;
            assert!(!result.is_error, "{}", result.content);
            assert!(
                result.content.contains("## phase: finished"),
                "{}",
                result.content
            );
            assert!(result.content.contains("done"), "{}", result.content);
        }
    }

    #[tokio::test]
    async fn start_finishes_within_the_yield_window() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let result = run_codemode(
            &mut host,
            &mut session,
            json!({"code": "return 7;", "yield_time_ms": 5000}),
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
    async fn a_finished_script_preserves_todos_changed_while_it_was_running() {
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let (interaction, mut receiver) = InteractionClient::channel();
        let started = run_codemode(
            &mut host,
            &mut session,
            json!({
                "code": "await tools.todo({todos: [{title: 'from script', status: 'pending'}]}); await tools.ask({questions: [{question: 'Continue?'}], blocking: true});",
                "yield_time_ms": 0,
            }),
            Some(&interaction),
            PermissionMode::Allow,
            &CancellationToken::new(),
        ).await;
        let cell_id = result_cell_id(&started);
        let Some(InteractionEvent::Request(request)) =
            timeout(Duration::from_secs(5), receiver.recv())
                .await
                .unwrap()
        else {
            panic!("expected an interaction request");
        };
        session
            .todos
            .execute(&json!({"todos": [{"title": "new user task", "status": "pending"}]}))
            .unwrap();
        request
            .respond(InteractionResponse::Answer("yes".to_owned()))
            .unwrap();
        let finished = run_script_wait(
            super::ScriptKind::CodeMode,
            &mut session,
            &cell_id,
            5000,
            Some(&interaction),
            PermissionMode::Allow,
        )
        .await;
        assert!(finished.is_error);
        assert!(
            finished.content.contains("checklist changed"),
            "{}",
            finished.content
        );
        assert_eq!(session.todos.items().len(), 1);
        assert_eq!(session.todos.items()[0].title, "new user task");
    }

    #[tokio::test]
    async fn start_yields_then_wait_completes() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let queue = crate::AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let mut session = TestSession {
            queue: Some(queue.clone()),
            ..Default::default()
        };
        let cancellation = CancellationToken::new();
        let (interaction, mut receiver) = InteractionClient::channel();
        let started = run_codemode(
            &mut host,
            &mut session,
            json!({
                "code": r#"text("before"); const reply = await tools.ask({questions: [{question: "go?", options: [{label: "yes"}]}], blocking: true}); return reply.answers[0].selected[0] === "yes" ? "done" : "wrong answer";"#
            }),
            Some(&interaction),
            PermissionMode::Allow,
            &cancellation,
        )
        .await;
        assert!(
            matches!(
                started.details.as_ref().unwrap()["status"].as_str(),
                Some("queued" | "running")
            ),
            "{}",
            started.content
        );
        let cell_id = result_cell_id(&started);
        let mut unrelated = TestSession::default();
        let foreign_wait = run_script_wait(
            super::ScriptKind::CodeMode,
            &mut unrelated,
            &cell_id,
            0,
            None,
            PermissionMode::Allow,
        )
        .await;
        let foreign_cancel = run_script_terminate(
            super::ScriptKind::CodeMode,
            &mut unrelated,
            &cell_id,
            None,
            PermissionMode::Allow,
        )
        .await;
        assert!(foreign_wait.content.contains("unknown or expired"));
        assert!(foreign_cancel.content.contains("unknown or expired"));

        let event = timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("ask request")
            .expect("interaction event");
        let InteractionEvent::Request(request) = event else {
            panic!("expected an interaction request");
        };

        let partial = run_script_wait(
            super::ScriptKind::CodeMode,
            &mut session,
            &cell_id,
            0,
            Some(&interaction),
            PermissionMode::Allow,
        )
        .await;
        assert!(
            partial.content.contains("Script running"),
            "{}",
            partial.content
        );
        assert!(partial.content.contains("before"), "{}", partial.content);

        request
            .respond(InteractionResponse::Answer("yes".to_owned()))
            .expect("answer ask");
        let notification = timeout(Duration::from_secs(3), queue.next_background_input())
            .await
            .expect("cell completion notification");
        let crate::BackgroundInput::Notification(notification) = notification else {
            panic!("cell completion must be a runtime notification");
        };
        assert!(notification.contains(&cell_id), "{notification}");
        let finished = run_script_wait(
            super::ScriptKind::CodeMode,
            &mut session,
            &cell_id,
            5000,
            Some(&interaction),
            PermissionMode::Allow,
        )
        .await;
        assert!(
            finished.content.contains("Script completed"),
            "{}",
            finished.content
        );
        assert!(finished.content.contains("done"), "{}", finished.content);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn terminate_cancels_a_running_loop() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let started = run_codemode(
            &mut host,
            &mut session,
            json!({"code": "while (true) {}", "yield_time_ms": 0}),
            None,
            PermissionMode::Allow,
            &cancellation,
        )
        .await;
        let cell_id = result_cell_id(&started);
        sleep(Duration::from_millis(50)).await;

        let terminated = run_script_terminate(
            super::ScriptKind::CodeMode,
            &mut session,
            &cell_id,
            None,
            PermissionMode::Allow,
        )
        .await;
        assert!(
            terminated.content.starts_with("Script terminated"),
            "{}",
            terminated.content
        );
        let waited = run_script_wait(
            super::ScriptKind::CodeMode,
            &mut session,
            &cell_id,
            0,
            None,
            PermissionMode::Allow,
        )
        .await;
        assert!(waited.is_error, "{}", waited.content);
        assert!(
            waited.content.contains("unknown or expired"),
            "{}",
            waited.content
        );
    }

    #[tokio::test]
    async fn nested_tool_permission_still_applies() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let result = run_codemode(
            &mut host,
            &mut session,
            json!({
                "code": r#"try {
                    await tools.write({ path: "../blocked.txt", content: "x" });
                    return "wrote";
                } catch (error) {
                    return "permission: " + error;
                }"#
            }),
            None,
            PermissionMode::Ask,
            &cancellation,
        )
        .await;
        assert!(
            result.content.contains("Script completed"),
            "{}",
            result.content
        );
        assert!(result.content.contains("permission:"), "{}", result.content);
        assert!(
            result.content.contains("requires permission"),
            "{}",
            result.content
        );
        assert!(!host.root.join("../blocked.txt").exists());
    }

    #[tokio::test]
    async fn nested_tool_cancellation_stops_the_script() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let (interaction, mut receiver) = InteractionClient::channel();
        let started = run_codemode(
            &mut host,
            &mut session,
            json!({
                "code": r#"await tools.ask({questions: [{question: "hold"}], blocking: true}); return "unreachable";"#,
                "yield_time_ms": 0
            }),
            Some(&interaction),
            PermissionMode::Allow,
            &cancellation,
        )
        .await;
        let cell_id = result_cell_id(&started);
        let event = timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("ask request")
            .expect("interaction event");
        let InteractionEvent::Request(request) = event else {
            panic!("expected an interaction request");
        };

        let terminated = run_script_terminate(
            super::ScriptKind::CodeMode,
            &mut session,
            &cell_id,
            Some(&interaction),
            PermissionMode::Allow,
        )
        .await;
        assert!(
            terminated.content.starts_with("Script terminated"),
            "{}",
            terminated.content
        );
        drop(request);
    }

    #[tokio::test]
    async fn infinite_sync_loop_terminates_cleanly_without_starving_tokio_runtime() {
        set_codemode_worker_limit(16);
        struct ResetLimit;
        impl Drop for ResetLimit {
            fn drop(&mut self) {
                super::js::set_test_sync_cpu_limit(None);
            }
        }
        super::js::set_test_sync_cpu_limit(Some(Duration::from_millis(120)));
        let _reset = ResetLimit;

        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();

        // Spawn a sibling task on the same current_thread Tokio runtime and
        // assert it keeps making progress while `while (true) {}` spins.
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticks_for_task = std::sync::Arc::clone(&ticks);
        let ticker = tokio::spawn(async move {
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_millis(15)).await;
                ticks_for_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });

        let result = timeout(
            Duration::from_secs(5),
            run_codemode(
                &mut host,
                &mut session,
                json!({ "code": "while (true) {}" }),
                None,
                PermissionMode::Allow,
                &cancellation,
            ),
        )
        .await
        .expect("infinite synchronous loop must terminate cleanly");
        ticker.await.expect("ticker task must not be starved");

        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("Script timed out"),
            "{}",
            result.content
        );
        assert!(
            ticks.load(std::sync::atomic::Ordering::Relaxed) >= 3,
            "sibling Tokio task should advance while QuickJS executes synchronously"
        );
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
                agent({ agent: "explorer", cwd: args.repo, task: "Scan repo" }),
                agent({ agent: "worker", cwd: args.repo, isolation: "worktree", task: "Edit draft.txt" }),
            ]);
            phase("Stage 2");
            const summary = await agent({
                agent: "explorer",
                cwd: args.repo,
                task: "Combine: " + scan + " | " + edit,
            });
            return { scan, edit, summary };
        "#;

        let parent_cancellation = CancellationToken::new();
        let started = run_codemode(
            &mut host,
            &mut session,
            json!({
                "workflow": true,
                "yield_time_ms": 0,
                "args": {"repo": repo},
                "code": script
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

        // Wait until explorer completed AND worker finished turn 1's write and entered turn 2.
        timeout(Duration::from_secs(8), async {
            worker_turn2.notified().await;
            loop {
                {
                    let runs = updates.borrow_and_update();
                    let scan_done = runs.iter().any(|run| {
                        run.status.as_str() == "completed"
                            && run
                                .steps
                                .iter()
                                .any(|step| step.prompt.contains("Scan repo"))
                    });
                    let worker_waiting = runs.iter().any(|run| {
                        run.status.as_str() == "running"
                            && run.steps.iter().any(|step| {
                                step.prompt.contains("Edit draft.txt") && step.turns >= 2
                            })
                    });
                    if scan_done && worker_waiting {
                        break;
                    }
                }
                updates.changed().await.unwrap();
            }
        })
        .await
        .expect("stage 1 should reach partial completion before Esc");
        // Yield briefly so the completed step result is persisted in WorkflowResumeMeta.
        sleep(Duration::from_millis(50)).await;

        // Simulate pressing Esc on the parent turn.
        parent_cancellation.cancel();
        let cancelled = timeout(Duration::from_secs(8), async {
            loop {
                let waited = run_script_wait(
                    super::ScriptKind::Workflow,
                    &mut session,
                    &run_id,
                    200,
                    None,
                    PermissionMode::Allow,
                )
                .await;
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

        let worker_resume_calls = Arc::new(AtomicUsize::new(0));
        let worker_calls_clone = Arc::clone(&worker_resume_calls);
        host.subagent_config.request_options.http_transport =
            Some(MockTransport::with_handler(move |request| {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                let messages = body["messages"].as_array().unwrap();
                let first_prompt = messages[0]["content"].to_string();
                assert!(
                    !first_prompt.contains("Scan repo"),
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
            resumed = timeout(Duration::from_secs(8), async {
                loop {
                    let waited = run_script_wait(
                        super::ScriptKind::Workflow,
                        &mut session,
                        &run_id,
                        200,
                        None,
                        PermissionMode::Allow,
                    )
                    .await;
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
        let live_subagents_dir = tempdir().unwrap();
        let reopened_subagents_dir = tempdir().unwrap();

        let messages = vec![crate::model::Message::Assistant {
            text: String::new(),
            tool_calls: vec![crate::model::ToolCall {
                id: "test-codemode".to_owned(),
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
        live.cells
            .restore_workflow_history(Some(live_records.path().to_path_buf()), &messages);

        let live_cancellation = CancellationToken::new();
        let started = run_codemode(
            &mut host,
            &mut live,
            json!({
                "workflow": true,
                "yield_time_ms": 0,
                "code": r#"
                    const first = await agent({ agent: "explorer", task: "Step one" });
                    const second = await agent({ agent: "explorer", task: "Step two: " + first });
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

        // Wait until step 1 completed and step 2's task_id is persisted on disk with outcome=null.
        timeout(Duration::from_secs(8), async {
            step2_started.notified().await;
            loop {
                let found = fs::read_dir(live_records.path())
                    .unwrap()
                    .filter_map(Result::ok)
                    .find(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                    .and_then(|entry| fs::read_to_string(entry.path()).ok())
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
                if let Some(record) = found
                    && record["outcome"].is_null()
                    && let Some(steps) = record["agent_steps"].as_array()
                    && steps.len() == 2
                    && steps[0]["completedOutput"]
                        .as_str()
                        .is_some_and(|output| output.contains("first-output"))
                {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("workflow record should persist live step 1 output and step 2 taskId");

        // Snapshot disk state before cleanly cancelling the live task to simulate a hard exit.
        copy_dir_recursive(live_records.path(), reopened_records.path());
        copy_dir_recursive(live_subagents_dir.path(), reopened_subagents_dir.path());
        live_cancellation.cancel();
        let _ = run_script_wait(
            super::ScriptKind::Workflow,
            &mut live,
            &run_id,
            1000,
            None,
            PermissionMode::Allow,
        )
        .await;
        drop(live);

        let mut reopened = TestSession {
            subagents: Some(BackgroundSubagentManager::with_persistence(
                reopened_subagents_dir.path().join("tasks.json"),
            )),
            ..TestSession::default()
        };
        reopened
            .cells
            .restore_workflow_history(Some(reopened_records.path().to_path_buf()), &messages);

        let status = crate::codemode::workflow_status(&reopened.cells, &json!({"run_id": run_id}));
        assert!(status.is_error, "{}", status.content);
        assert_eq!(status.details.as_ref().unwrap()["status"], "interrupted");
        assert!(
            status.content.contains("action \"resume\""),
            "{}",
            status.content
        );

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
                    let waited = run_script_wait(
                        super::ScriptKind::Workflow,
                        &mut reopened,
                        &run_id,
                        200,
                        None,
                        PermissionMode::Allow,
                    )
                    .await;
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
            .cells
            .restore_workflow_history(Some(reopened_records.path().to_path_buf()), &messages);
        let persisted =
            crate::codemode::workflow_status(&verify_reopen.cells, &json!({"run_id": run_id}));
        assert!(!persisted.is_error, "{}", persisted.content);
        assert_eq!(persisted.details.as_ref().unwrap()["status"], "completed");
    }
}
