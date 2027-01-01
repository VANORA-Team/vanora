//! The Durable agent tool backend driven through the real Harness, GenerationTask,
//! and ToolTask. Generation is scripted; tool execution is Vanora's real
//! dispatcher, so these tests cover the actual `tools::execute` call chain,
//! permission gating, and result replay after a restart.

use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use vanora_core::runtime::storage::durable::{
    DurableToolCall, DurableToolContext, EntryDraft, EntryHead, GenerationEngine, GenerationFuture,
    GenerationRequest, GenerationStep, GenerationTask, Harness, ROOT_CONVERSATION_ID,
    SubmissionCreate, SubmissionKind, TaskOutcome, TaskRegistry, TaskState, ToolTask,
};
use vanora_core::runtime::{
    McpConfig, PermissionMode, ProviderApi, ProviderKind, ProviderRequestOptions, RunConfig,
    ThinkingSelection, ToolExecutionMode, VanoraSettings,
    durable_agent::{DurableAgentBackend, user_entry},
    permissions::{ApprovalPolicy, SandboxMode},
};

const RESTART_LIMIT: u32 = 5;

fn run_config(tool_dir: &Path, permission_mode: PermissionMode) -> RunConfig {
    RunConfig {
        provider: "openai".parse::<ProviderKind>().expect("openai provider"),
        api: Some(ProviderApi::OpenAiResponses),
        model: "test-model".to_owned(),
        api_key: String::new(),
        api_key_override: None,
        base_url_override: None,
        base_url: None,
        google_cloud_project: None,
        google_cloud_location: None,
        tool_dir: tool_dir.to_path_buf(),
        workspace_trusted: true,
        no_context_files: true,
        system_prompt: None,
        append_system_prompt: Vec::new(),
        agent_user_dir: tool_dir.join("agents"),
        agent_project_dir: tool_dir.join(".vanora/agents"),
        request_options: ProviderRequestOptions::default(),
        thinking_selection: ThinkingSelection::Unspecified,
        permission_mode,
        permission_preset: None,
        sandbox_mode: None,
        approval_policy: None,
        auto_review: None,
        tool_execution_mode: ToolExecutionMode::Sequential,
        mcp: McpConfig::default(),
        scoped_models: Vec::new(),
        auto_resize_images: true,
        project: None,
    }
}

fn registry(engine: Arc<dyn GenerationEngine>, backend: &DurableAgentBackend) -> TaskRegistry {
    let mut registry = TaskRegistry::default();
    registry
        .register(GenerationTask::new(engine))
        .expect("register generation task");
    registry
        .register(ToolTask::new(backend.tool_executor()))
        .expect("register tool task");
    registry
}

fn tool_calls_step(call_id: &str, name: &str, input: Value) -> GenerationStep {
    GenerationStep::ToolCalls {
        entry: EntryDraft {
            kind: "message".to_owned(),
            model: Some(vec![json!({
                "type": "assistant",
                "payload": { "text": "", "tool_calls": [{ "id": call_id, "name": name, "input": input }] },
            })]),
            data: None,
            head: Some(EntryHead::SelfEntry),
            edits: Vec::new(),
        },
        calls: vec![DurableToolCall {
            id: call_id.to_owned(),
            name: name.to_owned(),
            input,
            arguments_error: None,
        }],
    }
}

fn answer_step(text: &str) -> GenerationStep {
    GenerationStep::Answer {
        entry: EntryDraft {
            kind: "message".to_owned(),
            model: Some(vec![json!({
                "type": "assistant",
                "payload": { "text": text, "tool_calls": [] },
            })]),
            data: None,
            head: Some(EntryHead::SelfEntry),
            edits: Vec::new(),
        },
        result: json!({ "text": text }),
    }
}

/// Generation backend that replays a script and records the transcript each
/// call observed, so a test can prove a tool result reached the next request.
struct ScriptedEngine {
    script: Mutex<VecDeque<GenerationStep>>,
    transcripts: Mutex<Vec<Vec<vanora_core::runtime::storage::durable::EntryRecord>>>,
    calls: AtomicUsize,
    block_at: Option<usize>,
    reached: mpsc::UnboundedSender<usize>,
    release: Arc<Notify>,
}

