use crate::common;

use std::{
    collections::VecDeque,
    net::Ipv4Addr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use common::test_config;
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};
use vanora::client::{RemoteServerClient, RemoteSessionReader, RemoteSessionWriter};
use vanora::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse, SessionCompactionOutcome,
    SessionCompactionSummary, SessionEventEnvelope, SessionRunOutcome, SessionRunSummary,
    SessionSnapshotResponse,
};
use vanora::runtime::{ProviderApi, RunConfig, SessionMetadata, SessionStore, ThinkingSelection};
use vanora::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "vanora-compaction-test-owner-token";
const PROVIDER: &str = "openrouter";
const MODEL: &str = "openai/gpt-4o-mini";
const WAIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn overflow_summarizes_the_failed_turn_and_retries_with_compacted_context() {
    const FAILED_TEXT: &str = "This incomplete answer must stay out of model context.";
    const SUMMARY: &str = "The user wants a concise review of a long fixture.";
    const FINAL_TEXT: &str = "The fixture review is complete.";

    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    // The original input exceeds the 20,000-token retained tail budget while
    // staying below the model's proactive context compaction threshold.
    let input = "Fixture input to compact. ".repeat(3_500);
    let overflow = json!({"error": {
        "type": "invalid_request_error",
        "code": "context_length_exceeded",
        "message": "Your input exceeds the context window of this model."
    }});
    let failed_reply = format!("{}data: {overflow}\n\n", text_chunk(FAILED_TEXT));
    let model = ModelStub::start([failed_reply, completion(SUMMARY), completion(FINAL_TEXT)]).await;
    let (summarizing, finish_summary) = model.pause_reply(1);
    let server = TestServer::start(directory.path(), model.config(directory.path())).await;
    let client = server.client();
    let session = client.create_session().await.expect("create session");
    let (mut writer, mut reader) = client
        .connect_session(&session)
        .await
        .expect("connect session")
        .into_parts();
    let run_id = prompt(&mut writer, &mut reader, "overflow", &input).await;

    let start = next_session_event(&mut reader, "compaction_start").await;
    assert_eq!(start.event["reason"], "overflow");
    assert_eq!(start.event["runId"], run_id);
    assert!(start.event.get("commandId").is_none());
    wait_for_summary(summarizing).await;
    writer.close().await.expect("disconnect during summary");
    drop((writer, reader));

    let before = active_compaction_snapshot(&client, &session, &start).await;
    let (mut writer, mut reader) = reconnect_while_compacting(&client, &session, &before).await;
    finish_summary.send(()).expect("finish overflow summary");
    let end = resumed_compaction_end(&mut reader, &before, false).await;
    assert_eq!(end["reason"], "overflow");
    assert_eq!(end["runId"], run_id);
    assert_eq!(end["aborted"], false);
    assert_eq!(end["willRetry"], true);
    assert!(end.get("errorMessage").is_none());
    assert!(end["result"].get("firstKeptEntryId").is_none());
    let summary = end["result"]["summary"].as_str().expect("overflow summary");
    assert!(summary.contains(SUMMARY));
    assert_completed(&mut reader, "overflow", &run_id).await;

    let requests = model.take_requests();
    assert_eq!(requests.len(), 3, "initial request, summary, and retry");
    let [initial, summarize, retry] = requests.as_slice() else {
        unreachable!("checked request count");
    };
    assert!(!initial["tools"].as_array().expect("agent tools").is_empty());
    let initial_context = provider_context(initial);
    assert_eq!(initial_context.len(), 1);
    assert_eq!(initial_context[0]["role"], "user");
    assert!(initial_context[0]["content"] == input.as_str());
    let summary_prompt = summary_prompt(summarize);
    assert!(summary_prompt.contains("an earlier part of the current user turn"));
    assert!(summary_prompt.contains(input.trim_end()));
    assert!(!summary_prompt.contains(FAILED_TEXT));
    let retry_context = provider_context(retry);
    assert_eq!(retry_context.len(), 1);
    assert_eq!(retry_context[0]["role"], "user");
    let retry_text = retry_context[0]["content"]
        .as_str()
        .expect("compacted request text");
    assert!(retry_text.contains(SUMMARY));
    assert!(!retry_text.contains("Fixture input to compact."));
    assert!(!retry_text.contains(FAILED_TEXT));

    let snapshot = client.session_snapshot(&session).await.expect("snapshot");
    assert_compaction_settled(
        &snapshot,
        &before,
        SessionCompactionOutcome::Completed,
        true,
    );
    assert_eq!(
        snapshot.last_run,
        Some(SessionRunSummary {
            run_id,
            outcome: SessionRunOutcome::Completed,
            silent: false,
        })
    );
    let entries = &snapshot.entries.entries;
    assert!(entries.iter().any(|entry| {
        entry["data"]["type"] == "user_at" && entry["data"]["payload"]["text"] == input.as_str()
    }));
    let failed = entries
        .iter()
        .find(|entry| entry["data"]["payload"]["stop_reason"] == "error")
        .expect("failed assistant persisted");
    assert_eq!(failed["data"]["payload"]["text"], FAILED_TEXT);
    assert!(entries.iter().any(|entry| {
        entry["kind"] == "context_edit"
            && entry["data"]["reason"] == "overflow_recovery"
            && entry["data"]["excludeEntryIds"] == json!([failed["id"]])
    }));
    assert_eq!(checkpoint(&snapshot)["summary"], summary);
    assert!(entries.iter().any(|entry| {
        entry["data"]["type"] == "assistant" && entry["data"]["payload"]["text"] == FINAL_TEXT
    }));

    writer.close().await.expect("close session connection");
    server.stop().await;
}

