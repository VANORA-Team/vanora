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
use vanora_core::protocol::{
    RpcCommand, RpcCycleDirection, RpcInputRecord, RpcOutputRecord, RpcResponse,
};
use vanora_core::remote::{RemotePeer, RemoteSessionReader, RemoteSessionWriter};
use vanora_core::runtime::{
    ProviderApi, RunConfig, ScopedModel, SessionStore, ThinkingLevel, ThinkingSelection,
};
use vanora_core::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "vanora-live-model-switch-test-owner-token";
const PROVIDER: &str = "openrouter";
const FIRST_MODEL: &str = "openai/gpt-4o-mini";
const SECOND_MODEL: &str = "openai/gpt-4o";
const CYCLE_FIRST_MODEL: &str = "openai/gpt-6.1-sol";
const CYCLE_SECOND_MODEL: &str = "openai/gpt-6-astra";
const WAIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn recover_unavailable_saved_model_before_attaching() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let model = ModelStub::start([completion("Continued.")]).await;
    let store = SessionStore::project(directory.path());
    let id = common::saved_session(&store, directory.path(), "removed-model");
    let leaf = store.load(id).unwrap().active_leaf.unwrap();
    let server = TestServer::start(directory.path(), model.config(directory.path())).await;
    let client = reqwest::Client::new();
    let url = format!("{}/v2/sessions/{id}", server.url);
    let recover = |model_id: &str| {
        client
            .put(format!("{url}/model"))
            .bearer_auth(OWNER_TOKEN)
            .json(&json!({
                "provider": PROVIDER, "modelId": model_id, "expectedLeaf": leaf,
            }))
            .send()
    };
    let snapshot = || {
        client
            .get(format!("{url}/snapshot/recent"))
            .bearer_auth(OWNER_TOKEN)
            .send()
    };
    let cold = snapshot().await.unwrap();
    assert_eq!(cold.status(), StatusCode::CONFLICT);
    assert_eq!(
        cold.headers()["x-vanora-error-code"],
        "session_model_unavailable"
    );
    let body: Value = cold.json().await.unwrap();
    assert_eq!(body["recovery"]["model"]["id"], "removed-model");
    assert_eq!(body["recovery"]["leaf"], leaf.to_string());
    assert_eq!(body["recovery"]["entries"][0]["id"], leaf.to_string());
    assert!(!recover("missing").await.unwrap().status().is_success());
    assert_eq!(store.load(id).unwrap().active_leaf, Some(leaf));
    assert_eq!(
        recover(SECOND_MODEL).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        recover(FIRST_MODEL).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let restored: Value = snapshot().await.unwrap().json().await.unwrap();
    assert_eq!(restored["state"]["model"]["id"], SECOND_MODEL);
    assert_eq!(restored["entries"][0]["id"], leaf.to_string());
    let (mut writer, mut reader) = server
        .peer()
        .connect_session(&id.to_string())
        .await
        .unwrap()
        .into_parts();
    prompt(&mut writer, &mut reader, "next", "Continue").await;
    let settled = receive(&mut reader, "continued run", |record| match record {
        RpcOutputRecord::SessionEvent(event) if event.event["type"] == "session_settled" => {
            Some(event)
        }
        _ => None,
    })
    .await;
    assert_eq!(settled.event["success"], true, "{}", settled.event);
    let requests = model.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["model"], SECOND_MODEL);
    assert!(
        requests[0]["messages"]
            .to_string()
            .contains("Saved test history")
    );
    drop((writer, reader));
    server.stop().await;
}

