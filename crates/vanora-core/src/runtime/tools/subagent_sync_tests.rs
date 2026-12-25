use std::collections::HashSet;
use std::fs;
use std::sync::Arc;

use serde_json::json;

use super::*;
use crate::runtime::classifier::test_support::{MockResponse, MockTransport};
use crate::runtime::provider::{ProviderRequestOptions, ProviderTransport};
use crate::runtime::tool_command::LocalToolCommandExecutor;

fn sse(event: &str, data: serde_json::Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

pub(crate) fn text_response(text: &str) -> Vec<u8> {
    agent_response(json!({"type": "text", "text": text}), "end_turn").body
}

fn agent_response(block: Value, stop_reason: &str) -> MockResponse {
    let body = [
        sse(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_sync",
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": "test-model",
                    "stop_reason": null,
                    "usage": {"input_tokens": 1, "output_tokens": 0}
                }
            }),
        ),
        sse(
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": block}),
        ),
        sse(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        sse(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop_reason},
                "usage": {"output_tokens": 1}
            }),
        ),
        sse("message_stop", json!({"type": "message_stop"})),
    ]
    .concat();
    MockResponse::new(200, body)
}

pub(super) fn sync_test_config(
    root: &Path,
    transport: Arc<dyn ProviderTransport>,
) -> SubagentConfig {
    SubagentConfig {
        provider: "anthropic".parse().expect("provider"),
        api: None,
        model: "test-model".to_owned(),
        api_key: "test-key".to_owned(),
        api_key_override: None,
        base_url_override: None,
        base_url: None,
        google_cloud_project: None,
        google_cloud_location: None,
        agent_user_dir: root.join("agents"),
        agent_project_dir: root.join("project-agents"),
        plugin_subagent_paths: Vec::new(),
        subagent_models: Default::default(),
        fork_messages: Default::default(),
        request_options: ProviderRequestOptions {
            http_transport: Some(transport),
            ..Default::default()
        },
        provider_overrides: Default::default(),
        codemode_mode: crate::runtime::CodeModeMode::On,
        codemode_inline_budget: None,
        tool_execution_mode: crate::runtime::ToolExecutionMode::Sequential,
        system_prompt: "test system prompt".to_owned(),
        origin: None,
        team: Default::default(),
        lifecycle: Default::default(),
        mcp: None,
        computer_use: None,
    }
}

