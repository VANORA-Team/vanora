//! End-to-end Durable agent workflow through the real Harness, GenerationTask,
//! ToolTask, and SQLite store. The generation and tool backends are scripted so
//! the tests can stop a phase mid-flight and reopen the database the way a
//! server restart does.

use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use vanora_core::runtime::storage::durable::{
    DurableToolCall, DurableToolContext, DurableToolExecutor, DurableToolFuture, DurableToolResult,
    EntryDraft, EntryHead, GenerationEngine, GenerationFuture, GenerationRequest, GenerationStep,
    GenerationTask, Harness, ROOT_CONVERSATION_ID, SubmissionCreate, SubmissionDispatch,
    SubmissionId, SubmissionKind, SubmissionStatus, TaskDefinition, TaskOutcome, TaskRecord,
    TaskRegistry, TaskRequestConflict, TaskState, ToolReplayPolicy, ToolTask,
};

const RESTART_LIMIT: u32 = 5;

fn registry(
    engine: Arc<dyn GenerationEngine>,
    tools: Arc<dyn DurableToolExecutor>,
) -> TaskRegistry {
    let mut registry = TaskRegistry::default();
    registry
        .register(GenerationTask::new(engine))
        .expect("register generation task");
    registry
        .register(ToolTask::new(tools))
        .expect("register tool task");
    registry
}

fn open(
    path: &Path,
    engine: Arc<dyn GenerationEngine>,
    tools: Arc<dyn DurableToolExecutor>,
) -> Harness {
    Harness::open(path, registry(engine, tools), RESTART_LIMIT).expect("open durable harness")
}

fn user_entry(prompt: &str) -> EntryDraft {
    EntryDraft {
        kind: "message".to_owned(),
        model: Some(vec![json!({
            "type": "user",
            "payload": prompt,
        })]),
        data: None,
        head: Some(EntryHead::SelfEntry),
        edits: Vec::new(),
    }
}

fn submit(harness: &Harness, request_id: &str, payload: Value) -> Result<SubmissionDispatch> {
    harness.submit(
        SubmissionCreate {
            conversation_id: ROOT_CONVERSATION_ID,
            kind: SubmissionKind::Input,
            request_id: Some(request_id.to_owned()),
            payload: Some(payload),
        },
        Some(user_entry("read the file")),
        false,
    )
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

/// Generation backend that replays a fixed script. `block_at` stops one call
/// until the test releases it, which lets the test abort a live phase.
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

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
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
            let step = self
                .script
                .lock()
                .expect("script lock")
                .pop_front()
                .expect("generation script is exhausted");
            Ok(step)
        })
    }
}

struct FailingEngine;

impl GenerationEngine for FailingEngine {
    fn generate<'a>(&'a self, _request: GenerationRequest) -> GenerationFuture<'a> {
        Box::pin(async move { bail!("provider rejected the request") })
    }
}

/// Tool backend that records calls and can stop one call until released.
struct ScriptedTools {
    calls: AtomicUsize,
    block_at: Option<usize>,
    reached: mpsc::UnboundedSender<DurableToolCall>,
    release: Arc<Notify>,
}

impl ScriptedTools {
    fn new(block_at: Option<usize>) -> (Arc<Self>, mpsc::UnboundedReceiver<DurableToolCall>) {
        let (reached, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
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
}

impl DurableToolExecutor for ScriptedTools {
    fn replay_policy(&self, tool_name: &str) -> ToolReplayPolicy {
        match tool_name {
            "read" => ToolReplayPolicy::ReplaySafe,
            _ => ToolReplayPolicy::AtLeastOnce,
        }
    }

    fn execute<'a>(
        &'a self,
        call: DurableToolCall,
        _context: DurableToolContext,
    ) -> DurableToolFuture<'a> {
        Box::pin(async move {
            let index = self.calls.fetch_add(1, Ordering::SeqCst);
            let _ = self.reached.send(call.clone());
            if self.block_at == Some(index) {
                self.release.notified().await;
            }
            Ok(DurableToolResult {
                output: json!({ "call": call.id }),
                is_error: false,
                model: vec![json!({
                    "type": "tool_result",
                    "payload": { "id": call.id, "content": "ok", "is_error": false },
                })],
            })
        })
    }
}

