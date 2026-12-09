use crate::{common, interaction::expose_full_tool_catalog};

use std::{
    convert::Infallible,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router, body::Body, extract::State, http::header, response::IntoResponse, routing::post,
};
use common::test_config;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::oneshot, time::timeout};
use vanora::client::{RemoteGrantPermission, RemoteServerClient, RemoteSessionReader};
use vanora::protocol::{
    InteractionKind, InteractionResponse, RpcCommand, RpcInputRecord, RpcOutputRecord,
};
use vanora::runtime::{ProviderApi, SessionStore, ThinkingSelection};
use vanora::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-live-snapshot-test-token";
const MODEL: &str = "deepseek-chat";
const PROMPT_ID: &str = "snapshot-prompt";
const PREFIX: &str = "The first part";
const SUFFIX: &str = " and the rest.";
const QUESTION: &str = "Which example should I use?";
const CALL_ID: &str = "snapshot-ask";
const FINAL: &str = "The example is ready.";
const WAIT: Duration = Duration::from_secs(10);

type FirstResponseGate = Arc<Mutex<Option<oneshot::Receiver<()>>>>;

#[tokio::test]
async fn snapshot_restores_unfinished_output_at_the_websocket_cursor() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    expose_full_tool_catalog(directory.path());
    let (resume, pause) = oneshot::channel();
    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let model_routes = Router::new()
        .route("/v1/chat/completions", post(model_reply))
        .with_state(Arc::new(Mutex::new(Some(pause))));
    let model_task = tokio::spawn(async move { axum::serve(model_listener, model_routes).await });

    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().expect("DeepSeek provider");
    config.api = Some(ProviderApi::OpenAiCompletions);
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    let sessions = SessionManager::new(SessionStore::project(directory.path()), config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind server");
    let server_url = format!("http://{}", listener.local_addr().unwrap());
    let server_task = tokio::spawn(serve(
        listener,
        sessions.clone(),
        DurableManager::open(directory.path().join("durable.sqlite")).expect("open Durable"),
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));
    let owner = RemoteServerClient::new(&server_url, OWNER_TOKEN).expect("owner client");
    let session_id = owner.create_session().await.expect("create session");
    let grant = owner
        .create_session_grant(&session_id, RemoteGrantPermission::View)
        .await
        .expect("issue view grant");
    let viewer = RemoteServerClient::new(&server_url, &grant.bearer_token).expect("view client");
    let (mut owner_writer, mut owner_reader) = owner
        .connect_session(&session_id)
        .await
        .expect("connect owner")
        .into_parts();
    owner_writer
        .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some(PROMPT_ID.to_owned()),
            message: "Give a partial answer and then ask a question.".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        }))
        .await
        .expect("start prompt");

    let first = receive(
        &mut owner_reader,
        "first text delta",
        |record| match record {
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "message_update"
                    && envelope.event["assistantMessageEvent"]["type"] == "text_delta" =>
            {
                Some(envelope)
            }
            _ => None,
        },
    )
    .await;
    assert_eq!(first.event["assistantMessageEvent"]["delta"], PREFIX);

    let before = timeout(WAIT, viewer.session_snapshot(&session_id))
        .await
        .expect("snapshot while the model is paused")
        .expect("read live snapshot with view grant");
    assert!(before.cursor >= first.cursor);
    assert_eq!(before.state.is_busy, Some(true));
    assert_eq!(before.state.message_count, 1);
    assert!(assistant_texts(&before.entries.entries).is_empty());
    let draft = before.active_run.as_ref().expect("active run");
    assert_eq!(Some(draft.run_id.as_str()), first.event["runId"].as_str());
    assert_eq!(draft.prompt_id.as_deref(), Some(PROMPT_ID));
    assert_eq!(draft.turn, Some(1));
    assert!(!draft.truncated);
    let draft_deltas = draft
        .events
        .iter()
        .filter(|event| {
            event["type"] == "message_update"
                && event["assistantMessageEvent"]["type"] == "text_delta"
        })
        .collect::<Vec<_>>();
    assert_eq!(draft_deltas, [&first.event]);

    // Let output arrive in the gap between the HTTP response and WebSocket upgrade.
    resume.send(()).expect("resume model stream");
    let question = receive(
        &mut owner_reader,
        "pending question",
        |record| match record {
            RpcOutputRecord::InteractionRequest(request) => Some(request),
            _ => None,
        },
    )
    .await;
    assert!(matches!(
        &question.kind,
        InteractionKind::Question { question, .. } if question == QUESTION
    ));
    let (mut viewer_writer, mut viewer_reader) = viewer
        .connect_session_after(&session_id, Some(before.cursor))
        .await
        .expect("connect from the snapshot cursor")
        .into_parts();
    let mut next_text = String::new();
    receive(&mut viewer_reader, "replay ready", |record| {
        let RpcOutputRecord::SessionEvent(envelope) = record else {
            return None;
        };
        match envelope.event["type"].as_str() {
            Some("server_event_stream_ready") => return Some(()),
            Some("server_resync_required") => panic!("gap after a retained snapshot cursor"),
            Some("message_update")
                if envelope.event["assistantMessageEvent"]["type"] == "text_delta" =>
            {
                assert!(envelope.replayed);
                assert!(envelope.cursor > before.cursor);
                assert_eq!(envelope.event["runId"], draft.run_id);
                next_text.push_str(
                    envelope.event["assistantMessageEvent"]["delta"]
                        .as_str()
                        .expect("text delta"),
                );
            }
            _ => {}
        }
        None
    })
    .await;
    assert_eq!(next_text, SUFFIX);

    let waiting = timeout(WAIT, viewer.session_snapshot(&session_id))
        .await
        .expect("snapshot during tool execution")
        .expect("read waiting tool snapshot");
    assert_eq!(waiting.state.message_count, 2);
    let first_answer = format!("{PREFIX}{SUFFIX}");
    assert_eq!(
        assistant_texts(&waiting.entries.entries),
        [first_answer.as_str()]
    );
    let active_tool = waiting.active_run.expect("run waiting for tool");
    assert_eq!(active_tool.run_id, draft.run_id);
    assert!(active_tool.events.iter().any(|event| {
        event["type"] == "tool_execution_start"
            && event["toolCallId"] == CALL_ID
            && event["toolName"] == "ask"
            && event["args"]["questions"][0]["question"] == QUESTION
    }));
    assert!(active_tool.events.iter().all(|event| {
        !matches!(
            event["type"].as_str(),
            Some("message_update" | "message_end")
        )
    }));

    owner_writer
        .send_record(RpcInputRecord::Command(RpcCommand::ReplyInteraction {
            id: Some("answer".to_owned()),
            interaction_id: question.id,
            response: InteractionResponse::Answer("The first one.".to_owned()),
        }))
        .await
        .expect("answer the question");
    let settled = receive(
        &mut viewer_reader,
        "run settlement",
        |record| match record {
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "session_settled" =>
            {
                Some(envelope)
            }
            _ => None,
        },
    )
    .await;
    assert_eq!(settled.event["runId"], draft.run_id);
    assert_eq!(settled.event["success"], true);

    let completed = viewer
        .session_snapshot(&session_id)
        .await
        .expect("read settled snapshot");
    assert!(completed.cursor >= settled.cursor);
    assert_eq!(completed.state.is_busy, Some(false));
    assert_eq!(completed.state.message_count, 4);
    assert!(completed.active_run.is_none());
    assert_eq!(
        assistant_texts(&completed.entries.entries),
        [first_answer.as_str(), FINAL]
    );

    owner_writer.close().await.expect("close owner WebSocket");
    viewer_writer.close().await.expect("close viewer WebSocket");
    server_task.abort();
    let _ = server_task.await;
    sessions.shutdown_workers().await.expect("stop workers");
    model_task.abort();
    let _ = model_task.await;
}