impl ScriptedEngine {
    fn new(
        script: Vec<GenerationStep>,
        block_at: Option<usize>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<usize>) {
        let (reached, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                script: Mutex::new(script.into()),
                transcripts: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
                block_at,
                reached,
                release: Arc::new(Notify::new()),
            }),
            receiver,
        )
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn transcripts(&self) -> Vec<Vec<vanora_core::runtime::storage::durable::EntryRecord>> {
        self.transcripts.lock().expect("transcript lock").clone()
    }
}

impl GenerationEngine for ScriptedEngine {
    fn generate<'a>(&'a self, request: GenerationRequest) -> GenerationFuture<'a> {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            self.transcripts
                .lock()
                .expect("transcript lock")
                .push(request.transcript.clone());
            let _ = self.reached.send(call);
            if self.block_at == Some(call) {
                self.release.notified().await;
            }
            Ok(self
                .script
                .lock()
                .expect("script lock")
                .pop_front()
                .expect("generation script is exhausted"))
        })
    }
}

fn submit(
    harness: &Harness,
    prompt: &str,
) -> vanora_core::runtime::storage::durable::SubmissionDispatch {
    harness
        .submit(
            SubmissionCreate {
                conversation_id: ROOT_CONVERSATION_ID,
                kind: SubmissionKind::Input,
                request_id: Some("req-1".to_owned()),
                payload: Some(json!({ "prompt": prompt })),
            },
            Some(user_entry(prompt).expect("user entry")),
            false,
        )
        .expect("submit")
}

fn tool_result_entries(
    harness: &Harness,
) -> Vec<vanora_core::runtime::storage::durable::EntryRecord> {
    harness
        .store()
        .entries(ROOT_CONVERSATION_ID)
        .expect("read entries")
        .into_iter()
        .filter(|entry| entry.kind == "tool_result")
        .collect()
}

#[tokio::test]
async fn durable_dispatch_respects_layered_web_search_settings() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let user = directory.path().join("user");
    let workspace = directory.path().join("workspace");
    let project = workspace.join(".vanora");
    std::fs::create_dir(&user)?;
    std::fs::create_dir_all(&project)?;
    let config = run_config(&workspace, PermissionMode::Allow);
    let off = r#"{"webSearch":{"enabled":false}}"#;
    let on = r#"{"webSearch":{"enabled":true}}"#;
    let env_disabled = std::env::var("VANORA_SEARCH_PROVIDER")
        .is_ok_and(|value| value.trim().eq_ignore_ascii_case("disabled"));
    let (_cancel, cancellation) = tokio::sync::watch::channel(false);
    let context = DurableToolContext {
        task_id: serde_json::from_value(json!(1))?,
        conversation_id: ROOT_CONVERSATION_ID,
        replay_key: "web-search-settings".to_owned(),
        cancellation,
    };

    for (user_json, project_json, enabled) in [
        ("{}", "{}", true),
        (off, "{}", false),
        (off, on, false),
        ("{}", off, false),
    ] {
        std::fs::write(user.join("settings.json"), user_json)?;
        std::fs::write(project.join("settings.json"), project_json)?;
        let settings = VanoraSettings::read_for_workspace(&workspace, &user);
        assert_eq!(settings.web_search_enabled, enabled);
        let backend = DurableAgentBackend::new(&config, &settings)?;
        let executor = backend.tool_executor();

        if !enabled {
            // Dispatch without a preceding generation to cover tool tasks resumed from disk.
            // An empty query cannot reach a real provider even if the gate regresses.
            let result = executor
                .execute(
                    DurableToolCall {
                        id: "direct".to_owned(),
                        name: "web_search".to_owned(),
                        input: json!({ "query": "" }),
                        arguments_error: None,
                    },
                    context.clone(),
                )
                .await?;
            assert!(result.is_error);
            assert_eq!(
                result.model[0]["payload"]["content"],
                "tool permission error: web_search is disabled"
            );
        }

        let result = executor
            .execute(
                DurableToolCall {
                    id: "script".to_owned(),
                    name: "codemode".to_owned(),
                    input: json!({
                        "code": "return (await describeTool('web_search')) ? 'search-listed' : 'search-hidden';"
                    }),
                    arguments_error: None,
                },
                context.clone(),
            )
            .await?;
        let content = result.model[0]["payload"]["content"].as_str().unwrap();
        let expected = if enabled && !env_disabled {
            "search-listed"
        } else {
            "search-hidden"
        };
        assert!(!result.is_error && content.contains(expected), "{content}");
    }
    Ok(())
}