#[tokio::test]
async fn switching_models_during_a_run_uses_the_new_model_and_persists_the_change() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let model = ModelStub::start([completion("First answer."), completion("Second answer.")]).await;
    let (first_request, release_first) = model.pause_reply(0);
    let store = SessionStore::project(directory.path());
    let server = TestServer::start(directory.path(), model.config(directory.path())).await;
    let peer = server.peer();
    let session = peer.create_session().await.expect("create session");
    let (mut writer, mut reader) = peer
        .connect_session(&session)
        .await
        .expect("connect session")
        .into_parts();

    let run_id = prompt(&mut writer, &mut reader, "first-turn", "First turn").await;
    timeout(WAIT, first_request)
        .await
        .expect("first provider request timeout")
        .expect("first provider request reached the stub");

    let follow_up = send_command(
        &mut writer,
        &mut reader,
        "follow-up",
        RpcCommand::FollowUp {
            id: Some("follow-up".to_owned()),
            message: "Second turn".to_owned(),
            images: Vec::new(),
            intent: None,
        },
    )
    .await;
    assert!(follow_up.success, "{:?}", follow_up.error);
    assert_eq!(
        follow_up
            .data
            .as_ref()
            .and_then(|data| data["runId"].as_str()),
        Some(run_id.as_str())
    );

    let switched = send_command(
        &mut writer,
        &mut reader,
        "switch-model",
        RpcCommand::SetModel {
            id: Some("switch-model".to_owned()),
            provider: PROVIDER.to_owned(),
            model_id: SECOND_MODEL.to_owned(),
            fast: None,
        },
    )
    .await;
    assert!(switched.success, "{:?}", switched.error);
    assert_eq!(
        switched.data.as_ref().and_then(|data| data["id"].as_str()),
        Some(SECOND_MODEL)
    );
    assert_eq!(
        switched
            .data
            .as_ref()
            .and_then(|data| data["pending"].as_bool()),
        Some(true),
        "a deferred model switch must be marked pending"
    );

    release_first
        .send(())
        .expect("release first provider request");
    let mut applied = Vec::new();
    let settled = receive(
        &mut reader,
        "settlement after the applied model",
        |record| match record {
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "session_settled" =>
            {
                Some(envelope)
            }
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "session_model_changed" =>
            {
                applied.push(envelope);
                None
            }
            _ => None,
        },
    )
    .await;
    assert_eq!(settled.event["promptId"], "first-turn");
    assert_eq!(settled.event["runId"], run_id);
    assert_eq!(settled.event["success"], true, "{}", settled.event);
    assert_eq!(applied.len(), 1, "expected one applied model event");
    assert_eq!(applied[0].event["model"]["id"], SECOND_MODEL);
    assert_eq!(applied[0].event["promptId"], "first-turn");
    assert_eq!(applied[0].event["runId"], run_id);

    let requests = model.take_requests();
    assert_eq!(requests.len(), 2, "expected one provider request per turn");
    assert_eq!(requests[0]["model"], FIRST_MODEL);
    assert_eq!(requests[1]["model"], SECOND_MODEL, "{}", requests[1]);
    for (request, model) in requests.iter().zip([FIRST_MODEL, SECOND_MODEL]) {
        let prompt = request["messages"][0]["content"].to_string();
        assert!(prompt.contains(model), "{prompt}");
        let transcript = request["messages"].to_string();
        assert_eq!(transcript.matches("<model provider=").count(), 1);
    }
    assert!(
        !requests[1]["messages"][0]["content"]
            .to_string()
            .contains(FIRST_MODEL)
    );

    let snapshot = peer.session_snapshot(&session).await.expect("snapshot");
    let changes: Vec<_> = snapshot
        .entries
        .entries
        .iter()
        .filter(|entry| entry["kind"] == "model_change")
        .collect();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(
        changes[0]["data"],
        json!({"provider": PROVIDER, "modelId": SECOND_MODEL})
    );
    assert_eq!(
        snapshot
            .state
            .model
            .as_ref()
            .and_then(|model| model["id"].as_str()),
        Some(SECOND_MODEL)
    );
    assert_eq!(
        store
            .load(session.parse().expect("session id"))
            .expect("stored session")
            .entries
            .len(),
        snapshot.entries.entries.len()
    );

    writer.close().await.expect("close session connection");
    server.stop().await;
}