fn task(
    harness: &Harness,
    id: vanora_core::runtime::storage::durable::DurableTaskId,
) -> TaskRecord {
    harness
        .store()
        .task(id)
        .expect("read task")
        .expect("task exists")
}

fn entry_kinds(harness: &Harness) -> Vec<String> {
    harness
        .store()
        .entries(ROOT_CONVERSATION_ID)
        .expect("read entries")
        .into_iter()
        .map(|entry| entry.kind)
        .collect()
}

#[tokio::test]
async fn scheduler_admits_new_work_while_a_worker_is_busy() {
    use std::time::Duration;

    let directory = tempfile::tempdir().expect("temp dir");
    let (engine, mut reached) =
        ScriptedEngine::new(vec![answer_step("second"), answer_step("first")], Some(0));
    let (tools, _) = ScriptedTools::new(None);
    let harness = open(
        &directory.path().join("durable.sqlite"),
        engine.clone(),
        tools,
    );
    let first = submit(&harness, "first", json!({ "prompt": "wait" })).expect("submit first");
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let worker = {
        let harness = harness.clone();
        tokio::spawn(async move { harness.run_forever(2, receiver).await })
    };
    let cap = Duration::from_secs(5);
    assert_eq!(
        tokio::time::timeout(cap, reached.recv()).await.unwrap(),
        Some(0)
    );
    // Give the scheduler a chance to observe that the second slot has no work.
    tokio::time::sleep(Duration::from_millis(50)).await;
    submit(
        &harness,
        "second",
        json!({ "prompt": "answer immediately" }),
    )
    .expect("submit second");
    assert_eq!(
        tokio::time::timeout(cap, reached.recv()).await.unwrap(),
        Some(1)
    );
    assert!(matches!(
        task(&harness, first.task.unwrap().id).state,
        TaskState::Running { .. }
    ));

    shutdown.send(true).unwrap();
    engine.release.notify_one();
    tokio::time::timeout(cap, worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// Calls one tool, then answers, and reports each step that it was asked for.
struct ToolThenAnswer(mpsc::UnboundedSender<(SubmissionId, u32)>);

impl GenerationEngine for ToolThenAnswer {
    fn generate<'a>(&'a self, request: GenerationRequest) -> GenerationFuture<'a> {
        Box::pin(async move {
            let _ = self.0.send((request.submission_id, request.step));
            Ok(match request.step {
                0 => tool_calls_step("call-1", "read", json!({ "path": "a.txt" })),
                _ => answer_step("finished"),
            })
        })
    }
}

struct PanickingTools;

impl DurableToolExecutor for PanickingTools {
    fn replay_policy(&self, _tool_name: &str) -> ToolReplayPolicy {
        ToolReplayPolicy::ReplaySafe
    }

    fn execute<'a>(
        &'a self,
        _call: DurableToolCall,
        _context: DurableToolContext,
    ) -> DurableToolFuture<'a> {
        async fn run() -> Result<DurableToolResult> {
            panic!("the tool is broken")
        }
        Box::pin(run())
    }
}

#[tokio::test]
async fn a_panicking_tool_fails_its_task_and_the_scheduler_goes_on() {
    let directory = tempfile::tempdir().expect("temp dir");
    let (reached, mut steps) = mpsc::unbounded_channel();
    let harness = open(
        &directory.path().join("durable.sqlite"),
        Arc::new(ToolThenAnswer(reached)),
        Arc::new(PanickingTools),
    );
    let submissions = ["first", "second"].map(|request| {
        submit(&harness, request, json!({ "prompt": request }))
            .expect("submit")
            .submission
            .id
    });
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let mut scheduler = {
        let harness = harness.clone();
        tokio::spawn(async move { harness.run_forever(1, receiver).await })
    };

    // With a single slot, work under way also has to come before new work.
    let [first, second] = submissions;
    for expected in [(first, 0), (first, 1), (second, 0), (second, 1)] {
        let step = tokio::select! {
            step = steps.recv() => step,
            ended = &mut scheduler => panic!("the scheduler ended: {ended:?}"),
        };
        assert_eq!(step, Some(expected));
    }
    shutdown.send(true).expect("stop the scheduler");
    scheduler
        .await
        .expect("scheduler join")
        .expect("scheduler run");

    for id in submissions {
        let submission = harness.store().submission(id).expect("read submission");
        assert_eq!(
            submission.expect("submission exists").status,
            SubmissionStatus::Done
        );
    }
    let tools = harness.store().tasks(None).expect("tasks");
    let failures = tools.iter().filter(|task| {
        matches!(&task.state, TaskState::Terminal { outcome: TaskOutcome::Faulted { error } }
            if error.message.contains("the tool is broken"))
    });
    assert_eq!(failures.count(), 2);
}