/// The abort of a task can meet a tool that still waits for its turn or for an MCP server.
#[tokio::test]
async fn a_tool_aborted_before_it_runs_still_answers_its_call() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let config = run_config(directory.path(), PermissionMode::Allow);
    let backend = DurableAgentBackend::new(&config, &VanoraSettings::default())?;
    let (_abort, cancellation) = tokio::sync::watch::channel(true);
    let result = backend
        .tool_executor()
        .execute(
            DurableToolCall {
                id: "find".to_owned(),
                name: "tool_search".to_owned(),
                input: json!({ "query": "records" }),
                arguments_error: None,
            },
            DurableToolContext {
                task_id: serde_json::from_value(json!(1))?,
                conversation_id: ROOT_CONVERSATION_ID,
                replay_key: "find".to_owned(),
                cancellation,
            },
        )
        .await?;
    assert!(result.is_error);
    let message = &result.model[0];
    assert_eq!(message["type"], "tool_result");
    assert_eq!(message["payload"]["id"], "find");
    assert_eq!(message["payload"]["is_error"], true);
    Ok(())
}

#[tokio::test]
async fn committed_tool_result_is_reused_after_a_restart() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tool_dir = directory.path();
    let database = tool_dir.join("durable.sqlite");
    let counter = tool_dir.join("count.txt");
    let config = run_config(tool_dir, PermissionMode::Allow);
    let task_id;
    {
        let backend =
            DurableAgentBackend::new(&config, &VanoraSettings::default()).expect("backend");
        let (engine, mut reached) = ScriptedEngine::new(
            vec![
                tool_calls_step(
                    "call-1",
                    "bash",
                    json!({ "command": "printf x >> count.txt" }),
                ),
                answer_step("finished"),
            ],
            Some(1),
        );
        let harness = Harness::open(&database, registry(engine.clone(), &backend), RESTART_LIMIT)
            .expect("open harness");
        let dispatch = submit(&harness, "append one marker");
        task_id = dispatch.task.as_ref().expect("scheduled task").id;

        let scheduler = harness.clone();
        let running = tokio::spawn(async move { scheduler.run_until_idle(4).await });
        loop {
            match reached.recv().await {
                Some(1) => break,
                Some(_) => continue,
                None => panic!("generation channel closed before step 1"),
            }
        }
        running.abort();
        let _ = running.await;
        let results = tool_result_entries(&harness);
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].data.as_ref().expect("data")["isError"],
            json!(false),
            "{}",
            results[0].data.as_ref().expect("data")
        );
        assert_eq!(
            std::fs::read_to_string(&counter).expect("read counter"),
            "x",
            "the bash tool ran once before the crash"
        );
    }

    let backend = DurableAgentBackend::new(&config, &VanoraSettings::default()).expect("backend");
    let (engine, _reached) = ScriptedEngine::new(vec![answer_step("finished")], None);
    let harness = Harness::open(&database, registry(engine.clone(), &backend), RESTART_LIMIT)
        .expect("reopen harness");
    harness.run_until_idle(4).await.expect("resume scheduler");

    assert_eq!(
        std::fs::read_to_string(&counter).expect("read counter"),
        "x",
        "the committed bash result is reused instead of running the command again"
    );
    assert_eq!(
        engine.calls(),
        1,
        "only the unfinished generation step runs"
    );
    let record = harness
        .store()
        .task(task_id)
        .expect("read task")
        .expect("task exists");
    assert!(
        matches!(
            record.state,
            TaskState::Terminal {
                outcome: TaskOutcome::Completed { .. }
            }
        ),
        "{:?}",
        record.state
    );
    assert_eq!(tool_result_entries(&harness).len(), 1);
}