#[tokio::test]
async fn compact_during_a_running_prompt_aborts_the_run_and_completes() {
    const PROMPT: &str = "Summarize this work while I keep typing.";
    const SUMMARY: &str = "The user asked for a summary while the prompt was running.";

    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let earlier_answer = "Earlier answer that remains in history. ".repeat(5_000);
    let model = ModelStub::start([
        completion(&earlier_answer),
        completion("Partial answer that the abort must discard."),
        completion(SUMMARY),
    ])
    .await;
    let (requested, _release) = model.pause_reply(1);
    let server = TestServer::start(directory.path(), model.config(directory.path())).await;
    let client = server.client();
    let session = client.create_session().await.expect("create session");
    let (mut writer, mut reader) = client
        .connect_session(&session)
        .await
        .expect("connect session")
        .into_parts();

    let first_run = prompt(&mut writer, &mut reader, "earlier", "Earlier prompt.").await;
    assert_completed(&mut reader, "earlier", &first_run).await;
    let run_id = prompt(&mut writer, &mut reader, "long-running", PROMPT).await;
    wait_for_summary(requested).await;
    start_manual_compaction(&mut writer, "compact-while-running").await;

    let compaction = assert_success(&mut reader, "compact-while-running").await;
    let summary = compaction["summary"].as_str().expect("manual summary");
    assert!(summary.contains(SUMMARY));
    assert_eq!(compaction["retainedMessages"], 3);

    let snapshot = client.session_snapshot(&session).await.expect("snapshot");
    assert_eq!(
        snapshot.last_run,
        Some(SessionRunSummary {
            run_id,
            outcome: SessionRunOutcome::Aborted,
            silent: false,
        })
    );
    assert_eq!(snapshot.state.is_compacting, Some(false));
    assert!(snapshot.active_compaction.is_none());
    assert_eq!(
        snapshot
            .last_compaction
            .as_ref()
            .expect("last compaction")
            .outcome,
        SessionCompactionOutcome::Completed
    );

    let requests = model.take_requests();
    assert_eq!(
        requests.len(),
        3,
        "earlier prompt, aborted prompt, and summary request"
    );
    assert_eq!(
        provider_context(&requests[0])
            .last()
            .expect("earlier prompt context")["content"],
        "Earlier prompt."
    );
    assert_eq!(
        provider_context(&requests[1])
            .last()
            .expect("running prompt context")["content"],
        PROMPT
    );
    let summary_prompt = summary_prompt(&requests[2]);
    assert!(summary_prompt.contains("Earlier prompt."));
    assert!(!summary_prompt.contains("Partial answer that the abort must discard."));

    writer.close().await.expect("close session connection");
    server.stop().await;
}