/// The paused clock lets the scheduler repeat what failed without real waits.
#[tokio::test(start_paused = true)]
async fn the_scheduler_waits_for_a_store_that_refuses_changes() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let (engine, mut reached) =
        ScriptedEngine::new(vec![answer_step("lost"), answer_step("second")], Some(0));
    let (tools, _tool_reached) = ScriptedTools::new(None);
    let harness = open(&path, engine.clone(), tools);
    let first = submit(&harness, "first", json!({ "prompt": "wait" })).expect("submit first");
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let mut scheduler = {
        let harness = harness.clone();
        tokio::spawn(async move { harness.run_forever(1, receiver).await })
    };
    assert_eq!(reached.recv().await, Some(0));

    // A trigger stands in for a full disk.
    let connection = rusqlite::Connection::open(&path).expect("open the store");
    connection
        .execute_batch(
            "CREATE TRIGGER no_space BEFORE UPDATE ON tasks
             BEGIN SELECT RAISE(ABORT, 'no space left'); END;",
        )
        .expect("refuse changes");
    engine.release.notify_one();
    tokio::time::sleep(std::time::Duration::from_secs(600)).await;
    connection
        .execute_batch("DROP TRIGGER no_space;")
        .expect("allow changes");

    submit(&harness, "second", json!({ "prompt": "answer" })).expect("submit second");
    let step = tokio::select! {
        step = reached.recv() => step,
        ended = &mut scheduler => panic!("the scheduler ended: {ended:?}"),
    };
    assert_eq!(step, Some(1));
    shutdown.send(true).expect("stop the scheduler");
    scheduler
        .await
        .expect("scheduler join")
        .expect("scheduler run");
    let TaskState::Terminal {
        outcome: TaskOutcome::Faulted { error },
    } = task(&harness, first.task.expect("scheduled task").id).state
    else {
        panic!("the task whose result could not be stored must fail");
    };
    assert!(error.message.contains("no space left"), "{error:?}");
}

#[tokio::test]
async fn generation_and_tool_steps_commit_before_the_submission_settles() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let (engine, _reached) = ScriptedEngine::new(
        vec![
            tool_calls_step("call-1", "read", json!({ "path": "a.txt" })),
            answer_step("finished"),
        ],
        None,
    );
    let (tools, _tool_reached) = ScriptedTools::new(None);
    let harness = open(&path, engine.clone(), tools.clone());

    let dispatch = submit(&harness, "req-1", json!({ "prompt": "read the file" })).expect("submit");
    let task_id = dispatch.task.as_ref().expect("scheduled task").id;
    harness.run_until_idle(4).await.expect("run scheduler");

    let record = task(&harness, task_id);
    let TaskState::Terminal {
        outcome: TaskOutcome::Completed { result },
    } = &record.state
    else {
        panic!("task did not complete: {:?}", record.state);
    };
    assert!(result.get("answerEntryId").is_some(), "{result}");
    assert_eq!(engine.calls(), 2, "one generation per step");
    assert_eq!(tools.calls(), 1, "one tool execution");
    assert_eq!(
        entry_kinds(&harness),
        vec!["message", "message", "tool_result", "message"]
    );

    let submission = harness
        .store()
        .submission(dispatch.submission.id)
        .expect("read submission")
        .expect("submission exists");
    assert_eq!(submission.status, SubmissionStatus::Done);
    assert!(submission.answer.is_some());
}

