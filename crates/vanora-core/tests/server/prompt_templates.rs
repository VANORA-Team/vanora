use crate::common;

use std::{
    convert::Infallible,
    fs,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router, body::Body, extract::State, http::header, response::IntoResponse, routing::post,
};
use common::test_config;
use futures_util::stream;
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::timeout,
};
use vanora_core::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, SessionRunOutcome, StreamingBehavior,
};
use vanora_core::remote::{RemotePeer, RemoteSessionReader, RemoteSessionWriter};
use vanora_core::runtime::{ProviderApi, SessionStore, ThinkingSelection};
use vanora_core::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-prompt-template-test-token";
const MODEL: &str = "deepseek-chat";
const WAIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn project_templates_expand_direct_and_queued_websocket_input() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let prompts = directory.path().join(".vanora/prompts");
    fs::create_dir_all(prompts.join("nested")).expect("create templates directory");
    fs::write(
        prompts.join("review.md"),
        "---\ndescription: Review a module\n---\nReview $1 in ${2:-summary} mode.\nArguments: $@.\nTail: ${@:2:2}.",
    )
    .expect("write template");
    fs::write(prompts.join("nested/hidden.md"), "Not a direct template.")
        .expect("write nested fixture");

    // Keep both superseded requests open so a fast provider cannot settle
    // the run before the next command arrives.
    let (hold_initial, initial) = oneshot::channel();
    let (hold_steer, steered) = oneshot::channel();
    let (capture, mut requests) = mpsc::unbounded_channel();
    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let routes = Router::new()
        .route("/v1/chat/completions", post(model_reply))
        .with_state(ModelState {
            capture,
            pauses: Arc::new(Mutex::new(vec![steered, initial])),
        });
    let model_task = tokio::spawn(async move { axum::serve(model_listener, routes).await });

    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().expect("DeepSeek provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    let sessions = SessionManager::new(SessionStore::project(directory.path()), config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind server");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(serve(
        listener,
        sessions.clone(),
        DurableManager::open(directory.path().join("durable.sqlite")).expect("open Durable"),
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));
    let peer = RemotePeer::new(&url, OWNER_TOKEN).expect("owner peer");
    let session = peer.create_session().await.expect("create session");
    let (mut writer, mut reader) = peer
        .connect_session(&session)
        .await
        .expect("connect WebSocket")
        .into_parts();

    let catalog = json!({
        "commands": [{
            "name": "review",
            "description": "Review a module",
            "source": "prompt",
            "aliases": [],
            "availability": "available",
            "conflictPriority": 20,
            "sourceInfo": {
                "path": "review.md",
                "source": "auto",
                "scope": "project",
                "origin": "top-level"
            }
        }]
    });
    assert_eq!(
        command(
            &mut writer,
            &mut reader,
            RpcCommand::GetCommands {
                id: Some("idle-catalog".into())
            }
        )
        .await,
        catalog
    );

    let initial = command(
        &mut writer,
        &mut reader,
        RpcCommand::Prompt {
            id: Some("initial".into()),
            message: r#"/review "storage layer""#.into(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        },
    )
    .await;
    assert_eq!(initial["disposition"], "started");
    let first_request = timeout(WAIT, requests.recv())
        .await
        .expect("wait for first provider request")
        .expect("first provider request");
    assert_eq!(
        command(
            &mut writer,
            &mut reader,
            RpcCommand::GetCommands {
                id: Some("running-catalog".into())
            }
        )
        .await,
        catalog
    );

    let steering = RpcCommand::Steer {
        id: Some("steering".into()),
        message: r#"/review "queue $1" detailed "retry paths" extra"#.into(),
        images: Vec::new(),
    };
    assert_eq!(
        command(&mut writer, &mut reader, steering).await,
        json!({ "disposition": "queued", "runId": initial["runId"] })
    );
    let second_request = requests.recv().await.expect("first expanded steer");
    for (id, message) in [
        ("follow-up", "/review durable thorough"),
        ("unrecognized", r#"/unrecognized "untouched text""#),
    ] {
        let follow_up = RpcCommand::FollowUp {
            id: Some(id.into()),
            message: message.into(),
            images: Vec::new(),
            intent: None,
        };
        assert_eq!(
            command(&mut writer, &mut reader, follow_up).await,
            json!({ "disposition": "queued", "runId": initial["runId"] })
        );
    }

    let queued_prompt = RpcCommand::Prompt {
        id: Some("streaming-prompt".into()),
        message: "/review integration precise".into(),
        images: Vec::new(),
        streaming_behavior: Some(StreamingBehavior::Steer),
        intent: None,
    };
    assert_eq!(
        command(&mut writer, &mut reader, queued_prompt).await,
        json!({ "disposition": "queued", "runId": initial["runId"] })
    );
    let settled = event(&mut reader, "session_settled").await;
    assert_eq!(settled["runId"], initial["runId"]);
    assert_eq!(settled["outcome"], json!(SessionRunOutcome::Completed));

    let expected = [
        "Review storage layer in summary mode.\nArguments: storage layer.\nTail: .",
        "Review queue $1 in detailed mode.\nArguments: queue $1 detailed retry paths extra.\nTail: detailed retry paths.",
        "Review integration in precise mode.\nArguments: integration precise.\nTail: precise.",
        "Review durable in thorough mode.\nArguments: durable thorough.\nTail: thorough.",
        r#"/unrecognized "untouched text""#,
    ];
    drop((hold_initial, hold_steer));
    let requests = [first_request, second_request]
        .into_iter()
        .chain(std::iter::from_fn(|| requests.try_recv().ok()))
        .collect::<Vec<_>>();
    let sent = requests
        .iter()
        .map(|request| {
            let latest = request["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .expect("latest provider message");
            assert_eq!(latest["role"], "user");
            latest["content"].as_str().expect("provider prompt text")
        })
        .collect::<Vec<_>>();
    assert_eq!(sent, expected);

    let snapshot = peer.session_snapshot(&session).await.expect("snapshot");
    let persisted = snapshot
        .entries
        .entries
        .iter()
        .filter(|entry| entry["kind"] == "message" && entry["data"]["type"] == "user_at")
        .map(|entry| {
            entry["data"]["payload"]["text"]
                .as_str()
                .expect("persisted prompt text")
        })
        .collect::<Vec<_>>();
    assert_eq!(persisted, expected);

    writer.close().await.expect("close WebSocket");
    server_task.abort();
    let _ = server_task.await;
    sessions.shutdown_workers().await.expect("stop workers");
    model_task.abort();
    let _ = model_task.await;
}

#[derive(Clone)]
struct ModelState {
    capture: mpsc::UnboundedSender<Value>,
    pauses: Arc<Mutex<Vec<oneshot::Receiver<()>>>>,
}

async fn model_reply(
    State(state): State<ModelState>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let pause = state.pauses.lock().expect("provider response gates").pop();
    state
        .capture
        .send(request)
        .expect("capture provider request");
    let chunk = |delta: Value, finish_reason: Option<&str>| {
        let payload = json!({
            "id": "template-test",
            "object": "chat.completion.chunk",
            "model": MODEL,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
        });
        format!("data: {payload}\n\n")
    };
    let first = chunk(
        json!({ "role": "assistant", "content": "Fixture response." }),
        None,
    );
    let end = chunk(json!({}), Some("stop"));
    let body = Body::from_stream(stream::once(async move {
        if let Some(pause) = pause {
            let _ = pause.await;
        }
        Ok::<_, Infallible>(format!("{first}{end}data: [DONE]\n\n"))
    }));
    ([(header::CONTENT_TYPE, "text/event-stream")], body)
}

async fn command(
    writer: &mut RemoteSessionWriter,
    reader: &mut RemoteSessionReader,
    command: RpcCommand,
) -> Value {
    let id = command.id().expect("fixture command ID").to_owned();
    writer
        .send_record(RpcInputRecord::Command(command))
        .await
        .expect("send command");
    receive(reader, &id, |record| match record {
        RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id.as_str()) => {
            assert!(response.success, "{:?}", response.error);
            Some(response.data.expect("command data"))
        }
        _ => None,
    })
    .await
}

async fn event(reader: &mut RemoteSessionReader, kind: &str) -> Value {
    receive(reader, kind, |record| match record {
        RpcOutputRecord::SessionEvent(envelope) if envelope.event["type"] == kind => {
            Some(envelope.event)
        }
        _ => None,
    })
    .await
}

async fn receive(
    reader: &mut RemoteSessionReader,
    what: &str,
    mut select: impl FnMut(RpcOutputRecord) -> Option<Value>,
) -> Value {
    timeout(WAIT, async {
        loop {
            let record = reader
                .receive_record()
                .await
                .expect("read WebSocket")
                .expect("server closed WebSocket");
            if let Some(value) = select(record) {
                return value;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}