#[tokio::test]
async fn manual_compaction_keeps_the_tool_exchange_across_server_restart() {
    const OLD_PROMPT: &str = "Compare the original fixture and its reference manifest.";
    const OLD_ANSWER: &str = "The manifest has three entries.";
    const TURN_PREFIX: &str = "Check the revision against the manifest.";
    const TOOL_ID: &str = "call_read_revision";
    const EXCLUDED_TEXT: &str = "Incomplete result excluded by a previous context edit.";
    const HISTORY_SUMMARY: &str = "The three-entry reference manifest is ready.";
    const TURN_SUMMARY: &str = "The user asked to check the revised fixture.";
    const FOLLOW_UP: &str = "Continue with the fixture comparison.";

    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let store = SessionStore::project(directory.path());
    let id = store
        .create(SessionMetadata::new(json!({
            "provider": PROVIDER, "model": MODEL, "api": "openai-completions"
        })))
        .expect("create source session")
        .id;
    let tool_result = "Revised fixture contents to retain. ".repeat(2_400);
    let append = |kind, value| store.append(id, kind, value).expect("seed session entry");
    append("message", json!({"type": "user", "payload": OLD_PROMPT}));
    append(
        "message",
        json!({"type": "assistant", "payload": {"text": OLD_ANSWER, "tool_calls": []}}),
    );
    append("message", json!({"type": "user", "payload": TURN_PREFIX}));
    let call = append(
        "message",
        json!({"type": "assistant", "payload": {"text": "", "tool_calls": [
            {"id": TOOL_ID, "name": "read", "input": {"path": "revision.txt"}}
        ]}}),
    );
    let result = append(
        "message",
        json!({"type": "tool_result", "payload": {
            "id": TOOL_ID, "content": tool_result, "is_error": false
        }}),
    );
    let excluded = append(
        "message",
        json!({"type": "assistant", "payload": {
            "text": EXCLUDED_TEXT, "tool_calls": [], "stop_reason": "error"
        }}),
    );
    let edit = append(
        "context_edit",
        json!({"excludeEntryIds": [excluded.id.to_string()], "reason": "auto_retry"}),
    );

    let model = ModelStub::start([
        completion("Cancelled compaction should never be persisted."),
        completion(HISTORY_SUMMARY),
        completion(TURN_SUMMARY),
        completion("The comparison is complete."),
    ])
    .await;
    let (summarizing, blocked_summary) = model.pause_reply(0);
    let config = model.config(directory.path());
    let server = TestServer::start(directory.path(), config.clone()).await;
    let client = server.client();
    let session = id.to_string();
    let (mut writer, mut reader) = client
        .connect_session(&session)
        .await
        .expect("connect source session")
        .into_parts();
    start_manual_compaction(&mut writer, "aborted-compact").await;
    let start = next_session_event(&mut reader, "compaction_start").await;
    assert_eq!(start.event["reason"], "manual");
    assert_eq!(start.event["commandId"], "aborted-compact");
    assert!(start.event.get("runId").is_none());
    wait_for_summary(summarizing).await;
    writer
        .close()
        .await
        .expect("disconnect the initiating client");
    drop((writer, reader));

    let before_abort = active_compaction_snapshot(&client, &session, &start).await;
    let (mut writer, mut reader) =
        reconnect_while_compacting(&client, &session, &before_abort).await;
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Abort {
            id: Some("abort-summary".to_owned()),
        }))
        .await
        .expect("abort after reconnect");
    let end = resumed_compaction_end(&mut reader, &before_abort, false).await;
    assert_eq!(end["aborted"], true);
    assert_eq!(end["outcome"], "aborted");
    assert!(end.get("result").is_none());
    assert!(response_for(&mut reader, "abort-summary").await.success);
    drop(blocked_summary);
    let aborted = client
        .session_snapshot(&session)
        .await
        .expect("aborted snapshot");
    assert_compaction_settled(
        &aborted,
        &before_abort,
        SessionCompactionOutcome::Aborted,
        false,
    );
    assert_eq!(aborted.state.is_busy, Some(false));
    assert_eq!(aborted.entries, before_abort.entries);

    let (summarizing, finish_summary) = model.pause_reply(1);
    start_manual_compaction(&mut writer, "compact").await;
    let start = next_session_event(&mut reader, "compaction_start").await;
    assert_eq!(start.event["reason"], "manual");
    assert_eq!(start.event["commandId"], "compact");
    assert_ne!(start.event["compactionId"], end["compactionId"]);
    wait_for_summary(summarizing).await;
    let before = active_compaction_snapshot(&client, &session, &start).await;
    assert_eq!(before.last_compaction, aborted.last_compaction);
    finish_summary.send(()).expect("finish manual summary");

    let compaction = assert_success(&mut reader, "compact").await;
    assert_eq!(compaction["firstKeptEntryId"], call.id.to_string());
    assert_eq!(compaction["retainedMessages"], 2);
    let summary = compaction["summary"].as_str().expect("manual summary");
    assert!(summary.contains(HISTORY_SUMMARY));
    assert!(summary.contains(TURN_SUMMARY));
    writer
        .close()
        .await
        .expect("close before replaying compaction");
    drop((writer, reader));

    let (mut writer, mut reader) = client
        .connect_session_after(&session, Some(before.cursor))
        .await
        .expect("resume from the active compaction cursor")
        .into_parts();
    let end = resumed_compaction_end(&mut reader, &before, true).await;
    assert_eq!(end["outcome"], "completed");
    assert_eq!(end["result"]["summary"], summary);
    let compacted = client.session_snapshot(&session).await.expect("snapshot");
    assert_compaction_settled(
        &compacted,
        &before,
        SessionCompactionOutcome::Completed,
        false,
    );
    assert_eq!(checkpoint(&compacted)["summary"], summary);
    for entry in [&call, &result, &excluded, &edit] {
        assert!(compacted.entries.entries.iter().any(|original| {
            original["id"] == entry.id.to_string() && original["data"] == entry.data
        }));
    }
    writer.close().await.expect("close session before restart");
    server.stop().await;

    let reopened = TestServer::start(directory.path(), config).await;
    let client = reopened.client();
    let restored = client
        .session_snapshot(&session)
        .await
        .expect("restore compacted snapshot");
    assert_eq!(restored.entries, compacted.entries);
    assert_eq!(restored.state.is_compacting, Some(false));
    assert!(restored.active_compaction.is_none());
    assert!(restored.last_compaction.is_none());
    let (mut writer, mut reader) = client
        .connect_session(&session)
        .await
        .expect("connect restarted session")
        .into_parts();
    let run_id = prompt(&mut writer, &mut reader, "continue", FOLLOW_UP).await;
    assert_completed(&mut reader, "continue", &run_id).await;

    let requests = model.take_requests();
    let [cancelled, history, turn, follow_up] = requests.as_slice() else {
        panic!("expected a cancelled summary, two summaries and one follow-up");
    };
    let history_prompt = summary_prompt(history);
    assert_eq!(summary_prompt(cancelled), history_prompt);
    let turn_prompt = summary_prompt(turn);
    assert!(history_prompt.contains(OLD_PROMPT));
    assert!(history_prompt.contains(OLD_ANSWER));
    assert!(!history_prompt.contains(TURN_PREFIX));
    assert!(turn_prompt.contains(TURN_PREFIX));
    assert!(!turn_prompt.contains(OLD_PROMPT));
    for prompt in [history_prompt, turn_prompt] {
        assert!(!prompt.contains(TOOL_ID));
        assert!(!prompt.contains("Revised fixture contents to retain."));
        assert!(!prompt.contains(EXCLUDED_TEXT));
    }
    let messages = provider_context(follow_up);
    assert_eq!(messages.len(), 4, "checkpoint, tool exchange, follow-up");
    assert_eq!(messages[0]["role"], "user");
    let checkpoint_text = messages[0]["content"].as_str().expect("checkpoint text");
    assert!(checkpoint_text.contains(HISTORY_SUMMARY));
    assert!(checkpoint_text.contains(TURN_SUMMARY));
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["tool_calls"][0]["id"], TOOL_ID);
    assert_eq!(messages[1]["tool_calls"][0]["function"]["name"], "read");
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], TOOL_ID);
    assert!(messages[2]["content"] == tool_result.as_str());
    assert_eq!(messages[3], json!({"role": "user", "content": FOLLOW_UP}));

    writer.close().await.expect("close restarted session");
    reopened.stop().await;
}