#[tokio::test]
async fn restart_before_a_tool_result_commits_repeats_the_tool() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let task_id;
    {
        let (engine, _reached) = ScriptedEngine::new(
            vec![
                tool_calls_step("call-1", "write", json!({ "path": "a.txt" })),
                answer_step("finished"),
            ],
            None,
        );
        let (tools, mut tool_reached) = ScriptedTools::new(Some(0));
        let harness = open(&path, engine.clone(), tools.clone());
        let dispatch =
            submit(&harness, "req-1", json!({ "prompt": "write the file" })).expect("submit");
        task_id = dispatch.task.as_ref().expect("scheduled task").id;

        let scheduler = harness.clone();
        let running = tokio::spawn(async move { scheduler.run_until_idle(4).await });
        tool_reached.recv().await.expect("tool started");
        running.abort();
        let _ = running.await;
        assert_eq!(tools.calls(), 1);
    }

    let (engine, _reached) = ScriptedEngine::new(vec![answer_step("finished")], None);
    let (tools, _tool_reached) = ScriptedTools::new(None);
    let harness = open(&path, engine.clone(), tools.clone());
    harness.run_until_idle(4).await.expect("resume scheduler");

    assert_eq!(
        tools.calls(),
        1,
        "an interrupted tool is executed again because its result never committed"
    );
    assert_eq!(engine.calls(), 1);
    assert!(matches!(
        task(&harness, task_id).state,
        TaskState::Terminal {
            outcome: TaskOutcome::Completed { .. }
        }
    ));
}

#[tokio::test]
async fn repeated_request_id_replays_the_original_submission() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let (engine, _reached) = ScriptedEngine::new(vec![answer_step("finished")], None);
    let (tools, _tool_reached) = ScriptedTools::new(None);
    let harness = open(&path, engine, tools);

    let first = submit(&harness, "req-1", json!({ "prompt": "read the file" })).expect("submit");
    let replay = submit(&harness, "req-1", json!({ "prompt": "read the file" })).expect("replay");
    assert!(replay.replayed, "the second submission is a replay");
    assert_eq!(
        replay.task.as_ref().map(|task| task.id),
        first.task.as_ref().map(|task| task.id)
    );
    assert_eq!(
        replay.entry.as_ref().map(|entry| entry.id),
        first.entry.as_ref().map(|entry| entry.id)
    );
    assert_eq!(harness.store().tasks(None).expect("tasks").len(), 1);

    let conflict = submit(&harness, "req-1", json!({ "prompt": "different work" }))
        .expect_err("different content must conflict");
    assert!(
        conflict.downcast_ref::<TaskRequestConflict>().is_some(),
        "{conflict:#}"
    );
}

#[tokio::test]
async fn abort_settles_the_task_and_leaves_the_submission_unanswered() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let (engine, _reached) = ScriptedEngine::new(vec![answer_step("finished")], None);
    let (tools, _tool_reached) = ScriptedTools::new(None);
    let harness = open(&path, engine.clone(), tools);

    let dispatch = submit(&harness, "req-1", json!({ "prompt": "read the file" })).expect("submit");
    let task_id = dispatch.task.as_ref().expect("scheduled task").id;
    harness.request_abort(task_id).expect("abort");
    harness.run_until_idle(4).await.expect("run scheduler");

    let record = task(&harness, task_id);
    assert!(
        matches!(
            record.state,
            TaskState::Terminal {
                outcome: TaskOutcome::Aborted { .. }
            }
        ),
        "{:?}",
        record.state
    );
    assert_eq!(
        engine.calls(),
        0,
        "an aborted task never calls the provider"
    );
    let submission = harness
        .store()
        .submission(dispatch.submission.id)
        .expect("read submission")
        .expect("submission exists");
    assert_eq!(submission.status, SubmissionStatus::Unanswered);
    assert_eq!(submission.reason.as_deref(), Some("aborted"));
}