#[tokio::test]
async fn cycling_models_and_thinking_during_a_run_applies_at_the_next_turn() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let model = ModelStub::start([completion("First answer."), completion("Second answer.")]).await;
    let (first_request, release_first) = model.pause_reply(0);
    let server =
        TestServer::start(directory.path(), cycle_config(directory.path(), &model.url)).await;
    let peer = server.peer();
    let session = peer.create_session().await.expect("create session");
    let (mut writer, mut reader) = peer
        .connect_session(&session)
        .await
        .expect("connect session")
        .into_parts();

    let run_id = prompt(&mut writer, &mut reader, "first-turn", "First turn").await;
    timeout(WAIT, first_request)
        .await
        .expect("first provider request timeout")
        .expect("first provider request reached the stub");

    let follow_up = send_command(
        &mut writer,
        &mut reader,
        "follow-up",
        RpcCommand::FollowUp {
            id: Some("follow-up".to_owned()),
            message: "Second turn".to_owned(),
            images: Vec::new(),
            intent: None,
        },
    )
    .await;
    assert!(follow_up.success, "{:?}", follow_up.error);

    let cycled = send_command(
        &mut writer,
        &mut reader,
        "cycle-model",
        RpcCommand::CycleModel {
            id: Some("cycle-model".to_owned()),
            direction: RpcCycleDirection::Backward,
        },
    )
    .await;
    assert!(cycled.success, "{:?}", cycled.error);
    assert_eq!(
        cycled.data.as_ref(),
        Some(&json!({ "pending": true })),
        "deferred cycle reports only a pending marker"
    );

    let thinking = send_command(
        &mut writer,
        &mut reader,
        "cycle-thinking",
        RpcCommand::CycleThinkingLevel {
            id: Some("cycle-thinking".to_owned()),
        },
    )
    .await;
    assert!(thinking.success, "{:?}", thinking.error);
    assert!(thinking.data.is_none(), "deferred cycle has no level yet");

    let (retry, retry_setting) = send_command_with_setting(
        &mut writer,
        &mut reader,
        "auto-retry",
        RpcCommand::SetAutoRetry {
            id: Some("auto-retry".to_owned()),
            enabled: false,
        },
    )
    .await;
    assert!(retry.success, "{:?}", retry.error);
    assert_eq!(
        retry.data.as_ref(),
        Some(&json!({
            "pending": true,
            "setting": "autoRetryEnabled",
            "value": false,
        }))
    );
    assert_eq!(
        retry_setting.event,
        json!({
            "type": "session_settings_changed",
            "setting": "autoRetryEnabled",
            "value": false,
        })
    );

    release_first
        .send(())
        .expect("release first provider request");
    let mut applied_model = None;
    let mut applied_thinking = None;
    let mut applied_settings = Vec::new();
    let settled = receive(
        &mut reader,
        "settlement after the applied cycles and setting",
        |record| match record {
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "session_settled" =>
            {
                Some(envelope)
            }
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "session_model_changed" =>
            {
                applied_model = Some(envelope);
                None
            }
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "session_thinking_level_changed" =>
            {
                applied_thinking = Some(envelope);
                None
            }
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "session_settings_changed" =>
            {
                applied_settings.push(envelope);
                None
            }
            _ => None,
        },
    )
    .await;
    assert_eq!(settled.event["promptId"], "first-turn");
    assert_eq!(settled.event["runId"], run_id);
    assert_eq!(settled.event["success"], true, "{}", settled.event);
    let applied_model = applied_model.expect("applied model event");
    assert_eq!(applied_model.event["model"]["id"], CYCLE_SECOND_MODEL);
    assert_eq!(applied_model.event["promptId"], "first-turn");
    assert_eq!(applied_model.event["runId"], run_id);
    let applied_thinking = applied_thinking.expect("applied thinking event");
    assert_eq!(applied_thinking.event["level"], "low");
    assert_eq!(applied_thinking.event["runId"], run_id);
    assert_eq!(applied_settings.len(), 1, "only retry changed");
    assert_eq!(
        applied_settings[0].event,
        json!({
            "type": "session_settings_changed",
            "setting": "autoRetryEnabled",
            "value": false,
            "promptId": "first-turn",
            "runId": run_id,
        })
    );

    let requests = model.take_requests();
    assert_eq!(requests.len(), 2, "expected one provider request per turn");
    assert_eq!(requests[0]["model"], CYCLE_FIRST_MODEL);
    assert_eq!(requests[0]["reasoning"]["effort"], "max");
    assert_eq!(requests[1]["model"], CYCLE_SECOND_MODEL);
    assert_eq!(requests[1]["reasoning"]["effort"], "low");

    let snapshot = peer.session_snapshot(&session).await.expect("snapshot");
    assert_eq!(
        snapshot
            .state
            .model
            .as_ref()
            .and_then(|model| model["id"].as_str()),
        Some(CYCLE_SECOND_MODEL)
    );
    assert!(!snapshot.state.auto_retry_enabled);
    assert!(snapshot.state.auto_compaction_enabled);
    let last = |kind: &str| {
        snapshot
            .entries
            .entries
            .iter()
            .rev()
            .find(|entry| entry["kind"] == kind)
            .unwrap_or_else(|| panic!("missing {kind} entry"))
    };
    assert_eq!(
        last("model_change")["data"],
        json!({"provider": PROVIDER, "modelId": CYCLE_SECOND_MODEL})
    );
    assert_eq!(
        last("thinking_level_change")["data"],
        json!({"thinkingLevel": "low"})
    );
    assert_eq!(
        last("agent_settings_change")["data"],
        json!({"autoCompactionEnabled": true, "autoRetryEnabled": false})
    );

    writer.close().await.expect("close session connection");
    server.stop().await;
}