fn assistant_texts(entries: &[Value]) -> Vec<&str> {
    entries
        .iter()
        .filter(|entry| entry["kind"] == "message" && entry["data"]["type"] == "assistant")
        .map(|entry| {
            entry["data"]["payload"]["text"]
                .as_str()
                .expect("assistant text")
        })
        .collect()
}

async fn receive<T>(
    reader: &mut RemoteSessionReader,
    what: &str,
    mut find: impl FnMut(RpcOutputRecord) -> Option<T>,
) -> T {
    timeout(WAIT, async {
        loop {
            let record = reader
                .receive_record()
                .await
                .expect("read WebSocket record")
                .expect("server closed WebSocket");
            if let Some(found) = find(record) {
                return found;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn model_reply(State(pause): State<FirstResponseGate>) -> impl IntoResponse {
    let headers = [(header::CONTENT_TYPE, "text/event-stream")];
    let pause = pause.lock().expect("pause gate").take();
    let Some(pause) = pause else {
        let text = chunk(
            "final",
            json!({ "role": "assistant", "content": FINAL }),
            None,
        );
        let end = chunk("final", json!({}), Some("stop"));
        return (headers, Body::from(format!("{text}{end}data: [DONE]\n\n")));
    };

    let first = chunk(
        "question",
        json!({ "role": "assistant", "content": PREFIX }),
        None,
    );
    let rest = stream::once(async move {
        pause.await.expect("release the first model response");
        let text = chunk("question", json!({ "content": SUFFIX }), None);
        let question = chunk(
            "question",
            json!({ "tool_calls": [{
                "index": 0,
                "id": CALL_ID,
                "type": "function",
                "function": {
                    "name": "ask",
                    // The snapshot is taken while the run waits on the user.
                    "arguments": json!({
                        "questions": [{ "question": QUESTION }],
                        "blocking": true
                    })
                    .to_string(),
                },
            }] }),
            None,
        );
        let end = chunk("question", json!({}), Some("tool_calls"));
        Ok(format!("{text}{question}{end}data: [DONE]\n\n"))
    });
    (
        headers,
        Body::from_stream(stream::iter([Ok::<_, Infallible>(first)]).chain(rest)),
    )
}

fn chunk(id: &str, delta: Value, finish_reason: Option<&str>) -> String {
    let value = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "model": MODEL,
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }],
    });
    format!("data: {value}\n\n")
}
