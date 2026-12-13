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