#[tokio::test]
async fn generation_failure_settles_the_task_and_submission() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let engine: Arc<dyn GenerationEngine> = Arc::new(FailingEngine);
    let (tools, _tool_reached) = ScriptedTools::new(None);
    let harness = open(&path, engine, tools);

    let dispatch = submit(&harness, "req-1", json!({ "prompt": "read the file" })).expect("submit");
    let task_id = dispatch.task.as_ref().expect("scheduled task").id;
    harness.run_until_idle(4).await.expect("run scheduler");

    let record = task(&harness, task_id);
    let TaskState::Terminal {
        outcome: TaskOutcome::Failed { error, .. },
    } = &record.state
    else {
        panic!("task did not fail: {:?}", record.state);
    };
    assert!(error.message.contains("provider rejected"), "{error:?}");
    let submission = harness
        .store()
        .submission(dispatch.submission.id)
        .expect("read submission")
        .expect("submission exists");
    assert_eq!(submission.status, SubmissionStatus::Unanswered);
    assert_eq!(submission.reason.as_deref(), Some("generation_failed"));
}

#[tokio::test]
async fn abandon_on_restart_aborts_instead_of_resuming() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let task_id;
    {
        let (engine, mut reached) = ScriptedEngine::new(vec![answer_step("finished")], Some(0));
        let (tools, _tool_reached) = ScriptedTools::new(None);
        let harness = open(&path, engine, tools);
        let dispatch = harness
            .submit(
                SubmissionCreate {
                    conversation_id: ROOT_CONVERSATION_ID,
                    kind: SubmissionKind::Input,
                    request_id: Some("req-1".to_owned()),
                    payload: Some(json!({ "prompt": "read the file" })),
                },
                Some(user_entry("read the file")),
                true,
            )
            .expect("submit");
        task_id = dispatch.task.as_ref().expect("scheduled task").id;

        let scheduler = harness.clone();
        let running = tokio::spawn(async move { scheduler.run_until_idle(4).await });
        reached.recv().await.expect("generation started");
        running.abort();
        let _ = running.await;
    }

    let (engine, _reached) = ScriptedEngine::new(vec![answer_step("finished")], None);
    let (tools, _tool_reached) = ScriptedTools::new(None);
    let harness = open(&path, engine.clone(), tools);
    harness.run_until_idle(4).await.expect("run scheduler");

    let record = task(&harness, task_id);
    let TaskState::Terminal {
        outcome: TaskOutcome::Aborted { reason, .. },
    } = &record.state
    else {
        panic!("task did not abort: {:?}", record.state);
    };
    assert_eq!(reason.as_deref(), Some("restart"));
    assert_eq!(engine.calls(), 0, "an abandoned task does not resume");
}

#[tokio::test]
async fn abort_during_a_tool_call_keeps_the_completed_tool_result() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let (engine, _reached) = ScriptedEngine::new(
        vec![
            tool_calls_step("call-1", "write", json!({ "path": "a.txt" })),
            answer_step("finished"),
        ],
        None,
    );
    let (tools, mut tool_reached) = ScriptedTools::new(Some(0));
    let harness = open(&path, engine, tools.clone());
    let dispatch =
        submit(&harness, "req-1", json!({ "prompt": "write the file" })).expect("submit");
    let task_id = dispatch.task.as_ref().expect("scheduled task").id;

    let scheduler = harness.clone();
    let running = tokio::spawn(async move { scheduler.run_until_idle(4).await });
    tool_reached.recv().await.expect("tool started");
    harness.request_abort(task_id).expect("abort");
    tools.release.notify_waiters();
    running.await.expect("scheduler join").expect("scheduler");

    let record = task(&harness, task_id);
    assert!(
        matches!(
            record.state,
            TaskState::Terminal {
                outcome: TaskOutcome::Aborted { .. }
            }
        ),
        "{:?}",
        record.state
    );
    let child = harness
        .store()
        .tasks(None)
        .expect("tasks")
        .into_iter()
        .find(|task| task.kind == vanora_core::runtime::storage::durable::TOOL_TASK_KIND)
        .expect("tool child");
    assert!(
        matches!(
            child.state,
            TaskState::Terminal {
                outcome: TaskOutcome::Aborted { .. }
            }
        ),
        "{:?}",
        child.state
    );
    assert_eq!(
        entry_kinds(&harness),
        vec!["message", "message", "tool_result"],
        "a tool that already ran keeps its result entry after the abort"
    );
}

