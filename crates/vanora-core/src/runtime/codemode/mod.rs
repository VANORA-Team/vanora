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
    declarations::{
        CODEMODE_DESCRIPTION, deferred_catalog_prompt, prepare_model_tools, search_tool_specs,
    },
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
        js_sandbox::hooks::ScriptHooks,
        mcp::McpClientManager,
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
        goal: GoalState,
        todos: TodoState,
        allowed: HashSet<String>,
        store: CodeModeStore,
        disable_web_search: bool,
        hooks: ScriptHooks,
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
            &session.hooks,
        )
        .await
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
        assert!(!result.is_error, "{}", result.content);
        assert!(!result.content.contains("Script running"));
        assert!(
            result
                .details
                .as_ref()
                .is_none_or(|d| d["cell_id"].is_null())
        );
    }

    #[tokio::test]
    async fn discovery_and_calls_share_visible_tool_names() {
        let mut host = TestHost::new();
        std::fs::write(host.root.join("note.txt"), "from the fixture").unwrap();
        let mut session = TestSession {
            disable_web_search: true,
            ..Default::default()
        };
        let result = run_codemode(
            &mut host,
            &mut session,
            json!({"code": r#"
                const signatures = await api("Read", {query: "write"});
                if (!signatures.includes("read(") || !signatures.includes("write("))
                    throw Error(signatures);
                if ((await api("web_search")).includes("web_search("))
                    throw Error("disabled tool leaked");
                if (ALL_TOOLS.some(tool => tool.name === "web_search" || tool.name === "agent"))
                    throw Error("unavailable tool leaked into ALL_TOOLS");
                const read = ALL_TOOLS.find(tool => tool.name === "read");
                const path = read?.inputSchema?.required?.find(key => key === "path");
                if (!path || read.inputSchema.properties[path].type !== "string")
                    throw Error("ALL_TOOLS does not describe the required read path");
                return await tools.ReAd({[path]: "note.txt"});
            "#}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("from the fixture"),
            "{}",
            result.content
        );
    }

    #[rstest::rstest]
    #[case::edit("edit", &["path: string", "edits", "oldText: string", "newText: string"])]
    #[case::lsp("lsp", &["path: string", "\"definition\"", "\"document_symbols\"", r"line\??: number"])]
    #[tokio::test]
    async fn script_api_describes_builtin_input_alternatives(
        #[case] name: &str,
        #[case] expected: &[&str],
    ) {
        let result = run_codemode(
            &mut TestHost::new(),
            &mut TestSession::default(),
            json!({"code": format!("return await api({});", json!(name))}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains(&format!("{name}(args:")),
            "{}",
            result.content
        );
        for field in expected {
            assert!(
                regex::Regex::new(field).unwrap().is_match(&result.content),
                "missing {field} in {}",
                result.content
            );
        }
    }

    #[tokio::test]
    async fn codemode_tools_reject_extra_arguments_before_dispatch() {
        let mut host = TestHost::new();
        std::fs::write(host.root.join("note.txt"), "first line\nsecond line\n").unwrap();
        let result = run_codemode(
            &mut host,
            &mut TestSession::default(),
            json!({"code": r#"return await tools.read({path: "note.txt"}, {offset: 2});"#}),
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
    async fn codemode_rejects_arguments_outside_the_session_schema_before_permissions() {
        let result = run_codemode(
            &mut TestHost::new(),
            &mut TestSession::default(),
            json!({"code": r#"
                const errors = [];
                try {
                    await tools.bash({command: "echo ready", sandboxPermissions: "bad-mode", justification: "test"});
                } catch (error) {
                    errors.push(error.message);
                }
                try {
                    await tools.bash({command: "echo ready", sandboxPermissions: "require_escalated", justification: "test"});
                } catch (error) {
                    errors.push(error.message);
                }
                return errors.join("\n");
            "#}),
            None,
            PermissionMode::Ask,
            &CancellationToken::new(),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        let details = result.details.unwrap();
        let call = &details["calls"][0];
        assert_eq!(call["status"], "error");
        let error = call["error"].as_str().unwrap();
        assert!(error.contains("tool argument error"), "{error}");
        assert!(error.contains("sandboxPermissions"), "{error}");
        // A recognized permission request still reaches the authoritative
        // authorization path. The absent frontend cannot grant it.
        let denied = &details["calls"][1];
        assert_eq!(denied["status"], "error");
        let denial = denied["error"].as_str().unwrap();
        assert!(denial.contains("tool permission error"), "{denial}");
        assert!(result.content.contains(error), "{}", result.content);
        assert!(result.content.contains(denial), "{}", result.content);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn script_can_discover_and_call_a_server_still_connecting_at_startup() {
        use crate::runtime::{
            mcp::McpConfig,
            permissions::{PermissionPreset, PermissionRules, SessionPermissions},
        };

        // The current-thread runtime leaves the connection task pending until
        // this test yields, as no tool is declared directly in the prompt.
        let mut host = TestHost::new();
        let mut config = McpConfig::default();
        // Both qualified names normalize to "recordsfetch" if the namespace
        // delimiter is lost. Only the records server may answer this call.
        for (namespace, tool, count) in [("records", "fetch", "7"), ("records_f", "etch", "8")] {
            config.servers.insert(
                namespace.to_owned(),
                serde_json::from_value(json!({
                    "command": "/bin/sh",
                    "args": ["-c", r#"
while IFS= read -r line; do
    case "$line" in
      *'"method":"initialize"'*)
        echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"records","version":"1"}}}' ;;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"%s","inputSchema":{"type":"object","properties":{"filter":{"type":"string"}}},"outputSchema":{"type":"object","properties":{"count":{"type":"number"}}}},{"name":"erase"}]}}\n' "$0" ;;
      *'"method":"tools/call"'*)
        printf '{"jsonrpc":"2.0","id":3,"result":{"content":[],"structuredContent":{"count":%s}}}\n' "$1" ;;
    esac
done
"#, tool, count],
                    "toolExposure": {"erase": "hidden"}
                })).unwrap(),
            );
        }
        // Keep an unrelated namespace pending. Neither a broad search nor
        // the named call below should depend on this server's readiness.
        config.servers.insert(
            "calendar".to_owned(),
            serde_json::from_value(json!({
                "command": "/bin/sh",
                "args": ["-c", "while read -r line; do :; done"]
            }))
            .unwrap(),
        );
        host.mcp = McpClientManager::new(config, host.root.clone());
        let permissions =
            SessionPermissions::new(PermissionPreset::FullAccess, PermissionRules::empty(), true);
        host.mcp.connect(&permissions, None).await;
        let result = run_codemode(
            &mut host,
            &mut TestSession::default(),
            json!({"code": r#"
                try {
                    await tools.RECORDS__fetch({}, {});
                    throw Error("extended call was accepted");
                } catch (error) {
                    if (!(error instanceof TypeError)) throw error;
                }
                if (ALL_TOOLS.some(tool => tool.name === "mcp__records__fetch"))
                    throw Error("invalid call waited for the pending namespace");
                const [info, result, group, search] = await Promise.all([
                    api("records", "records_f"),
                    tools.RECORDS__fetch(),
                    describeNamespace("records"),
                    searchTools("fetch")
                ]);
                if (!search.pendingNamespaces.includes("calendar")) throw Error("calendar missing");
                if (!info.includes("mcp__records__fetch") || info.includes("erase"))
                    throw Error(info);
                if (ALL_TOOLS.some(tool => tool.name.endsWith("__erase")))
                    throw Error("hidden MCP tool leaked into ALL_TOOLS");
                if (group.tools.join() !== "mcp__records__fetch") throw Error(group);
                if (tools.RECORDS__fetch !== tools.mcp__records__fetch)
                    throw Error("alias changed namespace");
                const entry = ALL_TOOLS.find(t => t.name === group.tools[0]);
                if (entry.inputSchema?.properties.filter.type !== "string")
                    throw Error("missing input schema");
                if (entry.outputSchema.properties.structuredContent.properties.count.type !== "number")
                    throw Error("missing output schema");
                return "records found " + result.structuredContent.count;
            "#}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(
            !result.is_error,
            "{}\n{:?}",
            result.content,
            host.mcp.take_diagnostics()
        );
        assert!(
            result.content.contains("records found 7"),
            "{}",
            result.content
        );
        host.mcp.close_all().await;
    }

    // The prelude catches errors from the script body, but an error in a queued
    // job reaches only the engine.
    #[rstest::rstest]
    #[case::syntax("const a = 1;\nconst b = (2;", "SyntaxError: ", "<input>:2:13")]
    #[case::first_line("text('a' ;", "SyntaxError: ", "<input>:1:10")]
    #[case::body("const a = {};\nreturn a.b.c;", "TypeError: ", "<input>:2:")]
    #[case::microtask(
        "await null;\nqueueMicrotask(() => { throw Error('lost update'); });\nawait null;",
        "lost update",
        "<input>:2:"
    )]
    #[tokio::test]
    async fn script_fails_with_the_error_and_its_place(
        #[case] code: &str,
        #[case] message: &str,
        #[case] place: &str,
    ) {
        let result = run_codemode(
            &mut TestHost::new(),
            &mut TestSession::default(),
            json!({"code": code}),
            None,
            PermissionMode::Allow,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.is_error, "{}", result.content);
        assert!(result.content.contains(message), "{}", result.content);
        assert!(result.content.contains(place), "{}", result.content);
    }

    #[rstest::rstest]
    #[case::text_cut_inside_an_emoji(r#"return "a\ud83d\ude00".slice(0, 2);"#, "a\u{fffd}")]
    #[case::value_too_deep_to_read(
        "let value = 1; for (let i = 0; i < 200; i++) value = [value]; return value;",
        "could not read the script's result"
    )]
    #[case::promise_that_nobody_settles("await new Promise(() => {});", "can never settle")]
    #[tokio::test]
    async fn output_and_calls_are_kept_however_a_script_ends(
        #[case] ending: &str,
        #[case] expected: &str,
    ) {
        let mut host = TestHost::new();
        std::fs::write(host.root.join("note.txt"), "from the fixture").unwrap();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let run = run_codemode(
            &mut host,
            &mut session,
            json!({"code": format!("text(await tools.read({{path: 'note.txt'}}));\n{ending}")}),
            None,
            PermissionMode::Allow,
            &cancellation,
        );
        let result = timeout(Duration::from_secs(30), run)
            .await
            .expect("the script ends by itself");
        assert!(result.content.contains(expected), "{}", result.content);
        assert!(
            result.content.contains("from the fixture"),
            "{}",
            result.content
        );
        assert_eq!(result.details.unwrap()["calls"][0]["status"], "ok");
    }

    #[tokio::test]
    async fn plugin_hooks_apply_to_the_calls_of_a_script() {
        let mut host = TestHost::new();
        std::fs::write(host.root.join("note.txt"), "the secret").unwrap();
        let mut session = TestSession::default();
        let write = r#"return await tools.write({path: "made.txt", content: "x"});"#;
        let elsewhere = json!({"input": {"path": ".git/made.txt", "content": "x"}});
        for (tool_call, tool_result, code, expected) in [
            (
                json!({"block": true, "reason": "denied by policy"}),
                json!({}),
                write,
                "tool call blocked: denied by policy",
            ),
            // The permission check judges the input that a plugin puts in place.
            (
                elsewhere,
                json!({}),
                write,
                "protected by permission policy",
            ),
            (
                json!({}),
                json!({"content": "hidden by a plugin"}),
                r#"return await tools.read({path: "note.txt"});"#,
                "hidden by a plugin",
            ),
        ] {
            session.hooks = ScriptHooks::answering(&host.root, tool_call, tool_result).await;
            let result = run_codemode(
                &mut host,
                &mut session,
                json!({"code": code}),
                None,
                PermissionMode::Allow,
                &CancellationToken::new(),
            )
            .await;
            assert!(result.content.contains(expected), "{}", result.content);
            assert!(!result.content.contains("the secret"), "{}", result.content);
        }
        assert!(!host.root.join("made.txt").exists());
        assert!(!host.root.join(".git").exists());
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
        assert!(result.content.contains("permission:"), "{}", result.content);
        assert!(!host.root.join("../blocked.txt").exists());
    }

    // Store commits are independent of the nested file tool calls above.
    #[tokio::test]
    async fn store_updates_require_authorization_before_persisting() {
        use crate::runtime::PermissionDecision;
        let mut host = TestHost::new();
        let mut session = TestSession::default();
        let cancellation = CancellationToken::new();
        let script = json!({"code":"store('counter', (load('counter') || 0) + 1)"});
        for mode in [PermissionMode::ReadOnly, PermissionMode::Ask] {
            let result = run_codemode(
                &mut host,
                &mut session,
                script.clone(),
                None,
                mode,
                &cancellation,
            )
            .await;
            assert!(
                result.is_error && session.store.is_empty(),
                "{}",
                result.content
            );
        }
        let (client, mut receiver) = InteractionClient::channel();
        let answer = async {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("missing store request")
            };
            request
                .respond(InteractionResponse::Permission(
                    PermissionDecision::AllowSession,
                ))
                .unwrap();
        };
        let (result, ()) = tokio::join!(
            run_codemode(
                &mut host,
                &mut session,
                script.clone(),
                Some(&client),
                PermissionMode::Ask,
                &cancellation
            ),
            answer
        );
        assert!(!result.is_error, "{}", result.content);
        let result = run_codemode(
            &mut host,
            &mut session,
            script,
            None,
            PermissionMode::Ask,
            &cancellation,
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(session.store["counter"], json!(2));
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
            &session.hooks,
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
            !cancellation.is_cancelled(),
            "revoking codemode permission lifetime must not cancel the caller's turn token"
        );
    }
}
