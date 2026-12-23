//! The server's Durable entry point for the ordinary agent workflow.
//!
//! These tests drive `DurableManager` directly, which is the same object the
//! HTTP handlers call: submit, replay, abort, restart recovery, and the
//! persisted transcript.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use vanora_core::runtime::storage::durable::{
    DurableToolCall, DurableToolContext, DurableToolExecutor, DurableToolFuture, DurableToolResult,
    EntryDraft, EntryHead, GenerationEngine, GenerationFuture, GenerationRequest, GenerationStep,
    SignalDelivery, TaskOutcome, TaskState, ToolReplayPolicy,
};
use vanora_core::server::{AGENT_TASK_KIND, DurableManager, WAIT_FOR_SIGNAL_TASK_KIND};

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

struct ScriptedEngine {
    script: Mutex<VecDeque<GenerationStep>>,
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
                calls: AtomicUsize::new(0),
                block_at,
                reached,
                release: Arc::new(Notify::new()),
            }),
            receiver,
        )
    }
}

impl GenerationEngine for ScriptedEngine {
    fn generate<'a>(&'a self, _request: GenerationRequest) -> GenerationFuture<'a> {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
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

struct NoTools;

impl DurableToolExecutor for NoTools {
    fn replay_policy(&self, _tool_name: &str) -> ToolReplayPolicy {
        ToolReplayPolicy::ReplaySafe
    }

    fn execute<'a>(
        &'a self,
        _call: DurableToolCall,
        _context: DurableToolContext,
    ) -> DurableToolFuture<'a> {
        Box::pin(async move {
            Ok(DurableToolResult {
                output: Value::Null,
                is_error: false,
                model: Vec::new(),
            })
        })
    }
}

fn agent_input(prompt: &str) -> Value {
    json!({ "prompt": prompt })
}

/// Calls one tool and then answers. Records what the transcript of each step contained: the text
/// of a prompt, and the kind of any other entry.
#[derive(Default)]
struct RecordingEngine(Mutex<Vec<String>>);

impl GenerationEngine for RecordingEngine {
    fn generate<'a>(&'a self, request: GenerationRequest) -> GenerationFuture<'a> {
        Box::pin(async move {
            let transcript = request
                .transcript
                .iter()
                .map(|entry| {
                    let message = entry.model.as_ref().and_then(|model| model.first());
                    let prompt = message.and_then(|message| message["payload"].as_str());
                    prompt.unwrap_or(&entry.kind)
                })
                .collect::<Vec<_>>();
            let payload = request.submission.payload.as_ref().expect("task input");
            let prompt = payload["prompt"].as_str().expect("task prompt");
            self.0
                .lock()
                .expect("record lock")
                .push(format!("{prompt}: {}", transcript.join(", ")));
            if request.step > 0 {
                return Ok(answer_step("done"));
            }
            Ok(GenerationStep::ToolCalls {
                entry: EntryDraft {
                    kind: "message".to_owned(),
                    ..EntryDraft::default()
                },
                calls: vec![DurableToolCall {
                    id: "call-1".to_owned(),
                    name: "read".to_owned(),
                    input: json!({}),
                    arguments_error: None,
                }],
            })
        })
    }
}

#[tokio::test]
async fn each_agent_task_has_a_conversation_of_its_own() {
    let directory = tempfile::tempdir().expect("temp dir");
    let engine = Arc::new(RecordingEngine::default());
    let manager = DurableManager::open_with_backends(
        directory.path().join("durable.sqlite"),
        engine.clone(),
        Arc::new(NoTools),
    )
    .expect("open manager");
    for prompt in ["first", "second"] {
        manager
            .submit(AGENT_TASK_KIND, agent_input(prompt), false, false)
            .expect("submit");
    }
    // The scheduler has room for both tasks, so their steps alternate.
    manager.run_until_idle().await.expect("run scheduler");

    let mut steps = engine.0.lock().expect("record lock").clone();
    steps.sort();
    assert_eq!(
        steps,
        [
            "first: first",
            "first: first, message, tool_result",
            "second: second",
            "second: second, message, tool_result",
        ]
    );
}

#[tokio::test]
async fn agent_submission_validation_rejects_bad_input() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let (engine, _reached) = ScriptedEngine::new(vec![answer_step("done")], None);
    let manager =
        DurableManager::open_with_backends(&path, engine, Arc::new(NoTools)).expect("open manager");

    let empty = manager
        .submit_with_request_id(None, AGENT_TASK_KIND, agent_input("   "), false, false)
        .expect_err("empty prompt");
    assert!(
        format!("{empty:#}").contains("must not be empty"),
        "{empty:#}"
    );

    let missing = manager
        .submit_with_request_id(None, AGENT_TASK_KIND, json!({}), false, false)
        .expect_err("missing prompt");
    assert!(
        format!("{missing:#}").contains("must contain a prompt"),
        "{missing:#}"
    );

    let unknown = manager
        .submit_with_request_id(None, "vanora.unknown", agent_input("x"), false, false)
        .expect_err("unknown kind");
    assert!(
        format!("{unknown:#}").contains("unknown Durable task definition"),
        "{unknown:#}"
    );

    let background = manager
        .submit_with_request_id(None, AGENT_TASK_KIND, agent_input("x"), true, false)
        .expect_err("background agent task");
    assert!(
        format!("{background:#}").contains("cannot be background"),
        "{background:#}"
    );

    // The signal workflow remains available on the same server.
    let signal = manager
        .submit_with_request_id(
            None,
            WAIT_FOR_SIGNAL_TASK_KIND,
            json!({ "signal": "deploy", "key": "prod" }),
            false,
            false,
        )
        .expect("submit signal task");
    assert_eq!(signal.task.kind, WAIT_FOR_SIGNAL_TASK_KIND);
    assert_eq!(
        manager
            .deliver_signal(signal.task.id, "deploy", "prod", 1, json!({ "ok": true }))
            .expect("deliver signal"),
        SignalDelivery::Delivered
    );
    manager.run_until_idle().await.expect("run scheduler");
    assert!(matches!(
        manager
            .task(signal.task.id)
            .expect("read task")
            .expect("task exists")
            .state,
        TaskState::Terminal {
            outcome: TaskOutcome::Completed { .. }
        }
    ));
}

#[tokio::test]
async fn signals_are_rejected_for_agent_tasks() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let (engine, _reached) = ScriptedEngine::new(vec![answer_step("done")], None);
    let manager =
        DurableManager::open_with_backends(&path, engine, Arc::new(NoTools)).expect("open manager");
    let submitted = manager
        .submit_with_request_id(
            None,
            AGENT_TASK_KIND,
            agent_input("do the work"),
            false,
            false,
        )
        .expect("submit");
    assert_eq!(
        manager
            .deliver_signal(submitted.task.id, "deploy", "prod", 1, json!({}))
            .expect("deliver signal"),
        SignalDelivery::Invalid
    );
}