async fn start_manual_compaction(writer: &mut RemoteSessionWriter, id: &str) {
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Compact {
            id: Some(id.to_owned()),
            custom_instructions: None,
        }))
        .await
        .expect("compact over WebSocket");
}

async fn active_compaction_snapshot(
    client: &RemoteServerClient,
    session: &str,
    start: &SessionEventEnvelope,
) -> SessionSnapshotResponse {
    let snapshot = timeout(WAIT, client.session_snapshot(session))
        .await
        .expect("snapshot while compaction is paused")
        .expect("read live snapshot");
    assert_eq!(snapshot.cursor, start.cursor);
    assert_eq!(snapshot.state.is_compacting, Some(true));
    assert_eq!(snapshot.state.is_busy, Some(true));
    let active = snapshot
        .active_compaction
        .as_ref()
        .expect("active compaction");
    assert!(!active.compaction_id.is_empty());
    assert_eq!(start.event["compactionId"], active.compaction_id);
    assert_eq!(start.event["reason"], json!(active.reason));
    assert_eq!(start.event["runId"], json!(active.run_id));
    assert_eq!(start.event["commandId"], json!(active.command_id));
    snapshot
}

async fn reconnect_while_compacting(
    client: &RemoteServerClient,
    session: &str,
    snapshot: &SessionSnapshotResponse,
) -> (RemoteSessionWriter, RemoteSessionReader) {
    let (mut writer, mut reader) = client
        .connect_session_after(session, Some(snapshot.cursor))
        .await
        .expect("connect from the compaction snapshot cursor")
        .into_parts();
    receive(&mut reader, "the resumed stream", |record| match record {
        RpcOutputRecord::SessionEvent(event) => match event.event["type"].as_str() {
            Some("server_event_stream_ready") => {
                assert_eq!(event.cursor, snapshot.cursor);
                Some(())
            }
            Some("compaction_start") => panic!("snapshot already covered compaction start"),
            Some("server_resync_required") => panic!("unexpected gap after the snapshot cursor"),
            _ => None,
        },
        _ => None,
    })
    .await;
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some("compacting-state".to_owned()),
        }))
        .await
        .expect("query state during compaction");
    let state = assert_success(&mut reader, "compacting-state").await;
    assert_eq!(state["isCompacting"], true);
    (writer, reader)
}