// A prompt-cache route may be shared by peers. Provider conversation state
// (including a live socket) must always belong to just one child.
#[tokio::test]
async fn sibling_cache_routes_do_not_share_conversation_ids() -> Result<()> {
    use crate::runtime::provider::{ConfiguredProviderRuntime, ProviderKind};
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let workspace = ToolWorkspace::local(root)?;
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let transport = MockTransport::with_handler(|_| {
        let chunk = json!({"id":"answer","choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]});
        MockResponse::new(200, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
    });
    let mut config = sync_test_config(root, transport.clone());
    let models = crate::runtime::model_catalog::parse_provider_catalog(
        "fixture",
        json!({"models":[{
            "id":"test-model","api":"openai-completions","compat":{"promptCacheKeyMode":"enabled","sendSessionAffinityHeaders":true,"supportsTaskSiblingPromptCache":true}
        }]}),
    )?;
    config.provider = ProviderKind::with_runtime(
        None,
        ConfiguredProviderRuntime {
            id: "fixture".into(),
            name: None,
            base_url: Some("https://example.test/v1".into()),
            api_key: None,
            api: None,
            headers: Default::default(),
            auth_header: false,
            models,
        },
    );
    config.request_options.session_id = Some("parent".into());
    let permissions = SessionPermissions::from_axes(
        crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
        PermissionRules::empty(),
        false,
    );
    for agent in ["explorer", "explorer", "reviewer"] {
        let (_, failed) = super::run_subagents(
            &json!({"agent":agent,"task":"inspect","background":false,"isolation":"direct"}),
            root,
            &workspace,
            &executor,
            ChildPermission::inherit(&permissions),
            None,
            &mut HashSet::new(),
            &config,
            None,
            None,
            &CancellationToken::new(),
            &mut SubagentToolMetadata::default(),
        )
        .await?;
        assert!(!failed);
    }
    let key = |n| transport.request_body(n)["prompt_cache_key"].clone();
    assert_ne!(key(0), "parent");
    assert_eq!(key(0), key(1));
    assert_ne!(key(0), key(2));
    let session = |n| transport.request(n).headers["x-client-request-id"].clone();
    assert_ne!(session(0), session(1));
    assert_ne!(session(0), "parent");
    Ok(())
}

#[tokio::test]
async fn sync_planner_returns_a_text_plan_with_read_only_tools() {
    let plan =
        "Rehearse the migration in staging and verify that the backup restores the old settings.";
    let transport =
        MockTransport::with_responses(vec![MockResponse::new(200, text_response(plan))]);
    let directory = tempfile::tempdir().expect("temporary workspace");
    let root = directory.path();
    let workspace = ToolWorkspace::local(root).expect("tool workspace");
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let config = sync_test_config(root, transport.clone());
    let permissions = SessionPermissions::from_axes(
        crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
        PermissionRules::empty(),
        false,
    );
    let cancellation = CancellationToken::new();
    workspace.set_file_access(true, true);
    let result = super::run_subagents(
        &json!({"agent": "planner", "isolation": "direct", "task": "Plan a settings migration with rollback", "background": false}),
        root,
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut HashSet::new(),
        &config,
        None,
        None,
        &cancellation,
        &mut SubagentToolMetadata::default(),
    )
    .await
    .expect("sync planner");
    assert!(!result.1, "{}", result.0);
    assert!(result.0.contains(plan), "{}", result.0);
    assert!(!result.0.contains("Started background"), "{}", result.0);
    let request = transport.request_body(0);
    let tools = request["tools"].as_array().expect("planner tools");
    assert!(tools.iter().any(|tool| tool["name"] == "read"));
    for tool in tools {
        assert!(
            matches!(
                tool["name"].as_str(),
                Some("read" | "grep" | "find" | "ls" | "lsp" | "lsp_diagnostics")
            ),
            "unexpected planner tool: {tool}"
        );
    }

    // The planner may only read, but that must not carry over to its parent.
    let outside = tempfile::tempdir().expect("folder outside the workspace");
    write_file(
        &json!({"path": outside.path().join("plan.md"), "content": plan}),
        &workspace,
        &cancellation,
    )
    .await
    .expect("the parent still writes outside the workspace");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_batch_keeps_final_results_and_failures_after_reopen() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(root.join("notes.txt"), "facts from the tool call")?;
    let workspace = ToolWorkspace::local(root)?;
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let permissions = SessionPermissions::from_axes(
        crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
        PermissionRules::empty(),
        false,
    );
    let cancellation = CancellationToken::new();
    let store = root.join(".vanora/subagents/tasks.json");
    let config = sync_test_config(
        root,
        MockTransport::with_handler(|request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let messages = body["messages"].to_string();
            if messages.contains("call_notes") {
                assert!(messages.contains("facts from the tool call"), "{messages}");
                agent_response(json!({"type": "text", "text": " \n"}), "end_turn")
            } else if messages.contains("Inspect notes.txt") {
                agent_response(
                    json!({
                        "type": "tool_use", "id": "call_notes", "name": "read",
                        "input": {"path": "notes.txt"}
                    }),
                    "tool_use",
                )
            } else if messages.contains("Inspect runtime") {
                agent_response(
                    json!({"type": "text", "text": "partial response"}),
                    "refusal",
                )
            } else {
                assert!(messages.contains("Report findings"), "{messages}");
                agent_response(json!({"type": "text", "text": "[]"}), "end_turn")
            }
        }),
    );
    let run_tool = async |manager: &BackgroundSubagentManager, action: &str, input: Value| {
        run_task_tool(
            action,
            &input,
            root,
            &workspace,
            &executor,
            ChildPermission::inherit(&permissions),
            None,
            &mut HashSet::new(),
            &config,
            Some(manager),
            None,
            &cancellation,
        )
        .await
    };
    let (task_id, steps) = {
        let manager = BackgroundSubagentManager::with_persistence(store.clone());
        let started = run_tool(
            &manager,
            "start",
            json!({"tasks": [
                {"agent": "explorer", "isolation": "direct", "task": "Inspect notes.txt"},
                {"agent": "explorer", "isolation": "direct", "task": "Inspect runtime"},
                {"agent": "explorer", "isolation": "direct", "task": "Report findings", "schema": {"type": "array"}}
            ]}),
        )
        .await?;
        let task_id = started
            .details
            .as_ref()
            .and_then(|d| d["taskId"].as_str())
            .context("background run reference")?
            .to_owned();
        manager.wait(&task_id, &cancellation, None).await?;
        let result = run_tool(&manager, "result", json!({"taskId": task_id})).await?;
        assert!(
            result.content.contains("final assistant response")
                && result.content.contains("refused")
                && result.content.contains("[]"),
            "{}",
            result.content
        );
        let steps = result.details.context("batch results")?["steps"].clone();
        assert!(
            result.is_error && steps[0]["status"] == "failed",
            "{}",
            result.content
        );
        assert!(
            steps[0]["error"]
                .as_str()
                .is_some_and(|error| error.contains("final assistant response")),
            "{steps}"
        );
        assert_eq!(steps[1]["status"], "failed", "{steps}");
        assert!(
            steps[1]["error"]
                .as_str()
                .is_some_and(|error| error.contains("refused")),
            "{steps}"
        );
        assert_eq!(steps[2]["status"], "completed", "{steps}");
        assert_eq!(steps[2]["value"], json!([]));
        (task_id, steps)
    };

    let reopened = BackgroundSubagentManager::with_persistence(store);
    let result = run_tool(&reopened, "result", json!({"taskId": task_id})).await?;
    assert_eq!(
        result.details.context("reopened batch results")?["steps"],
        steps
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_member_has_its_own_message_stop_and_result() -> Result<()> {
    use crate::runtime::{ProviderHttpRequest, ProviderHttpResponse};
    use std::{future::Future, pin::Pin};
    use tokio::sync::Notify;

    struct PausedAgent {
        inner: Arc<MockTransport>,
        ready: Notify,
        proceed: Notify,
    }
    impl ProviderTransport for PausedAgent {
        fn send<'a>(
            &'a self,
            request: ProviderHttpRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>> {
            Box::pin(async move {
                let request_text = String::from_utf8_lossy(request.body.as_deref().unwrap());
                if request_text.contains("Inspect notes")
                    && !request_text.contains("Review the references too")
                {
                    self.ready.notify_one();
                    self.proceed.notified().await;
                }
                self.inner.send(request).await
            })
        }
    }
    let other_ready = Arc::new(Notify::new());
    let other_signal = other_ready.clone();
    let transport = Arc::new(PausedAgent {
        inner: MockTransport::with_handler(move |request| {
            let request_text = String::from_utf8_lossy(request.body.as_deref().unwrap());
            if request_text.contains("Inspect runtime") {
                other_signal.notify_one();
                MockResponse::stalled(200)
            } else if request_text.contains("Review the references too") {
                agent_response(
                    json!({"type":"text", "text":"references reviewed"}),
                    "end_turn",
                )
            } else {
                agent_response(json!({"type":"text", "text":"notes reviewed"}), "end_turn")
            }
        }),
        ready: Notify::new(),
        proceed: Notify::new(),
    });
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let workspace = ToolWorkspace::local(root)?;
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let config = sync_test_config(root, transport.clone());
    let permissions = SessionPermissions::from_axes(
        crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
        PermissionRules::empty(),
        false,
    );
    let manager = BackgroundSubagentManager::new();
    let cancellation = CancellationToken::new();
    let run_tool = async |action: &str, input: Value| {
        run_task_tool(
            action,
            &input,
            root,
            &workspace,
            &executor,
            ChildPermission::inherit(&permissions),
            None,
            &mut HashSet::new(),
            &config,
            Some(&manager),
            None,
            &cancellation,
        )
        .await
    };
    let started = run_tool(
        "start",
        json!({"tasks": [
            {"agent":"explorer", "isolation":"direct", "task":"Inspect notes"},
            {"agent":"explorer", "isolation":"direct", "task":"Inspect runtime"}
        ]}),
    )
    .await?;
    let task_id = started
        .details
        .as_ref()
        .and_then(|d| d["taskId"].as_str())
        .context("batch reference")?;
    tokio::join!(transport.ready.notified(), other_ready.notified());
    let running = run_tool("result", json!({"taskId": task_id})).await?;
    let steps = &running.details.as_ref().context("steps")?["steps"];
    let notes = steps[0]["agentRef"].as_str().context("notes reference")?;
    let runtime = steps[1]["agentRef"].as_str().context("runtime reference")?;
    assert!(
        !run_tool(
            "message",
            json!({"taskId":notes, "message":"Review the references too", "mode":"follow_up"})
        )
        .await?
        .is_error
    );
    run_tool("cancel", json!({"taskId":runtime})).await?;
    let stopped = manager
        .wait(runtime, &cancellation, None)
        .await?
        .context("runtime outcome")?;
    assert_eq!(stopped.status, BackgroundSubagentStatus::Cancelled);
    assert_eq!(
        manager.snapshot(notes)?.status,
        BackgroundSubagentStatus::Running
    );
    transport.proceed.notify_one();
    manager.wait(notes, &cancellation, None).await?;
    let result = run_tool("result", json!({"taskId": notes})).await?;
    assert!(
        !result.is_error && result.content.contains("references reviewed"),
        "{}",
        result.content
    );
    Ok(())
}

#[tokio::test]
async fn a_failed_batch_member_resumes_from_its_checkpoint_while_a_sibling_runs() -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    let sibling_ready = Arc::new(Notify::new());
    let sibling_signal = sibling_ready.clone();
    let retrying = Arc::new(AtomicBool::new(false));
    let retry_phase = retrying.clone();
    let transport = MockTransport::with_handler(move |request| {
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        let messages = body["messages"].as_array().unwrap();
        let conversation = serde_json::to_string(messages).unwrap();
        if conversation.contains("Inspect the runtime") {
            sibling_signal.notify_one();
            MockResponse::stalled(200)
        } else if conversation.contains("Review lane") {
            assert!(
                !retry_phase.load(Ordering::Relaxed),
                "a finished sibling was restarted"
            );
            agent_response(json!({"type":"text","text":"Review finished"}), "end_turn")
        } else if retry_phase.load(Ordering::Relaxed) {
            assert!(
                conversation.contains("evidence saved before failure"),
                "{conversation}"
            );
            // The saved conversation ran under the permissions of the first run.
            assert_eq!(
                conversation.matches("Permissions changed").count(),
                1,
                "{conversation}"
            );
            agent_response(
                json!({"type":"text", "text":"Recovered from saved evidence"}),
                "end_turn",
            )
        } else if messages.len() == 1 {
            agent_response(
                json!({"type":"tool_use", "id":"read_evidence", "name":"read", "input":{"path":"evidence.txt"}}),
                "tool_use",
            )
        } else {
            agent_response(json!({"type":"text", "text":" "}), "end_turn")
        }
    });
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(root.join("evidence.txt"), "evidence saved before failure")?;
    let workspace = ToolWorkspace::local(root)?;
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let config = sync_test_config(root, transport);
    // The user changes the session's permissions before the retry.
    let permissions = {
        use crate::runtime::permissions::PermissionPreset;
        [PermissionPreset::FullAccess, PermissionPreset::ReadOnly].map(|preset| {
            SessionPermissions::from_axes(preset.axes(), PermissionRules::empty(), false)
        })
    };
    let store = root.join("tasks.json");
    let manager = BackgroundSubagentManager::with_persistence(store.clone());
    let cancellation = CancellationToken::new();
    let run_tool = async |action: &str, input: Value| {
        run_task_tool(
            action,
            &input,
            root,
            &workspace,
            &executor,
            ChildPermission::inherit(&permissions[usize::from(retrying.load(Ordering::Relaxed))]),
            None,
            &mut HashSet::new(),
            &config,
            Some(&manager),
            None,
            &cancellation,
        )
        .await
    };
    let started = run_tool(
        "start",
        json!({"tasks":[
            {"agent":"explorer", "isolation":"direct", "task":"Review lane 1"},
            {"agent":"explorer", "isolation":"direct", "task":"Review lane 2"},
            {"agent":"explorer", "isolation":"direct", "task":"Review lane 3"},
            {"agent":"explorer", "isolation":"direct", "task":"Review lane 4"},
            {"agent":"explorer", "isolation":"direct", "task":"Read the evidence"},
            {"agent":"explorer", "isolation":"direct", "task":"Inspect the runtime"}
        ]}),
    )
    .await?;
    let dispatch = started.details.as_ref().context("dispatch details")?["taskId"]
        .as_str()
        .context("dispatch reference")?;
    sibling_ready.notified().await;
    let running = run_tool("result", json!({"taskId":dispatch})).await?;
    let steps = &running.details.as_ref().context("dispatch steps")?["steps"];
    let failed = steps[4]["agentRef"]
        .as_str()
        .context("failed subagent reference")?;
    let sibling = steps[5]["agentRef"].as_str().context("sibling reference")?;
    let before = manager
        .wait(failed, &cancellation, None)
        .await?
        .context("failed result")?;
    assert_eq!(before.status, BackgroundSubagentStatus::Failed);
    assert!(before.error.is_some());

    retrying.store(true, Ordering::Relaxed);
    let resumed = run_tool("start", json!({"resume":failed, "background":false})).await?;
    assert!(
        !resumed.is_error && resumed.content.contains("Recovered from saved evidence"),
        "{}",
        resumed.content
    );
    assert_eq!(
        manager.snapshot(sibling)?.status,
        BackgroundSubagentStatus::Running
    );
    assert!(
        run_tool("start", json!({"resume":failed, "background":false}))
            .await
            .is_err(),
        "resume of a completed subagent requires a follow-up"
    );

    run_tool("cancel", json!({"taskId":sibling})).await?;
    manager.wait(dispatch, &cancellation, None).await?;
    let reopened = BackgroundSubagentManager::with_persistence(store);
    assert_eq!(
        reopened.snapshot(failed)?.output.as_deref(),
        Some("Recovered from saved evidence")
    );
    assert_eq!(
        reopened.snapshot(sibling)?.status,
        BackgroundSubagentStatus::Cancelled
    );
    Ok(())
}

#[tokio::test]
async fn direct_agent_writes_to_an_approved_non_git_directory() {
    let backend = tempfile::tempdir().unwrap();
    let frontend = tempfile::tempdir().unwrap();
    let root = backend.path();
    let frontend = frontend.path().canonicalize().unwrap();
    let transport = MockTransport::with_responses(vec![
        agent_response(
            json!({
                "type": "tool_use", "id": "write_frontend", "name": "write",
                "input": {"path":"index.html", "content":"frontend"}
            }),
            "tool_use",
        ),
        agent_response(
            json!({"type":"text", "text":"frontend finished"}),
            "end_turn",
        ),
    ]);
    let workspace = ToolWorkspace::local(root).unwrap();
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let config = sync_test_config(root, transport.clone());
    let manager = BackgroundSubagentManager::new();
    let (interaction, mut requests) = InteractionClient::channel();
    let permission = || {
        ChildPermission::inherit(&SessionPermissions::new(
            crate::runtime::legacy_permission_preset(PermissionMode::Ask),
            PermissionRules::empty(),
            false,
        ))
    };
    let cancellation = CancellationToken::new();
    let mut grants = HashSet::new();
    let started = run_task_tool(
        "start",
        &json!({"agent":"worker","task":"Build the frontend","cwd":frontend,"isolation":"direct"}),
        root,
        &workspace,
        &executor,
        permission(),
        Some(&interaction),
        &mut grants,
        &config,
        Some(&manager),
        None,
        &cancellation,
    )
    .await
    .unwrap();
    let id = started.details.as_ref().unwrap()["taskId"]
        .as_str()
        .unwrap();
    let request = loop {
        if let crate::runtime::interaction::InteractionEvent::Request(request) =
            requests.recv().await.unwrap()
        {
            break request;
        }
    };
    assert!(matches!(
        request.kind(),
        InteractionKind::Permission { tool_name, input, .. }
          if tool_name == "workflow_directory" && input["path"] == json!(frontend)
    ));
    assert!(!frontend.join("index.html").exists());
    request
        .respond(InteractionResponse::Permission(
            PermissionDecision::AllowOnce,
        ))
        .unwrap();

    let settled = manager
        .wait(id, &cancellation, Some(Duration::from_secs(5)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        settled.status,
        BackgroundSubagentStatus::Completed,
        "{settled:?}"
    );
    assert_eq!(
        fs::read_to_string(frontend.join("index.html")).unwrap(),
        "frontend"
    );
    assert!(!root.join("index.html").exists());
    // The child is told the directory its own tools use, not the parent's.
    let system = transport.request_body(0)["system"].clone();
    let system = system
        .as_str()
        .or_else(|| system[0]["text"].as_str())
        .expect("child system prompt");
    let directory = dunce::simplified(&frontend).display();
    assert!(
        system.contains(&format!("\n- Working directory: {directory}\n")),
        "{system}"
    );
}

/// A tool that does not return after its cancellation would keep the child
/// running for good, and with it the parent that waits for the child.
#[tokio::test(start_paused = true)]
async fn a_child_that_ignores_its_cancellation_is_ended() {
    use crate::runtime::tool_command::{
        ToolCommandFuture, ToolCommandOutput, ToolCommandRequest, ToolCommandSessionSnapshot,
        ToolCommandSessionStart, ToolCommandSessionStatus,
    };

    /// Its command neither ends nor can be terminated.
    #[derive(Clone, Default)]
    struct StuckExecutor(Arc<tokio::sync::Notify>);

    impl ToolCommandExecutor for StuckExecutor {
        fn for_workflow_step(
            &self,
            _root: &Path,
            _mode: crate::runtime::SandboxMode,
        ) -> Result<Arc<dyn ToolCommandExecutor>> {
            Ok(Arc::new(self.clone()))
        }

        fn execute(
            &self,
            _request: ToolCommandRequest,
        ) -> ToolCommandFuture<'_, ToolCommandOutput> {
            Box::pin(std::future::pending())
        }

        fn start_session(
            &self,
            _request: ToolCommandSessionStart,
        ) -> ToolCommandFuture<'_, ToolCommandSessionSnapshot> {
            Box::pin(async {
                self.0.notify_one();
                Ok(ToolCommandSessionSnapshot {
                    id: "stuck".to_owned(),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    combined_output: None,
                    combined_output_text: None,
                    stdout_truncated_bytes: 0,
                    stderr_truncated_bytes: 0,
                    status: ToolCommandSessionStatus::Running,
                    timed_out: false,
                })
            })
        }

        fn read_session<'a>(
            &'a self,
            _id: &'a str,
            _wait: Duration,
        ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
            Box::pin(std::future::pending())
        }

        fn terminate_session<'a>(
            &'a self,
            _id: &'a str,
        ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
            Box::pin(std::future::pending())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let transport = MockTransport::with_responses(vec![agent_response(
        json!({"type": "tool_use", "id": "hang", "name": "bash", "input": {"command": "hang"}}),
        "tool_use",
    )]);
    let stuck = StuckExecutor::default();
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(stuck.clone());
    let manager = BackgroundSubagentManager::new();
    let cancellation = CancellationToken::new();
    let permissions = SessionPermissions::from_axes(
        crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
        PermissionRules::empty(),
        false,
    );
    let mut grants = HashSet::new();
    let input =
        json!({"agent": "worker", "task": "work", "isolation": "direct", "background": false});
    let workspace = ToolWorkspace::local(root).unwrap();
    let config = sync_test_config(root, transport);
    let run = run_task_tool(
        "start",
        &input,
        root,
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut grants,
        &config,
        Some(&manager),
        None,
        &cancellation,
    );
    let (result, ()) = tokio::join!(run, async {
        stuck.0.notified().await;
        cancellation.cancel();
    });

    let result = result.expect("the parent gets a result");
    assert!(result.is_error, "{}", result.content);
    assert_eq!(result.details.unwrap()["status"], "cancelled");
    assert_eq!(manager.active_count(), 0);
}

#[tokio::test]
async fn default_background_subagent_retains_background_approval_channel() {
    use std::process::Command;

    let build = std::env::current_exe().unwrap();
    let target = build.parent().unwrap().parent().unwrap();
    if dunce::canonicalize(target)
        .unwrap()
        .starts_with(dunce::canonicalize(std::env::temp_dir()).unwrap())
    {
        return;
    }
    let fixture = tempfile::tempdir_in(target).unwrap();
    let root = fixture.path().join("repo");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("seed.txt"), "seed\n").unwrap();
    for args in [
        &["init"][..],
        &["add", "seed.txt"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "init",
        ][..],
    ] {
        let status = Command::new("git")
            .current_dir(&root)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let root = root.canonicalize().unwrap();
    let transport = MockTransport::with_responses(vec![
        agent_response(
            json!({
                "type": "tool_use",
                "id": "run_bash",
                "name": "bash",
                "input": {
                    "command": "printf 'approved-from-background'",
                    "sandboxPermissions": "require_escalated",
                    "justification": "test background worker approval"
                }
            }),
            "tool_use",
        ),
        agent_response(json!({"type": "text", "text": "bash finished"}), "end_turn"),
    ]);
    let workspace = ToolWorkspace::local(&root).unwrap();
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let mut config = sync_test_config(&root, transport);
    config.agent_user_dir = fixture.path().join("data/agents");
    let manager = BackgroundSubagentManager::new();
    let queue = AgentQueueHandle::new_detached();
    queue.enable_background_input();
    let (interaction, mut requests) = InteractionClient::channel();
    let permission = || {
        ChildPermission::inherit(&SessionPermissions::new(
            crate::runtime::legacy_permission_preset(PermissionMode::Ask),
            PermissionRules::empty(),
            false,
        ))
    };
    let cancellation = CancellationToken::new();
    let mut grants = HashSet::new();
    let started = run_task_tool(
        "start",
        &json!({"agent": "worker", "isolation": "direct", "task": "Write approved.txt"}),
        &root,
        &workspace,
        &executor,
        permission(),
        Some(&interaction),
        &mut grants,
        &config,
        Some(&manager),
        Some(&queue),
        &cancellation,
    )
    .await
    .unwrap();
    let id = started.details.as_ref().unwrap()["taskId"]
        .as_str()
        .unwrap();
    let request = loop {
        if let crate::runtime::interaction::InteractionEvent::Request(request) =
            requests.recv().await.unwrap()
        {
            break request;
        }
    };
    assert!(
        request.is_background(),
        "background subagent approval must be tagged is_background()"
    );
    request
        .respond(InteractionResponse::Permission(
            PermissionDecision::AllowOnce,
        ))
        .unwrap();
    let completion = queue.next_background_input().await;
    let input = completion
        .into_model_input(None, |_| None)
        .expect("subagent completion input");
    assert!(input.text.contains("bash finished"), "{}", input.text);
    let settled = manager.snapshot(id).unwrap();
    assert_eq!(settled.status, BackgroundSubagentStatus::Completed);
    assert_eq!(settled.steps[0].output.as_deref(), Some("bash finished"));
}

#[tokio::test]
async fn builtin_explorer_follows_cwd_in_a_non_git_directory_without_explicit_isolation() {
    let root_dir = tempfile::tempdir().unwrap();
    let target_dir = tempfile::tempdir().unwrap();
    let root = root_dir.path();
    let target = target_dir.path().canonicalize().unwrap();
    fs::write(target.join("notes.txt"), "explorer target content").unwrap();
    let transport = MockTransport::with_responses(vec![
        agent_response(
            json!({
                "type": "tool_use", "id": "read_notes", "name": "read",
                "input": {"path": "notes.txt"}
            }),
            "tool_use",
        ),
        agent_response(
            json!({"type": "text", "text": "found explorer target content"}),
            "end_turn",
        ),
    ]);
    let workspace = ToolWorkspace::local(root).unwrap();
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let config = sync_test_config(root, transport);
    let cancellation = CancellationToken::new();
    let result = super::run_subagents(
        &json!({"agent": "explorer", "isolation": "direct", "task": "Read notes.txt", "cwd": target, "background": false}),
        root,
        &workspace,
        &executor,
        super::ChildPermission {
            axes: crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
            rules: PermissionRules::empty(),
            mcp_origins: Default::default(),
            approval_lifetime: CancellationToken::new(),
            web_search: SearchSession::default(),
            action_review: ActionReview::default(),
            multi_user_privacy: false,
            requestable_sandbox: None,
            read_only_subagents_only: false,
            workflow: None,
            on_task_started: None,
        },
        None,
        &mut HashSet::new(),
        &config,
        None,
        None,
        &cancellation,
        &mut SubagentToolMetadata::default(),
    )
    .await
    .expect("explorer in non-git cwd");
    assert!(!result.1, "{}", result.0);
    assert!(
        result.0.contains("found explorer target content"),
        "{}",
        result.0
    );
}

#[tokio::test]
async fn foreground_subagent_cancelled_by_esc_resumes_conversation_and_worktree() {
    use std::process::Command;
    use std::sync::Mutex;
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
        "user.name=Resume Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--quiet",
        "-m",
        "initial seed",
    ]);

    let turn2_started = Arc::new(Notify::new());
    let turn2_notify = Arc::clone(&turn2_started);
    let pass1_transport = MockTransport::with_handler(move |request| {
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        let messages = body["messages"].as_array().unwrap();
        if messages.len() == 1 {
            agent_response(
                json!({
                    "type": "tool_use",
                    "id": "write_work_1",
                    "name": "write",
                    "input": {"path": "work.txt", "content": "from-pass-1\n"}
                }),
                "tool_use",
            )
        } else {
            turn2_notify.notify_one();
            MockResponse::stalled(200)
        }
    });

    let workspace = ToolWorkspace::local(&repo).unwrap();
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let mut config = sync_test_config(&repo, pass1_transport);
    config.agent_user_dir = fixture.path().join("data/agents");
    let manager = BackgroundSubagentManager::with_persistence(fixture.path().join("tasks.json"));
    let permission = || ChildPermission {
        axes: crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
        rules: PermissionRules::empty(),
        mcp_origins: Default::default(),
        approval_lifetime: CancellationToken::new(),
        web_search: SearchSession::default(),
        action_review: ActionReview::default(),
        multi_user_privacy: false,
        requestable_sandbox: None,
        read_only_subagents_only: false,
        workflow: None,
        on_task_started: None,
    };

    let cancellation = CancellationToken::new();
    let cancel_trigger = cancellation.clone();
    let cancel_task = tokio::spawn(async move {
        turn2_started.notified().await;
        cancel_trigger.cancel();
    });
    let mut grants = HashSet::new();
    let cancelled = run_task_tool(
        "start",
        &json!({
            "agent": "worker",
            "isolation": "worktree",
            "task": "Write work.txt and finish it",
            "background": false
        }),
        &repo,
        &workspace,
        &executor,
        permission(),
        None,
        &mut grants,
        &config,
        Some(&manager),
        None,
        &cancellation,
    )
    .await
    .expect("cancelled foreground agent settles");
    cancel_task.await.unwrap();

    assert!(cancelled.is_error, "{}", cancelled.content);
    let details = cancelled.details.as_ref().expect("cancelled details");
    let task_id = details["taskId"]
        .as_str()
        .expect("cancelled taskId")
        .to_owned();
    assert_eq!(details["status"], "cancelled");
    assert!(
        cancelled
            .content
            .contains(&format!("resume: \"{task_id}\"")),
        "{}",
        cancelled.content
    );
    assert!(
        !repo.join("work.txt").exists(),
        "parent repo must stay clean"
    );

    let seen_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_clone = Arc::clone(&seen_requests);
    let pass2_transport = MockTransport::with_handler(move |request| {
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        let messages = body["messages"].as_array().unwrap().clone();
        let call_index = {
            let mut seen = seen_clone.lock().unwrap();
            seen.push(Value::Array(messages.clone()));
            seen.len()
        };
        match call_index {
            1 => agent_response(
                json!({
                    "type": "tool_use",
                    "id": "read_work_resumed",
                    "name": "read",
                    "input": {"path": "work.txt"}
                }),
                "tool_use",
            ),
            2 => {
                let read_result = messages.last().unwrap().to_string();
                assert!(
                    read_result.contains("from-pass-1"),
                    "reopened worktree should preserve pass-1 file: {read_result}"
                );
                agent_response(
                    json!({
                        "type": "tool_use",
                        "id": "commit_resumed",
                        "name": "bash",
                        "input": {
                            "command": "printf 'from-pass-2\\n' > work2.txt && git add work.txt work2.txt && git -c user.name='Resume Test' -c user.email='test@example.invalid' -c commit.gpgsign=false commit -m 'resumed worktree commit'"
                        }
                    }),
                    "tool_use",
                )
            }
            _ => {
                let last = messages.last().unwrap().to_string();
                if let Some(id) = last
                    .split("Process running with session ID ")
                    .nth(1)
                    .and_then(|rest| rest.split(['\\', '\n', '"']).next())
                {
                    return agent_response(
                        json!({
                            "type": "tool_use",
                            "id": format!("wait_commit_{call_index}"),
                            "name": "write_stdin",
                            "input": {"sessionId": id, "yieldMs": 2000}
                        }),
                        "tool_use",
                    );
                }
                assert!(
                    last.contains("resumed worktree commit"),
                    "commit inside reopened worktree should succeed: {last}"
                );
                agent_response(
                    json!({"type": "text", "text": "resumed-all-done"}),
                    "end_turn",
                )
            }
        }
    });
    config.request_options.http_transport = Some(pass2_transport);

    let resumed = run_task_tool(
        "start",
        &json!({"resume": task_id, "background": false}),
        &repo,
        &workspace,
        &executor,
        permission(),
        None,
        &mut grants,
        &config,
        Some(&manager),
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("resumed foreground agent completes");

    assert!(!resumed.is_error, "{}", resumed.content);
    assert_eq!(
        resumed.details.as_ref().unwrap()["taskId"],
        json!(task_id),
        "resume should keep the original taskId"
    );
    assert!(
        resumed.content.contains("resumed-all-done"),
        "{}",
        resumed.content
    );
    assert!(resumed.content.contains("work.txt"), "{}", resumed.content);
    assert!(resumed.content.contains("work2.txt"), "{}", resumed.content);
    assert!(
        !resumed.content.contains("fast-forward"),
        "resetting delivery ref to lastChildTip should avoid non-fast-forward errors: {}",
        resumed.content
    );

    let first_resumed_messages = seen_requests.lock().unwrap()[0].clone();
    let first_resumed_text = first_resumed_messages.to_string();
    assert!(
        first_resumed_messages.as_array().unwrap().len() >= 3,
        "resumed turn must carry prior conversation messages: {first_resumed_text}"
    );
    assert!(
        first_resumed_text.contains("write_work_1"),
        "resumed turn must retain pass-1 tool_use/tool_result history: {first_resumed_text}"
    );
    assert_eq!(
        manager.snapshot(&task_id).unwrap().status,
        BackgroundSubagentStatus::Completed
    );
    assert!(!repo.join("work.txt").exists());
    // The cancelled child kept its worktree for this resume. A completed one
    // leaves its branch.
    let saved = manager.recovery_checkpoint(&task_id).unwrap();
    let containers = saved.worktree_containers().collect::<Vec<_>>();
    assert_eq!(containers.len(), 1);
    assert!(!containers[0].join("worktree").exists());
    let branch = format!(
        "refs/heads/vanora/subagent/{}",
        containers[0].file_name().unwrap().to_str().unwrap()
    );
    git(&["cat-file", "-e", &format!("{branch}:work2.txt")]);
}

#[tokio::test]
async fn chain_subagent_cancelled_midway_skips_completed_step_on_resume() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let step1_started = Arc::new(Notify::new());
    let step1_notify = Arc::clone(&step1_started);
    let pass1_transport = MockTransport::with_handler(move |request| {
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        let first_prompt = body["messages"][0]["content"].to_string();
        if first_prompt.contains("Collect facts") {
            agent_response(
                json!({"type": "text", "text": "step-zero-facts"}),
                "end_turn",
            )
        } else {
            assert!(
                first_prompt.contains("step-zero-facts"),
                "step 1 must receive step 0 output: {first_prompt}"
            );
            step1_notify.notify_one();
            MockResponse::stalled(200)
        }
    });

    let workspace = ToolWorkspace::local(root).unwrap();
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let mut config = sync_test_config(root, pass1_transport);
    let manager = BackgroundSubagentManager::new();
    let permission = || ChildPermission {
        axes: crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
        rules: PermissionRules::empty(),
        mcp_origins: Default::default(),
        approval_lifetime: CancellationToken::new(),
        web_search: SearchSession::default(),
        action_review: ActionReview::default(),
        multi_user_privacy: false,
        requestable_sandbox: None,
        read_only_subagents_only: false,
        workflow: None,
        on_task_started: None,
    };

    let cancellation = CancellationToken::new();
    let cancel_trigger = cancellation.clone();
    let cancel_task = tokio::spawn(async move {
        step1_started.notified().await;
        cancel_trigger.cancel();
    });
    let mut grants = HashSet::new();
    let cancelled = run_task_tool(
        "start",
        &json!({
            "chain": [
                {"agent": "explorer", "isolation": "direct", "task": "Collect facts"},
                {"agent": "explorer", "isolation": "direct", "task": "Summarize: {previous}"}
            ],
            "background": false
        }),
        root,
        &workspace,
        &executor,
        permission(),
        None,
        &mut grants,
        &config,
        Some(&manager),
        None,
        &cancellation,
    )
    .await
    .expect("cancelled chain settles");
    cancel_task.await.unwrap();

    assert!(cancelled.is_error, "{}", cancelled.content);
    let task_id = cancelled.details.as_ref().unwrap()["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(cancelled.details.as_ref().unwrap()["status"], "cancelled");

    let resumed_calls = Arc::new(AtomicUsize::new(0));
    let calls_counter = Arc::clone(&resumed_calls);
    let pass2_transport = MockTransport::with_handler(move |request| {
        calls_counter.fetch_add(1, Ordering::SeqCst);
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        let messages = body["messages"].to_string();
        assert!(
            !messages.contains("Collect facts"),
            "completed step 0 must not be re-executed on resume: {messages}"
        );
        assert!(
            messages.contains("step-zero-facts"),
            "resumed step 1 must preserve step 0 output: {messages}"
        );
        agent_response(
            json!({"type": "text", "text": "step-one-summary"}),
            "end_turn",
        )
    });
    config.request_options.http_transport = Some(pass2_transport);

    let resumed = run_task_tool(
        "start",
        &json!({"resume": task_id, "background": false}),
        root,
        &workspace,
        &executor,
        permission(),
        None,
        &mut grants,
        &config,
        Some(&manager),
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("resumed chain completes");

    assert!(!resumed.is_error, "{}", resumed.content);
    assert_eq!(resumed.details.as_ref().unwrap()["taskId"], json!(task_id));
    assert_eq!(
        resumed_calls.load(Ordering::SeqCst),
        1,
        "only the incomplete step should invoke the provider"
    );
    assert!(
        resumed.content.contains("step-zero-facts"),
        "{}",
        resumed.content
    );
    assert!(
        resumed.content.contains("step-one-summary"),
        "{}",
        resumed.content
    );
    assert_eq!(
        manager.snapshot(&task_id).unwrap().status,
        BackgroundSubagentStatus::Completed
    );
}

#[tokio::test]
async fn interrupted_subagent_restored_after_restart_resumes_with_sanitized_tool_call() {
    use std::sync::Mutex;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let tasks_path = root.join(".vanora/subagents/tasks.json");

    let task_id = {
        let manager = BackgroundSubagentManager::with_persistence(tasks_path.clone());
        let spec = crate::runtime::subagent_runtime::BackgroundSubagentStart {
            kind: crate::runtime::subagent_runtime::BackgroundSubagentKind::Single,
            tasks: vec![
                crate::runtime::subagent_runtime::BackgroundSubagentTaskSpec {
                    agent: "explorer".to_owned(),
                    prompt: "Inspect notes.txt".to_owned(),
                    cwd: None,
                    isolation: None,
                    owns: Vec::new(),
                    context: crate::runtime::SubagentContext::Fresh,
                    schema: None,
                    model: Some("test-model".to_owned()),
                    model_source: Some("parent".to_owned()),
                },
            ],
            parent_session_id: None,
            origin: None,
            report_due: false,
        };
        let registration = manager.begin_run(spec, true).unwrap();
        let id = registration.run.task_id().to_owned();
        let step = registration.run.step(0);
        step.started();
        step.record_message(&crate::runtime::model::Message::User(
            "Inspect notes.txt".to_owned(),
        ));
        step.record_message(&crate::runtime::model::Message::Assistant {
            text: "Reading notes.txt".to_owned(),
            tool_calls: vec![crate::runtime::model::ToolCall {
                id: "call_crash_1".to_owned(),
                name: "read".to_owned(),
                input: json!({"path": "notes.txt"}),
                arguments_error: None,
            }],
            usage: None,
            stop_reason: Some("toolUse".to_owned()),
            response_id: None,
            replay: None,
        });
        // Drop without settling to simulate a hard process exit mid-tool-call.
        id
    };

    let restored_manager = BackgroundSubagentManager::with_persistence(tasks_path);
    assert_eq!(
        restored_manager.snapshot(&task_id).unwrap().status,
        BackgroundSubagentStatus::Interrupted
    );

    let seen_body = Arc::new(Mutex::new(None::<Value>));
    let seen_clone = Arc::clone(&seen_body);
    let transport = MockTransport::with_handler(move |request| {
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        *seen_clone.lock().unwrap() = Some(body);
        agent_response(
            json!({"type": "text", "text": "recovered-after-restart"}),
            "end_turn",
        )
    });
    let workspace = ToolWorkspace::local(root).unwrap();
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let config = sync_test_config(root, transport);
    let permission = ChildPermission {
        axes: crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
        rules: PermissionRules::empty(),
        mcp_origins: Default::default(),
        approval_lifetime: CancellationToken::new(),
        web_search: SearchSession::default(),
        action_review: ActionReview::default(),
        multi_user_privacy: false,
        requestable_sandbox: None,
        read_only_subagents_only: false,
        workflow: None,
        on_task_started: None,
    };
    let mut grants = HashSet::new();
    let resumed = run_task_tool(
        "start",
        &json!({"resume": task_id, "background": false}),
        root,
        &workspace,
        &executor,
        permission,
        None,
        &mut grants,
        &config,
        Some(&restored_manager),
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("restored interrupted subagent resumes cleanly");

    assert!(!resumed.is_error, "{}", resumed.content);
    assert!(
        resumed.content.contains("recovered-after-restart"),
        "{}",
        resumed.content
    );
    let body = seen_body
        .lock()
        .unwrap()
        .clone()
        .expect("provider request sent");
    let serialized = body["messages"].to_string();
    assert!(
        serialized.contains("call_crash_1"),
        "prior tool call should be preserved: {serialized}"
    );
    assert!(
        serialized.contains("\"type\":\"tool_result\"")
            && serialized.contains("\"tool_use_id\":\"call_crash_1\""),
        "orphan tool_use must receive a synthetic tool_result: {serialized}"
    );
    assert_eq!(
        restored_manager.snapshot(&task_id).unwrap().status,
        BackgroundSubagentStatus::Completed
    );
}

#[tokio::test]
async fn subagent_owns_injects_owned_paths_and_emits_non_blocking_overlap_warning() {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();
    let seen_systems = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_systems);
    let transport = MockTransport::with_handler(move |request| {
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        if let Some(system) = body.get("system") {
            seen_clone.lock().unwrap().push(system.to_string());
        }
        agent_response(json!({"type": "text", "text": "done-ok"}), "end_turn")
    });
    let workspace = ToolWorkspace::local(root).unwrap();
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let config = sync_test_config(root, transport);
    let manager = BackgroundSubagentManager::new();
    let permission = ChildPermission {
        axes: crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
        rules: PermissionRules::empty(),
        mcp_origins: Default::default(),
        approval_lifetime: CancellationToken::new(),
        web_search: SearchSession::default(),
        action_review: ActionReview::default(),
        multi_user_privacy: false,
        requestable_sandbox: None,
        read_only_subagents_only: false,
        workflow: None,
        on_task_started: None,
    };
    let mut grants = HashSet::new();

    // Foreground parallel invocation with overlapping owns succeeds and appends warning,
    // while injecting `<owned_paths>` into the child system prompt.
    let foreground = run_task_tool(
        "start",
        &json!({
            "background": false,
            "tasks": [
                {"agent": "explorer", "isolation": "direct", "task": "check a", "owns": ["crates/a"]},
                {"agent": "explorer", "isolation": "direct", "task": "check b", "owns": ["crates/a/src/lib.rs"]}
            ]
        }),
        root,
        &workspace,
        &executor,
        permission.clone(),
        None,
        &mut grants,
        &config,
        Some(&manager),
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("foreground parallel run should not be blocked by overlapping owns");
    assert!(!foreground.is_error, "{}", foreground.content);
    assert!(
        foreground.content.contains("done-ok"),
        "{}",
        foreground.content
    );
    assert!(
        foreground
            .content
            .contains("Warning: overlapping owns paths:"),
        "{}",
        foreground.content
    );
    let systems = seen_systems.lock().unwrap().clone();
    assert!(
        systems
            .iter()
            .any(|system| system.contains("<owned_paths>") && system.contains("crates/a")),
        "child system prompt should include <owned_paths>: {systems:?}"
    );

    // Background invocation overlapping an already-running task emits warning in receipt.
    let active = manager
        .begin_run(
            crate::runtime::subagent_runtime::BackgroundSubagentStart {
                kind: crate::runtime::subagent_runtime::BackgroundSubagentKind::Single,
                tasks: vec![
                    crate::runtime::subagent_runtime::BackgroundSubagentTaskSpec {
                        agent: "explorer".to_owned(),
                        prompt: "hold crates/shared".to_owned(),
                        cwd: None,
                        isolation: None,
                        owns: vec!["crates/shared".to_owned()],
                        context: crate::runtime::SubagentContext::Fresh,
                        model: None,
                        model_source: None,
                        schema: None,
                    },
                ],
                parent_session_id: None,
                origin: None,
                report_due: false,
            },
            false,
        )
        .expect("active running task");
    let background = run_task_tool(
        "start",
        &json!({
            "background": true,
            "agent": "explorer",
            "isolation": "direct",
            "task": "check shared",
            "owns": ["crates/shared/src/lib.rs"]
        }),
        root,
        &workspace,
        &executor,
        permission,
        None,
        &mut grants,
        &config,
        Some(&manager),
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("background run should not be blocked by overlapping owns");
    assert!(!background.is_error, "{}", background.content);
    assert!(
        background
            .content
            .contains("Warning: overlapping owns paths:")
            && background.content.contains(active.run.task_id()),
        "{}",
        background.content
    );
    drop(active);
}

#[tokio::test]
async fn general_and_custom_full_capability_roles_run_directly_and_require_explicit_role_and_isolation()
 {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let transport = MockTransport::with_responses(vec![
        agent_response(
            json!({
                "type": "tool_use",
                "id": "write_manifest",
                "name": "write",
                "input": {"path": "dist/artifact.txt", "content": "artifact-manifest\n"}
            }),
            "tool_use",
        ),
        agent_response(
            json!({
                "type": "tool_use",
                "id": "package_shell",
                "name": "bash",
                "input": {"command": "printf 'packaged-ok' > dist/installer.bin"}
            }),
            "tool_use",
        ),
        agent_response(
            json!({"type": "text", "text": "packaging verified in place"}),
            "end_turn",
        ),
        agent_response(
            json!({"type": "text", "text": "custom workflow completed"}),
            "end_turn",
        ),
    ]);
    let workspace = ToolWorkspace::local(root).unwrap();
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let config = sync_test_config(root, transport.clone());
    fs::create_dir_all(&config.agent_user_dir).unwrap();
    fs::write(
        config.agent_user_dir.join("release-flow.md"),
        "---\nname: release-flow\ndescription: Run the team release packaging and verification SOP.\n---\nFollow the release checklist step by step.\n",
    )
    .unwrap();
    let manager = BackgroundSubagentManager::new();
    let permissions = SessionPermissions::from_axes(
        crate::runtime::permissions::PermissionPreset::FullAccess.axes(),
        PermissionRules::empty(),
        false,
    );
    let mut grants = HashSet::new();

    // Omitting `agent` is rejected because callers must explicitly select a
    // peer role from `<available_subagents>`.
    let Err(missing_agent) = run_task_tool(
        "start",
        &json!({
            "task": "Package the installer without choosing a role",
            "isolation": "direct",
            "background": false
        }),
        root,
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut grants,
        &config,
        Some(&manager),
        None,
        &CancellationToken::new(),
    )
    .await
    else {
        panic!("omitting agent must be rejected");
    };
    assert!(
        missing_agent
            .to_string()
            .contains("missing required field `agent`"),
        "{missing_agent:#}"
    );

    // Omitting `isolation` is rejected because callers must explicitly choose
    // `direct` or `worktree` on every task.
    let Err(missing_iso) = run_task_tool(
        "start",
        &json!({
            "agent": "general",
            "task": "Package the installer without choosing isolation",
            "background": false
        }),
        root,
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut grants,
        &config,
        Some(&manager),
        None,
        &CancellationToken::new(),
    )
    .await
    else {
        panic!("omitting isolation must be rejected");
    };
    assert!(
        missing_iso
            .to_string()
            .contains("missing required field `isolation`"),
        "{missing_iso:#}"
    );

    // Explicit `agent: "general"` with `isolation: "direct"` runs directly in a
    // plain non-Git folder with full writable/shell/general-purpose tools and
    // keeps build/package outputs on disk.
    let result = run_task_tool(
        "start",
        &json!({
            "agent": "general",
            "task": "Package the installer and verify the output",
            "isolation": "direct",
            "background": false
        }),
        root,
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut grants,
        &config,
        Some(&manager),
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("general peer role completes in non-Git workspace");

    assert!(!result.is_error, "{}", result.content);
    assert!(
        result.content.contains("packaging verified in place"),
        "{}",
        result.content
    );
    assert_eq!(
        fs::read_to_string(root.join("dist/artifact.txt")).unwrap(),
        "artifact-manifest\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("dist/installer.bin")).unwrap(),
        "packaged-ok"
    );
    let request = transport.request_body(0);
    let general_system = request["system"].to_string();
    assert!(
        !general_system.contains("Only use tools from your definition's allowed tool set."),
        "unrestricted general role should not get allowed-tool-set restriction: {general_system}"
    );
    let tools = request["tools"]
        .as_array()
        .expect("child tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect::<HashSet<_>>();
    for required in [
        "read",
        "write",
        "edit",
        "bash",
        "write_stdin",
        "web_fetch",
        "codemode",
        "ask",
        "todo",
    ] {
        assert!(
            tools.contains(required),
            "general subagent missing {required}: {tools:?}"
        );
    }
    assert!(
        !tools.contains("agent") && !tools.contains("workflow"),
        "child must not expose parent-only orchestration tools: {tools:?}"
    );

    // A full-capability custom workflow role (`tools = []`) also inherits full
    // tools, injects its custom workflow instructions, and avoids the
    // tool-restriction warning.
    let custom_result = run_task_tool(
        "start",
        &json!({
            "agent": "release-flow",
            "task": "Run the release checklist",
            "isolation": "direct",
            "background": false
        }),
        root,
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut grants,
        &config,
        Some(&manager),
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("custom workflow role completes");
    assert!(!custom_result.is_error, "{}", custom_result.content);
    let custom_request = transport.request_body(3);
    let custom_system = custom_request["system"].to_string();
    assert!(
        custom_system.contains("Follow the release checklist step by step."),
        "{custom_system}"
    );
    assert!(
        !custom_system.contains("Only use tools from your definition's allowed tool set."),
        "unrestricted custom workflow role should not get allowed-tool-set restriction: {custom_system}"
    );
    let custom_tools = custom_request["tools"]
        .as_array()
        .expect("custom child tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect::<HashSet<_>>();
    assert!(custom_tools.contains("bash") && custom_tools.contains("web_fetch"));
}