fn cycle_config(directory: &Path, url: &str) -> RunConfig {
    let mut config = test_config(
        directory,
        CYCLE_FIRST_MODEL,
        ThinkingSelection::Level(ThinkingLevel::Max),
    );
    config.provider = PROVIDER.parse().expect("OpenRouter provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(url.to_owned());
    config.base_url_override = Some(url.to_owned());
    config.scoped_models = vec![
        ScopedModel {
            provider: PROVIDER.to_owned(),
            model_id: CYCLE_FIRST_MODEL.to_owned(),
            thinking_level: None,
        },
        ScopedModel {
            provider: PROVIDER.to_owned(),
            model_id: CYCLE_SECOND_MODEL.to_owned(),
            thinking_level: None,
        },
    ];
    config
}

async fn send_command_with_setting(
    writer: &mut RemoteSessionWriter,
    reader: &mut RemoteSessionReader,
    id: &str,
    command: RpcCommand,
) -> (RpcResponse, vanora_core::protocol::SessionEventEnvelope) {
    writer
        .send_record(RpcInputRecord::Command(command))
        .await
        .expect("send command");
    let mut response = None;
    let mut setting = None;
    timeout(WAIT, async {
        while response.is_none() || setting.is_none() {
            let record = reader
                .receive_record()
                .await
                .expect("read WebSocket record")
                .expect("server closed WebSocket");
            match record {
                RpcOutputRecord::Response(found) if found.id.as_deref() == Some(id) => {
                    response = Some(found);
                }
                RpcOutputRecord::SessionEvent(envelope)
                    if envelope.event["type"] == "session_settings_changed" =>
                {
                    setting = Some(envelope);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for response and settings event");
    (
        response.expect("command response"),
        setting.expect("settings change event"),
    )
}

async fn prompt(
    writer: &mut RemoteSessionWriter,
    reader: &mut RemoteSessionReader,
    id: &str,
    message: &str,
) -> String {
    let response = send_command(
        writer,
        reader,
        id,
        RpcCommand::Prompt {
            id: Some(id.to_owned()),
            message: message.to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        },
    )
    .await;
    assert!(response.success, "{:?}", response.error);
    response.data.expect("prompt response data")["runId"]
        .as_str()
        .expect("prompt run ID")
        .to_owned()
}

async fn send_command(
    writer: &mut RemoteSessionWriter,
    reader: &mut RemoteSessionReader,
    id: &str,
    command: RpcCommand,
) -> RpcResponse {
    writer
        .send_record(RpcInputRecord::Command(command))
        .await
        .expect("send command");
    receive(reader, id, |record| match record {
        RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id) => Some(response),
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

fn completion(text: &str) -> String {
    let text = json!({
        "id": "live-model-switch-test",
        "object": "chat.completion.chunk",
        "model": FIRST_MODEL,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]
    });
    let end = json!({
        "id": "live-model-switch-test",
        "object": "chat.completion.chunk",
        "model": FIRST_MODEL,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
    });
    format!("data: {text}\n\ndata: {end}\n\ndata: [DONE]\n\n")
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
        traffic.paused_reply = Some(PausedReply {
            request_index,
            requested,
            release,
        });
        (started, resume)
    }

    fn config(&self, directory: &Path) -> RunConfig {
        let mut config = test_config(directory, FIRST_MODEL, ThinkingSelection::Unspecified);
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

    fn peer(&self) -> RemotePeer {
        RemotePeer::new(&self.url, OWNER_TOKEN).expect("build remote peer")
    }

    async fn stop(self) {
        self.shutdown.send(()).expect("stop server");
        timeout(WAIT, self.task)
            .await
            .expect("server stop timeout")
            .expect("server task");
    }
}