#[tokio::test]
async fn tool_result_entry_carries_the_provider_message_for_the_next_step() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tool_dir = directory.path();
    std::fs::write(tool_dir.join("a.txt"), "file body").expect("write input file");
    let database = tool_dir.join("durable.sqlite");
    let config = run_config(tool_dir, PermissionMode::Allow);
    let backend = DurableAgentBackend::new(&config, &VanoraSettings::default()).expect("backend");
    let (engine, _reached) = ScriptedEngine::new(
        vec![
            tool_calls_step("call-1", "read", json!({ "path": "a.txt" })),
            answer_step("finished"),
        ],
        None,
    );
    let harness = Harness::open(&database, registry(engine.clone(), &backend), RESTART_LIMIT)
        .expect("open harness");
    submit(&harness, "read a.txt");
    harness.run_until_idle(4).await.expect("run scheduler");

    let results = tool_result_entries(&harness);
    assert_eq!(results.len(), 1);
    let message = &results[0].model.as_ref().expect("model-facing message")[0];
    assert_eq!(message["type"], json!("tool_result"));
    assert_eq!(message["payload"]["id"], json!("call-1"));
    assert_eq!(message["payload"]["is_error"], json!(false));
    assert!(
        message["payload"]["content"]
            .as_str()
            .is_some_and(|text| text.contains("file body")),
        "{message}"
    );
    let replay = &message["payload"]["replay"];
    assert_eq!(replay["toolCallId"], json!("call-1"));
    assert_eq!(replay["toolName"], json!("read"));
    assert_eq!(replay["isError"], json!(false));

    let transcripts = engine.transcripts();
    assert_eq!(transcripts.len(), 2);
    let second = &transcripts[1];
    assert!(
        second
            .iter()
            .any(|entry| entry.kind == "tool_result" && entry.model.is_some()),
        "the second generation request sees the committed tool result"
    );
}

#[tokio::test]
async fn ask_permission_runs_a_confined_write_but_refuses_an_unconfined_call() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tool_dir = directory.path();
    let database = tool_dir.join("durable.sqlite");
    let target = tool_dir.join("written.txt");
    let config = run_config(tool_dir, PermissionMode::Ask);
    let backend = DurableAgentBackend::new(&config, &VanoraSettings::default()).expect("backend");
    let (engine, _reached) = ScriptedEngine::new(
        vec![
            tool_calls_step(
                "call-1",
                "write",
                json!({ "path": "written.txt", "content": "confined" }),
            ),
            tool_calls_step(
                "call-2",
                "bash",
                json!({
                    "command": "touch escaped.txt",
                    "sandboxPermissions": "require_escalated",
                    "justification": "Verify escalated execution without a frontend is denied",
                }),
            ),
            answer_step("finished"),
        ],
        None,
    );
    let harness =
        Harness::open(&database, registry(engine, &backend), RESTART_LIMIT).expect("open harness");
    submit(&harness, "write a file and run a command");
    harness.run_until_idle(4).await.expect("run scheduler");

    assert_eq!(
        std::fs::read_to_string(&target).expect("read the confined write"),
        "confined",
        "a workspace-confined write does not need approval"
    );
    let results = tool_result_entries(&harness);
    assert_eq!(results.len(), 2);
    let write = results[0].data.as_ref().expect("tool result data");
    assert_eq!(write["isError"], json!(false), "{write}");
    let shell = results[1].data.as_ref().expect("tool result data");
    assert_eq!(shell["isError"], json!(true), "{shell}");
    let message = &results[1].model.as_ref().expect("model-facing message")[0];
    let content = message["payload"]["content"]
        .as_str()
        .expect("tool result text");
    assert!(
        content.contains("requires permission")
            || content.contains("no interaction frontend")
            || content.contains("refusing unconfined commands"),
        "{content}"
    );
    assert!(!tool_dir.join("escaped.txt").exists());
}

#[tokio::test]
async fn read_only_permission_rejects_a_mutating_tool() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tool_dir = directory.path();
    let database = tool_dir.join("durable.sqlite");
    let target = tool_dir.join("written.txt");
    let config = run_config(tool_dir, PermissionMode::ReadOnly);
    let backend = DurableAgentBackend::new(&config, &VanoraSettings::default()).expect("backend");
    let (engine, _reached) = ScriptedEngine::new(
        vec![
            tool_calls_step(
                "call-1",
                "write",
                json!({ "path": "written.txt", "content": "should not exist" }),
            ),
            answer_step("finished"),
        ],
        None,
    );
    let harness =
        Harness::open(&database, registry(engine, &backend), RESTART_LIMIT).expect("open harness");
    submit(&harness, "write a file");
    harness.run_until_idle(4).await.expect("run scheduler");

    assert!(!target.exists());
    let results = tool_result_entries(&harness);
    let data = results[0].data.as_ref().expect("tool result data");
    assert_eq!(data["isError"], json!(true), "{data}");
    let message = &results[0].model.as_ref().expect("model-facing message")[0];
    let content = message["payload"]["content"]
        .as_str()
        .expect("tool result text");
    assert!(content.contains("read-only"), "{content}");
}

