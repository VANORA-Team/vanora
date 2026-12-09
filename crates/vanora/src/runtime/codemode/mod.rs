//! Inline JavaScript tool composition (`codemode`).
//!
//! CodeMode runs single-call JavaScript snippets in an isolated QuickJS context
//! without Node, file system, network, timers, or multi-agent orchestration.
//! Scripts compose ordinary tools, session `store`/`load` state, and `models`
//! calls inline and return their final output directly in the same tool call.

mod declarations;
mod models;
mod runtime;

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runtime::tools::ToolResult;

pub(crate) use self::{
    declarations::{apply_model_tool_descriptions, create_description, search_tool_specs},
    runtime::{execute, set_codemode_worker_limit},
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
    use tokio::time::timeout;

    use crate::runtime::{
        AgentEvent, CancellationToken, GoalState, PermissionMode, ProviderRequestOptions,
        SubagentConfig, TodoState,
        interaction::{InteractionClient, InteractionEvent, InteractionResponse},
        mcp::McpClientManager,
        tool_command::{LocalToolCommandExecutor, ToolCommandExecutor},
        tool_fs::ToolWorkspace,
        tools::ToolResult,
    };

    use super::declarations::tool_output_schema;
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
        goal: GoalState,
        todos: TodoState,
        allowed: HashSet<String>,
        store: CodeModeStore,
        disable_web_search: bool,
    }

    async fn run_codemode(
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
        let mut persist_goal = |_goal: &GoalState| Ok(());
        let mut persist_todos = |_todos: &TodoState| Ok(());
        let mut persist_plan = |_plan: &crate::runtime::permissions::PlanState| Ok(());
        let mut emit_event = |_event: AgentEvent| Ok(());
        let mut persist_store = |_writes: &StoreWrites| Ok(());
        crate::runtime::codemode::execute(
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
            cancellation,
            None,
            None,
            None,
        )
        .await
    }

    #[test]
    fn description_matches_the_json_input_schema_without_cells() {
        let description = create_description(&[], None, None);
        assert!(description.contains("JSON object"), "{description}");
        assert!(description.contains("`code` field"), "{description}");
        assert!(!description.contains("raw JavaScript"), "{description}");
        assert!(
            !description.contains("not JSON"),
            "the description must not contradict the registered schema: {description}"
        );
        assert!(!description.contains("cell_id"), "{description}");
        assert!(!description.contains("yield_time_ms"), "{description}");
        assert!(!description.contains("codemode_wait"), "{description}");
        assert!(!description.contains("codemode_terminate"), "{description}");

        let definitions = crate::runtime::tools::definitions();
        assert!(
            definitions
                .iter()
                .all(|tool| tool.name != "codemode_wait" && tool.name != "codemode_terminate")
        );
        let codemode = definitions
            .into_iter()
            .find(|tool| tool.name == "codemode")
            .expect("codemode is registered");
        assert_eq!(codemode.input_schema["required"], json!(["code"]));
        assert_eq!(
            codemode.input_schema["properties"]["code"]["type"],
            json!("string")
        );
        assert!(codemode.input_schema["properties"]["yield_time_ms"].is_null());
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
        let declaration = crate::runtime::codemode_declarations::render_tool_signature(
            "bash",
            &json!({"type": "object", "properties": {}}),
            &schema,
        );
        assert!(declaration.contains("session_id"), "{declaration}");
        assert!(declaration.contains("exit_code"), "{declaration}");
        assert!(declaration.contains(" | "), "{declaration}");
    }

    #[tokio::test]
    async fn bare_codemode_waits_for_completion_even_in_live_session() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let queue = crate::runtime::AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let mut session = TestSession {
            queue: Some(queue),
            ..Default::default()
        };
        let cancellation = CancellationToken::new();
        let (interaction, mut receiver) = InteractionClient::channel();
        let run = run_codemode(
            &mut host,
            &mut session,
            json!({
                "code": r#"text("before"); const reply = await tools.ask({questions: [{question: "go?", options: [{label: "yes"}]}], blocking: true}); return reply.answers[0].selected[0] === "yes" ? "done" : "wrong answer";"#
            }),
            Some(&interaction),
            PermissionMode::Allow,
            &cancellation,
        );
        let answer = async {
            let Some(InteractionEvent::Request(request)) =
                timeout(Duration::from_secs(5), receiver.recv())
                    .await
                    .expect("ask request")
            else {
                panic!("expected an interaction request");
            };
            request
                .respond(InteractionResponse::Answer("yes".to_owned()))
                .expect("answer ask");
        };
        let (result, ()) = tokio::join!(run, answer);
        assert!(
            result.content.starts_with("Script completed"),
            "{}",
            result.content
        );
        assert!(result.content.contains("before"), "{}", result.content);
        assert!(result.content.contains("done"), "{}", result.content);
        assert!(!result.content.contains("Script running"));
        assert!(
            result
                .details
                .as_ref()
                .is_none_or(|d| d["cell_id"].is_null())
        );
    }

    #[tokio::test]
    async fn codemode_does_not_expose_workflow_helpers_or_agent_tool() {
        set_codemode_worker_limit(16);
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let result = run_codemode(
            &mut host,
            &mut session,
            json!({
                "code": r#"return {
                    agentGlobal: typeof globalThis.agent,
                    parallelGlobal: typeof globalThis.parallel,
                    pipelineGlobal: typeof globalThis.pipeline,
                    phaseGlobal: typeof globalThis.phase,
                    hasAgentTool: ALL_TOOLS.some((tool) => tool.name === "agent"),
                };"#
            }),
            None,
            PermissionMode::Allow,
            &cancellation,
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains(r#""agentGlobal":"undefined""#),
            "{}",
            result.content
        );
        assert!(
            result.content.contains(r#""parallelGlobal":"undefined""#),
            "{}",
            result.content
        );
        assert!(
            result.content.contains(r#""pipelineGlobal":"undefined""#),
            "{}",
            result.content
        );
        assert!(
            result.content.contains(r#""phaseGlobal":"undefined""#),
            "{}",
            result.content
        );
        assert!(
            result.content.contains(r#""hasAgentTool":false"#),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn codemode_only_keeps_model_lifecycle_controls() {
        let host = TestHost::new();
        let specs = crate::runtime::agent::current_model_tool_specs(
            &[],
            &host.mcp,
            None,
            None,
            crate::runtime::CodeModeMode::Only,
            None,
            false,
        )
        .unwrap();
        for name in ["codemode", "workflow", "agent"] {
            assert!(specs.iter().any(|tool| tool.name == name), "{name}");
        }
        for name in ["codemode_wait", "codemode_terminate", "read", "todo"] {
            assert!(specs.iter().all(|tool| tool.name != name), "{name}");
        }
    }

    #[tokio::test]
    async fn script_goal_uses_model_action_rules() {
        set_codemode_worker_limit(16);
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
        let cancel_handle = cancellation.clone();
        let (interaction, mut receiver) = InteractionClient::channel();
        let run = run_codemode(
            &mut host,
            &mut session,
            json!({
                "code": r#"await tools.ask({questions: [{question: "hold"}], blocking: true}); return "unreachable";"#
            }),
            Some(&interaction),
            PermissionMode::Allow,
            &cancellation,
        );
        let abort = async move {
            let event = timeout(Duration::from_secs(5), receiver.recv())
                .await
                .expect("ask request")
                .expect("interaction event");
            let InteractionEvent::Request(request) = event else {
                panic!("expected an interaction request");
            };
            cancel_handle.cancel();
            request
        };
        // Dropping the request before the script stops races cancellation with a tool error.
        let (result, _pending_request) = tokio::join!(run, abort);
        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("Script aborted"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn infinite_sync_loop_terminates_cleanly_without_starving_tokio_runtime() {
        set_codemode_worker_limit(16);
        struct ResetLimit;
        impl Drop for ResetLimit {
            fn drop(&mut self) {
                crate::runtime::js_sandbox::engine::set_test_sync_cpu_limit(None);
            }
        }
        crate::runtime::js_sandbox::engine::set_test_sync_cpu_limit(Some(Duration::from_millis(
            120,
        )));
        let _reset = ResetLimit;

        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();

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
    async fn permission_lifetime_revocation_does_not_cancel_caller_turn_token() {
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let (interaction, mut receiver) = InteractionClient::channel();
        let cancellation = CancellationToken::new();
        let mut permissions = crate::runtime::permissions::SessionPermissions::new(
            crate::runtime::permissions::PermissionPreset::FullAccess,
            crate::runtime::permissions::PermissionRules::empty(),
            false,
        );
        let approval_lifetime = permissions.approval_lifetime.clone();
        let input = json!({
            "code": r#"await tools.ask({questions: [{question: "hold"}], blocking: true}); return "unreachable";"#
        });
        let mut persist_goal = |_goal: &GoalState| Ok(());
        let mut persist_todos = |_todos: &TodoState| Ok(());
        let mut persist_plan = |_plan: &crate::runtime::permissions::PlanState| Ok(());
        let mut emit_event = |_event: AgentEvent| Ok(());
        let mut persist_store = |_writes: &StoreWrites| Ok(());

        let run = crate::runtime::codemode::execute(
            "test-codemode",
            &input,
            &host.root,
            &host.workspace,
            &host.command_executor,
            &mut permissions,
            Some(&interaction),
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
            &cancellation,
            None,
            None,
            None,
        );
        let revoke = async move {
            let event = timeout(Duration::from_secs(5), receiver.recv())
                .await
                .expect("ask request")
                .expect("interaction event");
            let InteractionEvent::Request(request) = event else {
                panic!("expected an interaction request");
            };
            approval_lifetime.cancel();
            request
        };
        // The interaction must stay pending until the revoked script reports its result.
        let (result, _pending_request) = tokio::join!(run, revoke);
        assert!(result.is_error, "{}", result.content);
        assert!(
            result
                .content
                .contains("the session's permission settings changed"),
            "{}",
            result.content
        );
        assert!(
            !cancellation.is_cancelled(),
            "revoking codemode permission lifetime must not cancel the caller's turn token"
        );
    }
}