#[tokio::test]
async fn a_missing_definition_blocks_until_it_is_registered() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let (engine, _reached) = ScriptedEngine::new(vec![answer_step("finished")], None);
    let (tools, _tool_reached) = ScriptedTools::new(None);
    {
        let harness = open(&path, engine.clone(), tools.clone());
        submit(&harness, "blocked-1", json!({ "prompt": "finish" })).expect("submit");
    }

    let blocked =
        Harness::open(&path, TaskRegistry::default(), RESTART_LIMIT).expect("open blocked");
    let summary = blocked.run_until_idle(4).await.expect("run blocked");
    assert_eq!(summary.blocked.len(), 1);
    let task_id = summary.blocked[0].id;
    assert!(summary.blocked[0].reason.contains("not registered"));
    let record = task(&blocked, task_id);
    assert!(
        record
            .blocked_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("not registered"))
    );
    drop(blocked);

    let recovered = open(&path, engine, tools);
    recovered.run_until_idle(4).await.expect("run recovered");
    let record = task(&recovered, task_id);
    assert!(record.state.is_terminal());
    assert_eq!(record.blocked_reason, None);
}

/// Generation backend that waits for cancellation and returns `GenerationStep::Aborted`.
struct AbortAwareEngine {
    started: mpsc::UnboundedSender<()>,
}

impl GenerationEngine for AbortAwareEngine {
    fn generate<'a>(&'a self, mut request: GenerationRequest) -> GenerationFuture<'a> {
        Box::pin(async move {
            let _ = self.started.send(());
            while !*request.cancellation.borrow_and_update() {
                if request.cancellation.changed().await.is_err() {
                    break;
                }
            }
            Ok(GenerationStep::Aborted {
                reason: Some("cancelled mid-generation".to_owned()),
            })
        })
    }
}

#[tokio::test]
async fn mid_generation_abort_settles_as_aborted_instead_of_faulted() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let engine: Arc<dyn GenerationEngine> = Arc::new(AbortAwareEngine {
        started: started_tx,
    });
    let (tools, _tool_reached) = ScriptedTools::new(None);
    let harness = open(&path, engine, tools);

    let dispatch = submit(&harness, "mid-gen-abort", json!({ "prompt": "long task" }))
        .expect("submit mid-generation abort");
    let task_id = dispatch.task.as_ref().expect("scheduled task").id;

    let scheduler = harness.clone();
    let running = tokio::spawn(async move { scheduler.run_until_idle(4).await });
    started_rx.recv().await.expect("generation started");
    harness.request_abort(task_id).expect("request abort");
    running
        .await
        .expect("scheduler join")
        .expect("scheduler run");

    let record = task(&harness, task_id);
    match &record.state {
        TaskState::Terminal {
            outcome: TaskOutcome::Aborted { reason, .. },
        } => {
            assert_eq!(reason.as_deref(), Some("cancelled mid-generation"));
        }
        other => panic!("mid-generation abort must settle as Aborted, got {other:?}"),
    }
    let submission = harness
        .store()
        .submission(dispatch.submission.id)
        .expect("read submission")
        .expect("submission exists");
    assert_eq!(submission.status, SubmissionStatus::Unanswered);
    assert_eq!(submission.reason.as_deref(), Some("generation_aborted"));
}

