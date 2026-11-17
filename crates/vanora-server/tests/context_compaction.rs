mod common;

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
use vanora_client::{RemoteServerClient, RemoteSessionReader, RemoteSessionWriter};
use vanora_core::{ProviderApi, RunConfig, SessionMetadata, SessionStore, ThinkingSelection};
use vanora_protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, SessionRunOutcome, SessionRunSummary,
    SessionSnapshotResponse,
};
use vanora_server::{DurableManager, SessionManager, serve};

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
        "message": "This request exceeds the maximum context length."
    }});
    let failed_reply = format!("{}data: {overflow}\n\n", text_chunk(FAILED_TEXT));
    let model = ModelStub::start([failed_reply, completion(SUMMARY), completion(FINAL_TEXT)]).await;
    let server = TestServer::start(directory.path(), model.config(directory.path())).await;
    let client = server.client();
    let session = client.create_session().await.expect("create session");
    let (mut writer, mut reader) = client
        .connect_session(&session)
        .await
        .expect("connect session")
        .into_parts();
    let run_id = prompt(&mut writer, &mut reader, "overflow", &input).await;

    let start = next_event(&mut reader, "compaction_start").await;
    assert_eq!(start["reason"], "overflow");
    assert_eq!(start["runId"], run_id);
    let end = next_event(&mut reader, "compaction_end").await;
    assert_eq!(end["reason"], "overflow");
    assert_eq!(end["runId"], run_id);
    assert_eq!(end["aborted"], false);
    assert_eq!(end["will_retry"], true);
    assert!(end["error_message"].is_null());
    assert_eq!(end["result"]["retainedMessages"], 0);
    assert!(end["result"]["firstKeptEntryId"].is_null());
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
    assert_eq!(
        snapshot.last_run,
        Some(SessionRunSummary {
            run_id,
            outcome: SessionRunOutcome::Completed,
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
        completion(HISTORY_SUMMARY),
        completion(TURN_SUMMARY),
        completion("The comparison is complete."),
    ])
    .await;
    let config = model.config(directory.path());
    let server = TestServer::start(directory.path(), config.clone()).await;
    let client = server.client();
    let session = id.to_string();
    let (mut writer, mut reader) = client
        .connect_session(&session)
        .await
        .expect("connect source session")
        .into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Compact {
            id: Some("compact".to_owned()),
            custom_instructions: None,
        }))
        .await
        .expect("compact over WebSocket");
    let compaction = assert_success(&mut reader, "compact").await;
    assert_eq!(compaction["firstKeptEntryId"], call.id.to_string());
    assert_eq!(compaction["retainedMessages"], 2);
    let summary = compaction["summary"].as_str().expect("manual summary");
    assert!(summary.contains(HISTORY_SUMMARY));
    assert!(summary.contains(TURN_SUMMARY));

    let compacted = client.session_snapshot(&session).await.expect("snapshot");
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
    let (mut writer, mut reader) = client
        .connect_session(&session)
        .await
        .expect("connect restarted session")
        .into_parts();
    let run_id = prompt(&mut writer, &mut reader, "continue", FOLLOW_UP).await;
    assert_completed(&mut reader, "continue", &run_id).await;

    let requests = model.take_requests();
    assert_eq!(requests.len(), 3, "two summary calls and one follow-up");
    let history_prompt = summary_prompt(&requests[0]);
    let turn_prompt = summary_prompt(&requests[1]);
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
    let messages = provider_context(&requests[2]);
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

fn checkpoint(snapshot: &SessionSnapshotResponse) -> Value {
    let payload = snapshot
        .entries
        .entries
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
    receive(reader, id, |record| match record {
        RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id) => {
            assert!(response.success, "{:?}", response.error);
            Some(response.data.expect("response data"))
        }
        _ => None,
    })
    .await
}

async fn next_event(reader: &mut RemoteSessionReader, event_type: &str) -> Value {
    receive(reader, event_type, |record| match record {
        RpcOutputRecord::SessionEvent(envelope) if envelope.event["type"] == event_type => {
            Some(envelope.event)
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

async fn model_reply(
    State(traffic): State<Arc<Mutex<ModelTraffic>>>,
    Json(request): Json<Value>,
) -> Response {
    let mut traffic = traffic.lock().expect("model traffic");
    traffic.requests.push(request);
    match traffic.replies.pop_front() {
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