async fn resumed_compaction_end(
    reader: &mut RemoteSessionReader,
    snapshot: &SessionSnapshotResponse,
    replayed: bool,
) -> Value {
    let active = snapshot
        .active_compaction
        .as_ref()
        .expect("active compaction");
    receive(reader, "resumed compaction end", |record| match record {
        RpcOutputRecord::SessionEvent(end) => match end.event["type"].as_str() {
            Some("compaction_end") => {
                assert_eq!(end.replayed, replayed);
                assert!(end.cursor > snapshot.cursor);
                assert_eq!(end.event["compactionId"], active.compaction_id);
                assert_eq!(end.event["reason"], json!(active.reason));
                assert_eq!(end.event["runId"], json!(active.run_id));
                assert_eq!(end.event["commandId"], json!(active.command_id));
                Some(end.event)
            }
            Some("compaction_start") => panic!("snapshot already covered compaction start"),
            Some("server_resync_required") => panic!("unexpected gap after the snapshot cursor"),
            _ => None,
        },
        _ => None,
    })
    .await
}

fn assert_compaction_settled(
    snapshot: &SessionSnapshotResponse,
    before: &SessionSnapshotResponse,
    outcome: SessionCompactionOutcome,
    will_retry: bool,
) {
    assert!(snapshot.cursor > before.cursor);
    assert_eq!(snapshot.state.is_compacting, Some(false));
    assert!(snapshot.active_compaction.is_none());
    let summary = SessionCompactionSummary {
        activity: before.active_compaction.clone().expect("active compaction"),
        outcome,
        will_retry,
        error: None,
    };
    assert_eq!(snapshot.last_compaction.as_ref(), Some(&summary));
}

fn checkpoint(snapshot: &SessionSnapshotResponse) -> Value {
    let entries = &snapshot.entries.entries;
    if let Some(entry) = entries.iter().find(|entry| entry["kind"] == "compaction") {
        return entry["data"]["details"]["checkpoint"].clone();
    }
    // Sessions written before Pi-shaped compaction entries stored the
    // checkpoint as a synthetic assistant message.
    let payload = entries
        .iter()
        .map(|entry| &entry["data"]["payload"])
        .find(|payload| payload["stop_reason"] == "vanora_compaction_checkpoint")
        .expect("persisted compaction checkpoint");
    serde_json::from_str(payload["response_id"].as_str().expect("checkpoint data"))
        .expect("decode checkpoint")
}

