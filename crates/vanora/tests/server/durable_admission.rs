//! The server's Durable task entry point as a client sees it: submit a
//! `vanora.agent` prompt, read the admission record, replay the request ID, and
//! read the persisted transcript through HTTP.

use crate::common;

use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};
use vanora::client::{RemoteDurableTaskSubmission, RemoteServerClient, RemoteServerHttpError};
use vanora::runtime::storage::durable::{
    DurableToolCall, DurableToolContext, DurableToolExecutor, DurableToolFuture, DurableToolResult,
    EntryDraft, EntryHead, GenerationEngine, GenerationFuture, GenerationRequest, GenerationStep,
    ToolReplayPolicy,
};
use vanora::runtime::{SessionStore, ThinkingSelection};
use vanora::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-durable-admission-test-token";
const AGENT_TASK_KIND: &str = "vanora.agent";
const GENERATION_TASK_KIND: &str = "vanora.generation";

struct AnswerOnce;

impl GenerationEngine for AnswerOnce {
    fn generate<'a>(&'a self, _request: GenerationRequest) -> GenerationFuture<'a> {
        Box::pin(async {
            Ok(GenerationStep::Answer {
                entry: EntryDraft {
                    kind: "message".to_owned(),
                    model: Some(vec![json!({
                        "type": "assistant",
                        "payload": { "text": "done", "tool_calls": [] },
                    })]),
                    data: None,
                    head: Some(EntryHead::SelfEntry),
                    edits: Vec::new(),
                },
                result: json!({ "text": "done" }),
            })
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
        Box::pin(async {
            Ok(DurableToolResult {
                output: Value::Null,
                is_error: false,
                model: Vec::new(),
            })
        })
    }
}

fn agent_submission(prompt: &str) -> RemoteDurableTaskSubmission {
    RemoteDurableTaskSubmission::new(AGENT_TASK_KIND, json!({ "prompt": prompt }))
}