#[tokio::test]
async fn explicit_axes_expand_into_the_durable_permission_gate() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tool_dir = directory.path().join("workspace");
    std::fs::create_dir(&tool_dir).expect("create workspace");
    let outside = directory.path().join("outside.txt");
    std::fs::write(&outside, "outside body").expect("write outside file");

    // workspace-write + never: the explicit axes, not the `ask` preset, decide
    // that a write outside the workspace is refused.
    let mut config = run_config(&tool_dir, PermissionMode::Ask);
    config.sandbox_mode = Some(SandboxMode::WorkspaceWrite);
    config.approval_policy = Some(ApprovalPolicy::Never);
    let backend = DurableAgentBackend::new(&config, &VanoraSettings::default()).expect("backend");
    let denied_target = directory.path().join("denied.txt");
    let (engine, _reached) = ScriptedEngine::new(
        vec![
            tool_calls_step(
                "call-1",
                "write",
                json!({ "path": denied_target.to_string_lossy(), "content": "denied" }),
            ),
            answer_step("finished"),
        ],
        None,
    );
    let harness = Harness::open(
        tool_dir.join("never.sqlite"),
        registry(engine, &backend),
        RESTART_LIMIT,
    )
    .expect("open harness");
    submit(&harness, "write outside the workspace");
    harness.run_until_idle(4).await.expect("run scheduler");

    assert!(
        !denied_target.exists(),
        "`never` must not let an outside write through"
    );
    let results = tool_result_entries(&harness);
    assert_eq!(results.len(), 1);
    let data = results[0].data.as_ref().expect("tool result data");
    assert_eq!(data["isError"], json!(true), "{data}");
    let message = &results[0].model.as_ref().expect("model-facing message")[0];
    let content = message["payload"]["content"]
        .as_str()
        .expect("tool result text");
    assert!(
        content.contains("the approval policy is `never`"),
        "{content}"
    );

    // A read-only sandbox chosen without a preset replaces the `ask` preset's
    // workspace-write mode, and the derived file access still reads outside the
    // workspace while keeping writes confined.
    let mut config = run_config(&tool_dir, PermissionMode::Ask);
    config.sandbox_mode = Some(SandboxMode::ReadOnly);
    config.approval_policy = Some(ApprovalPolicy::OnRequest);
    let backend = DurableAgentBackend::new(&config, &VanoraSettings::default()).expect("backend");
    let read_target = outside.to_string_lossy().into_owned();
    let (engine, _reached) = ScriptedEngine::new(
        vec![
            tool_calls_step("call-2", "read", json!({ "path": read_target })),
            tool_calls_step(
                "call-3",
                "write",
                json!({ "path": "confined.txt", "content": "denied" }),
            ),
            answer_step("finished"),
        ],
        None,
    );
    let harness = Harness::open(
        tool_dir.join("read-only.sqlite"),
        registry(engine, &backend),
        RESTART_LIMIT,
    )
    .expect("open harness");
    submit(&harness, "read outside the workspace and write inside it");
    harness.run_until_idle(4).await.expect("run scheduler");

    let results = tool_result_entries(&harness);
    assert_eq!(results.len(), 2);
    let read = results[0].data.as_ref().expect("tool result data");
    assert_eq!(read["isError"], json!(false), "{read}");
    let message = &results[0].model.as_ref().expect("model-facing message")[0];
    let content = message["payload"]["content"]
        .as_str()
        .expect("tool result text");
    assert!(
        content.contains("outside body"),
        "the read view reaches outside the workspace: {content}"
    );
    let write = results[1].data.as_ref().expect("tool result data");
    assert_eq!(write["isError"], json!(true), "{write}");
    assert!(
        !tool_dir.join("confined.txt").exists(),
        "the read-only sandbox denies file writes even inside the workspace"
    );
}