fn provider_context(request: &Value) -> &[Value] {
    assert_eq!(request["model"], MODEL);
    assert_eq!(request["stream"], true);
    let messages = request["messages"].as_array().expect("provider messages");
    assert_eq!(messages[0]["role"], "system");
    &messages[1..]
}

fn summary_prompt(request: &Value) -> &str {
    assert!(request["tools"].is_null());
    let messages = provider_context(request);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    messages[0]["content"].as_str().expect("summary prompt")
}

async fn prompt(
    writer: &mut RemoteSessionWriter,
    reader: &mut RemoteSessionReader,
    id: &str,
    message: &str,
) -> String {
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some(id.to_owned()),
            message: message.to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        }))
        .await
        .expect("send prompt");
    assert_success(reader, id).await["runId"]
        .as_str()
        .expect("prompt run ID")
        .to_owned()
}

async fn assert_completed(reader: &mut RemoteSessionReader, prompt_id: &str, run_id: &str) {
    let settled = next_event(reader, "session_settled").await;
    assert_eq!(settled["promptId"], prompt_id);
    assert_eq!(settled["runId"], run_id);
    assert_eq!(settled["success"], true, "{settled}");
    assert_eq!(settled["outcome"], json!(SessionRunOutcome::Completed));
}

async fn assert_success(reader: &mut RemoteSessionReader, id: &str) -> Value {
    let response = response_for(reader, id).await;
    assert!(response.success, "{:?}", response.error);
    response.data.expect("response data")
}

async fn response_for(reader: &mut RemoteSessionReader, id: &str) -> RpcResponse {
    receive(reader, id, |record| match record {
        RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id) => Some(response),
        _ => None,
    })
    .await
}

async fn next_event(reader: &mut RemoteSessionReader, event_type: &str) -> Value {
    next_session_event(reader, event_type).await.event
}

async fn next_session_event(
    reader: &mut RemoteSessionReader,
    event_type: &str,
) -> SessionEventEnvelope {
    receive(reader, event_type, |record| match record {
        RpcOutputRecord::SessionEvent(envelope) if envelope.event["type"] == event_type => {
            Some(envelope)
        }
        _ => None,
    })
    .await
}