#[tokio::test]
async fn client_submits_replays_and_reads_a_durable_agent_admission() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let sessions = SessionManager::new(
        SessionStore::project(directory.path()),
        common::test_config(
            directory.path(),
            "test-model",
            ThinkingSelection::Unspecified,
        ),
    );
    let durable = DurableManager::open_with_backends(
        directory.path().join("durable.sqlite"),
        Arc::new(AnswerOnce),
        Arc::new(NoTools),
    )
    .expect("open Durable");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind server");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(serve(
        listener,
        sessions,
        durable,
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));
    let client = RemoteServerClient::new(&url, OWNER_TOKEN).expect("owner client");

    let kinds = client.list_durable_task_kinds().await.expect("task kinds");
    assert!(
        kinds
            .iter()
            .any(|kind| kind.kind == AGENT_TASK_KIND && kind.version == 1),
        "{kinds:?}"
    );

    let mut submission = agent_submission("say done");
    submission.request_id = Some("req-1".to_owned());
    let admission = client
        .submit_durable_task(&submission)
        .await
        .expect("submit agent task");
    assert_eq!(admission.task.kind, GENERATION_TASK_KIND);
    let record = admission.submission.as_ref().expect("submission");
    assert_eq!(record.request_id.as_deref(), Some("req-1"));
    assert_eq!(record.payload, Some(json!({ "prompt": "say done" })));
    assert_eq!(record.task_id, Some(admission.task.id));
    let placed = admission.entry.as_ref().expect("placed entry");
    assert_eq!(Some(placed.id), record.entry);
    assert_eq!(placed.kind, "message");
    assert_eq!(
        placed.model.as_ref().expect("model-facing entry")[0]["type"],
        json!("user")
    );

    let replay = client
        .submit_durable_task(&submission)
        .await
        .expect("replay submission");
    assert_eq!(replay.task.id, admission.task.id);
    assert_eq!(
        replay.submission.as_ref().map(|record| record.id),
        Some(record.id)
    );

    let mut conflict = submission.clone();
    conflict.input = json!({ "prompt": "different work" });
    let error = client
        .submit_durable_task(&conflict)
        .await
        .expect_err("different content must conflict");
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .expect("HTTP error")
            .status(),
        409,
        "{error:#}"
    );

    let mut restart_conflict = submission.clone();
    restart_conflict.abandon_on_restart = true;
    let error = client
        .submit_durable_task(&restart_conflict)
        .await
        .expect_err("different abandonOnRestart must conflict");
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .expect("HTTP error")
            .status(),
        409,
        "{error:#}"
    );

    let mut background_conflict = submission.clone();
    background_conflict.background = true;
    let error = client
        .submit_durable_task(&background_conflict)
        .await
        .expect_err("agent background replay must conflict");
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .expect("HTTP error")
            .status(),
        409,
        "{error:#}"
    );

    let mut direct_with_agent_key = RemoteDurableTaskSubmission::new(
        "server.wait_for_signal",
        json!({ "signal": "approve", "key": "agent-key" }),
    );
    direct_with_agent_key.request_id = Some("req-1".to_owned());
    let error = client
        .submit_durable_task(&direct_with_agent_key)
        .await
        .expect_err("direct task must not reuse an agent request ID");
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .expect("HTTP error")
            .status(),
        409,
        "{error:#}"
    );

    let mut direct = RemoteDurableTaskSubmission::new(
        "server.wait_for_signal",
        json!({ "signal": "approve", "key": "direct-key" }),
    );
    direct.request_id = Some("req-direct".to_owned());
    let direct_admission = client
        .submit_durable_task(&direct)
        .await
        .expect("submit direct task");
    assert_eq!(direct_admission.task.kind, "server.wait_for_signal");
    let mut agent_with_direct_key = agent_submission("reuse a direct task key");
    agent_with_direct_key.request_id = Some("req-direct".to_owned());
    let error = client
        .submit_durable_task(&agent_with_direct_key)
        .await
        .expect_err("agent submission must not reuse a direct task request ID");
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .expect("HTTP error")
            .status(),
        409,
        "{error:#}"
    );
    assert_eq!(
        client.list_durable_tasks().await.expect("list tasks").len(),
        2,
        "cross-kind conflicts must not admit another task"
    );

    let task = timeout(Duration::from_secs(10), async {
        loop {
            let task = client
                .get_durable_task(admission.task.id)
                .await
                .expect("read task");
            if task.state["status"] == json!("terminal") {
                break task;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the scheduled task settles");
    assert_eq!(task.state["outcome"]["status"], json!("completed"));
    let answer = task.state["outcome"]["result"]["answerEntryId"]
        .as_i64()
        .expect("answer entry id");

    let entries = client
        .get_durable_conversation_entries(admission.task.conversation_id)
        .await
        .expect("read transcript");
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.kind.as_str())
            .collect::<Vec<_>>(),
        vec!["message", "message"]
    );
    assert_eq!(entries[0].id, placed.id);
    assert_eq!(Some(entries[1].id), Some(answer));

    let settled = client
        .get_durable_submission(record.id)
        .await
        .expect("read submission");
    assert_eq!(settled.status, "done");
    assert_eq!(settled.answer, Some(answer));
    assert_eq!(settled.task_id, Some(admission.task.id));
    assert_eq!(settled.entry, Some(placed.id));

    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn server_starts_without_durable_routes_when_the_store_is_unavailable() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let sessions = SessionManager::new(
        SessionStore::project(directory.path()),
        common::test_config(
            directory.path(),
            "test-model",
            ThinkingSelection::Unspecified,
        ),
    );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind server");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(vanora::server::serve_without_durable(
        listener,
        sessions,
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));
    let client = RemoteServerClient::new(&url, OWNER_TOKEN).expect("owner client");

    let health = client.health().await.expect("server health");
    assert_eq!(health.status, "ok");
    let error = client
        .list_durable_task_kinds()
        .await
        .expect_err("Durable routes are disabled");
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .expect("HTTP error")
            .status(),
        404,
        "{error:#}"
    );

    server.abort();
    let _ = server.await;
}