#[tokio::test]
async fn mid_generation_abort_when_engine_returns_answer_settles_as_aborted() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let (engine, mut reached) = ScriptedEngine::new(vec![answer_step("late answer")], Some(0));
    let (tools, _tool_reached) = ScriptedTools::new(None);
    let harness = open(&path, engine.clone(), tools);

    let dispatch = submit(
        &harness,
        "mid-gen-late-answer",
        json!({ "prompt": "abort before answer commits" }),
    )
    .expect("submit");
    let task_id = dispatch.task.as_ref().expect("scheduled task").id;

    let scheduler = harness.clone();
    let running = tokio::spawn(async move { scheduler.run_until_idle(4).await });
    reached.recv().await.expect("generation started");
    harness.request_abort(task_id).expect("request abort");
    engine.release.notify_one();
    running
        .await
        .expect("scheduler join")
        .expect("scheduler run");

    let record = task(&harness, task_id);
    assert!(
        matches!(
            record.state,
            TaskState::Terminal {
                outcome: TaskOutcome::Aborted { .. }
            }
        ),
        "expected Aborted, got {:?}",
        record.state
    );
    assert_eq!(
        entry_kinds(&harness),
        vec!["message"],
        "no assistant answer entry should commit after mid-generation abort"
    );
    let submission = harness
        .store()
        .submission(dispatch.submission.id)
        .expect("read submission")
        .expect("submission exists");
    assert_eq!(submission.status, SubmissionStatus::Unanswered);
}

struct MemoAfterAbortTask {
    started: mpsc::UnboundedSender<()>,
    release: Arc<Notify>,
    saw_cancelled_in_abort: Arc<std::sync::atomic::AtomicBool>,
}

impl TaskDefinition for MemoAfterAbortTask {
    fn kind(&self) -> &'static str {
        "test.memo_after_abort"
    }

    fn version(&self) -> u32 {
        1
    }

    fn initial_checkpoint(&self, _input: &Value) -> Result<Value> {
        Ok(Value::Null)
    }

    fn run<'a>(
        &'a self,
        _task: &'a TaskRecord,
        runtime: &'a vanora_core::runtime::storage::durable::TaskRuntime,
    ) -> vanora_core::runtime::storage::durable::TaskFuture<'a> {
        Box::pin(async move {
            let _ = self.started.send(());
            self.release.notified().await;
            // Attempt to write a memo after abort_requested has been persisted.
            runtime
                .memo_or_store("late.memo", json!({ "ok": true }))
                .await?;
            Ok(TaskState::Terminal {
                outcome: TaskOutcome::Completed {
                    result: Value::Null,
                },
            })
        })
    }

    fn abort<'a>(
        &'a self,
        task: &'a TaskRecord,
        runtime: &'a vanora_core::runtime::storage::durable::TaskRuntime,
    ) -> vanora_core::runtime::storage::durable::TaskFuture<'a> {
        Box::pin(async move {
            self.saw_cancelled_in_abort
                .store(runtime.is_cancelled(), Ordering::SeqCst);
            Ok(TaskState::Terminal {
                outcome: TaskOutcome::Aborted {
                    reason: task.abort_reason.clone(),
                    result: None,
                },
            })
        })
    }
}

#[tokio::test]
async fn abort_induced_memo_rejection_settles_as_aborted_not_faulted() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("durable.sqlite");
    let (started_tx, mut started_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let saw_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut registry = TaskRegistry::default();
    registry
        .register(MemoAfterAbortTask {
            started: started_tx,
            release: release.clone(),
            saw_cancelled_in_abort: saw_cancelled.clone(),
        })
        .expect("register custom task");
    let harness = Harness::open(&path, registry, RESTART_LIMIT).expect("open harness");
    let created = harness
        .spawn(
            ROOT_CONVERSATION_ID,
            "test.memo_after_abort",
            Value::Null,
            false,
            false,
        )
        .expect("spawn task");

    let scheduler = harness.clone();
    let running = tokio::spawn(async move { scheduler.run_until_idle(2).await });
    started_rx.recv().await.expect("task started");
    harness.request_abort(created.id).expect("request abort");
    release.notify_one();
    running
        .await
        .expect("scheduler join")
        .expect("scheduler run");

    let record = task(&harness, created.id);
    assert!(
        matches!(
            record.state,
            TaskState::Terminal {
                outcome: TaskOutcome::Aborted { .. }
            }
        ),
        "memo rejection during abort must settle as Aborted, got {:?}",
        record.state
    );
    assert!(
        saw_cancelled.load(Ordering::SeqCst),
        "abort phase must observe cancelled token"
    );
}