async fn receive<T>(
    reader: &mut RemoteSessionReader,
    purpose: &str,
    mut select: impl FnMut(RpcOutputRecord) -> Option<T>,
) -> T {
    timeout(WAIT, async {
        loop {
            let record = reader
                .receive_record()
                .await
                .expect("read WebSocket record")
                .expect("server closed WebSocket");
            if let Some(found) = select(record) {
                return found;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {purpose}"))
}

fn text_chunk(text: &str) -> String {
    chunk(json!({"role": "assistant", "content": text}), None)
}

fn chunk(delta: Value, finish_reason: Option<&str>) -> String {
    let value = json!({
        "id": "context-compaction-test",
        "object": "chat.completion.chunk",
        "model": MODEL,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
    });
    format!("data: {value}\n\n")
}

fn completion(text: &str) -> String {
    format!(
        "{}{}data: [DONE]\n\n",
        text_chunk(text),
        chunk(json!({}), Some("stop"))
    )
}

struct ModelTraffic {
    replies: VecDeque<String>,
    requests: Vec<Value>,
    paused_reply: Option<PausedReply>,
}

struct PausedReply {
    request_index: usize,
    requested: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

struct ModelStub {
    url: String,
    traffic: Arc<Mutex<ModelTraffic>>,
    task: JoinHandle<()>,
}

impl ModelStub {
    async fn start(replies: impl IntoIterator<Item = String>) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind model stub");
        let url = format!(
            "http://{}/v1",
            listener.local_addr().expect("model address")
        );
        let traffic = Arc::new(Mutex::new(ModelTraffic {
            replies: replies.into_iter().collect(),
            requests: Vec::new(),
            paused_reply: None,
        }));
        let routes = Router::new()
            .route("/v1/chat/completions", post(model_reply))
            .with_state(Arc::clone(&traffic));
        let task = tokio::spawn(async move {
            axum::serve(listener, routes)
                .await
                .expect("serve model stub")
        });
        Self { url, traffic, task }
    }

    fn pause_reply(&self, request_index: usize) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (requested, started) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        let mut traffic = self.traffic.lock().expect("model traffic");
        assert!(traffic.paused_reply.is_none());
        assert!(request_index >= traffic.requests.len());
        traffic.paused_reply = Some(PausedReply {
            request_index,
            requested,
            release,
        });
        (started, resume)
    }

    fn config(&self, directory: &Path) -> RunConfig {
        let mut config = test_config(directory, MODEL, ThinkingSelection::Unspecified);
        config.provider = PROVIDER.parse().expect("OpenRouter provider");
        config.api = Some(ProviderApi::OpenAiCompletions);
        config.base_url = Some(self.url.clone());
        config.base_url_override = Some(self.url.clone());
        config
    }

    fn take_requests(&self) -> Vec<Value> {
        let mut traffic = self.traffic.lock().expect("model traffic");
        assert!(traffic.replies.is_empty(), "unconsumed model replies");
        std::mem::take(&mut traffic.requests)
    }
}

impl Drop for ModelStub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn wait_for_summary(summarizing: oneshot::Receiver<()>) {
    timeout(WAIT, summarizing)
        .await
        .expect("summary request timeout")
        .expect("summary request reached the provider");
}

async fn model_reply(
    State(traffic): State<Arc<Mutex<ModelTraffic>>>,
    Json(request): Json<Value>,
) -> Response {
    let (reply, pause) = {
        let mut traffic = traffic.lock().expect("model traffic");
        let request_index = traffic.requests.len();
        traffic.requests.push(request);
        let pause = if traffic
            .paused_reply
            .as_ref()
            .is_some_and(|pause| pause.request_index == request_index)
        {
            traffic.paused_reply.take()
        } else {
            None
        };
        (traffic.replies.pop_front(), pause)
    };
    if let Some(pause) = pause {
        let _ = pause.requested.send(());
        let _ = pause.release.await;
    }
    match reply {
        // Exercise connection setup for summary requests as well as prompts.
        Some(reply) => (
            [
                (header::CONTENT_TYPE, "text/event-stream"),
                (header::CONNECTION, "close"),
            ],
            reply,
        )
            .into_response(),
        None => (StatusCode::BAD_REQUEST, "unexpected request to model stub").into_response(),
    }
}

struct TestServer {
    url: String,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl TestServer {
    async fn start(directory: &Path, config: RunConfig) -> Self {
        let directory = directory.to_path_buf();
        let (ready, address) = oneshot::channel();
        let (shutdown, stopping) = oneshot::channel();
        // The listener and its database handles belong to this runtime. Run the
        // server on a worker with the default Tokio stack size, as in the CLI.
        let task = tokio::task::spawn_blocking(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("build server runtime")
                .block_on(async move {
                    let sessions = SessionManager::new(SessionStore::project(&directory), config);
                    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                        .await
                        .expect("bind server");
                    let url = format!("http://{}", listener.local_addr().expect("local address"));
                    let durable = DurableManager::open(directory.join("durable.sqlite"))
                        .expect("open Durable");
                    ready.send(url).expect("report server address");
                    tokio::select! {
                        result = serve(
                            listener,
                            sessions.clone(),
                            durable,
                            OWNER_TOKEN.to_owned(),
                            directory.join("grants.sqlite"),
                        ) => panic!("test server stopped early: {result:?}"),
                        _ = stopping => {},
                    }
                    sessions.shutdown_workers().await.expect("stop workers");
                });
        });
        let url = timeout(WAIT, address)
            .await
            .expect("server startup timeout")
            .expect("server address");
        Self {
            url,
            shutdown,
            task,
        }
    }

    fn client(&self) -> RemoteServerClient {
        RemoteServerClient::new(&self.url, OWNER_TOKEN).expect("build remote client")
    }

    async fn stop(self) {
        self.shutdown.send(()).expect("stop server");
        timeout(WAIT, self.task)
            .await
            .expect("server shutdown timeout")
            .expect("join server runtime");
    }
}
