use crate::common;

use std::{
    collections::VecDeque,
    convert::Infallible,
    net::Ipv4Addr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router, body::Body, extract::State, http::header, response::IntoResponse, routing::post,
};
use common::test_config;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};
use vanora::client::{
    RemoteGrantPermission, RemoteServerClient, RemoteServerHttpError, RemoteServerHttpErrorCode,
    RemoteSessionReader, RemoteSessionWriter,
};
use vanora::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, SessionRunOutcome, SessionRunSummary,
    SessionSnapshotResponse,
};
use vanora::runtime::{RunConfig, SessionStore, ThinkingSelection};
use vanora::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-session-archive-test-token";
const MODEL: &str = "local-archive-test-model";
const SESSION_NAME: &str = "Archived conversation";
const PARTIAL_TEXT: &str = "The answer before archival";
const FINAL_TEXT: &str = "A new answer after restoration.";
const WAIT: Duration = Duration::from_secs(10);

type ModelReplies = Arc<Mutex<VecDeque<Body>>>;

#[tokio::test]
async fn archive_stops_the_session_and_restore_recovers_history_and_sharing() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let (release_model, pause_model) = oneshot::channel();
    let replies = Arc::new(Mutex::new(VecDeque::from([
        completion(PARTIAL_TEXT, Some(pause_model)),
        completion(FINAL_TEXT, None),
    ])));
    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!(
        "http://{}/v1",
        model_listener.local_addr().expect("model address")
    );
    let model_routes = Router::new()
        .route("/v1/chat/completions", post(model_reply))
        .with_state(Arc::clone(&replies));
    let model_task = tokio::spawn(async move { axum::serve(model_listener, model_routes).await });

    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().expect("DeepSeek provider");
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    let server = TestServer::start(directory.path(), config.clone()).await;
    let owner = server.client(OWNER_TOKEN);
    let unrelated = owner.create_session().await.expect("create session");
    let (mut owner_writer, mut owner_reader) = owner
        .connect_session(&unrelated)
        .await
        .expect("connect owner")
        .into_parts();
    owner_writer
        .send_record(RpcInputRecord::Command(RpcCommand::NewSession {
            id: Some("new".to_owned()),
            parent_session: None,
        }))
        .await
        .expect("switch the owner connection to a new session");
    let session = assert_success(&mut owner_reader, "new").await["sessionId"]
        .as_str()
        .expect("new session ID")
        .to_owned();

    let view = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .expect("create view grant");
    let full = owner
        .create_session_grant(&session, RemoteGrantPermission::Full)
        .await
        .expect("create full grant");
    let revoked = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .expect("create grant to revoke while archived");

    let viewer = server.client(&view.bearer_token);
    let participant = server.client(&full.bearer_token);
    let (_view_writer, mut view_reader) = viewer
        .connect_session(&session)
        .await
        .expect("connect viewer")
        .into_parts();
    let (_full_writer, mut full_reader) = participant
        .connect_session(&session)
        .await
        .expect("connect participant")
        .into_parts();

    owner_writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetSessionName {
            id: Some("rename".to_owned()),
            name: SESSION_NAME.to_owned(),
        }))
        .await
        .expect("set session name");
    assert_success(&mut owner_reader, "rename").await;
    let run_id = prompt(&mut owner_writer, &mut owner_reader, "before-archive").await;
    let delta = next_text_delta(&mut owner_reader).await;
    assert_eq!(delta["runId"], run_id);
    assert_eq!(delta["assistantMessageEvent"]["delta"], PARTIAL_TEXT);
    let running = viewer
        .session_snapshot(&session)
        .await
        .expect("read running transcript");
    assert_eq!(running.state.is_busy, Some(true));
    assert_eq!(running.state.session_name.as_deref(), Some(SESSION_NAME));
    assert_eq!(
        running.active_run.as_ref().expect("active run").run_id,
        run_id
    );

    let archived = timeout(WAIT, owner.archive_session(&session))
        .await
        .expect("archive should cancel the paused prompt")
        .expect("archive session");
    assert_eq!(archived.session_id, session);
    let archived_at_ms = archived.archived_at_ms.expect("archive timestamp");
    tokio::join!(
        expect_close(&mut owner_reader),
        expect_close(&mut view_reader),
        expect_close(&mut full_reader)
    );

    let repeated = owner
        .archive_session(&session)
        .await
        .expect("archive again");
    assert_eq!(repeated.archived_at_ms, Some(archived_at_ms));
    let active = owner.list_sessions().await.expect("list active sessions");
    assert!(active.is_empty(), "the unrelated session is still a draft");
    let unrelated_snapshot = owner
        .session_snapshot(&unrelated)
        .await
        .expect("unrelated session stays accessible");
    assert_eq!(
        unrelated_snapshot.state.session_id.as_deref(),
        Some(unrelated.as_str())
    );
    let listed = owner
        .list_archived_sessions()
        .await
        .expect("list archived sessions");
    let [summary] = listed.as_slice() else {
        panic!("expected one archived session, got {listed:?}");
    };
    assert_eq!(summary.session_id, session);
    assert_eq!(summary.session_name.as_deref(), Some(SESSION_NAME));
    assert_eq!(summary.archived_at_ms, Some(archived_at_ms));

    for grant_client in [&viewer, &participant] {
        assert!(
            grant_client
                .list_sessions()
                .await
                .expect("list granted sessions")
                .is_empty()
        );
        expect_http(grant_client.list_archived_sessions().await, 403, None);
        expect_http(grant_client.archive_session(&session).await, 401, None);
        expect_http(grant_client.restore_session(&session).await, 401, None);
    }
    for client in [&owner, &viewer, &participant] {
        assert_archived(client, &session).await;
    }
    expect_http(
        owner.fork_session(&session, None, None).await,
        409,
        Some(RemoteServerHttpErrorCode::SessionArchived),
    );
    owner
        .revoke_session_grant(&revoked.grant.grant_id)
        .await
        .expect("revoke grant while archived");

    server.stop().await;

    let reopened = TestServer::start(directory.path(), config).await;
    let owner = reopened.client(OWNER_TOKEN);
    let viewer = reopened.client(&view.bearer_token);
    let participant = reopened.client(&full.bearer_token);
    assert_archived(&viewer, &session).await;
    assert_eq!(
        owner
            .list_archived_sessions()
            .await
            .expect("list archived sessions after restart"),
        listed
    );
    assert_eq!(
        owner
            .archive_session(&session)
            .await
            .expect("repeat archive after restart")
            .archived_at_ms,
        Some(archived_at_ms)
    );
    for _ in 0..2 {
        let restored = owner
            .restore_session(&session)
            .await
            .expect("restore session");
        assert_eq!(restored.session_id, session);
        assert!(restored.archived_at_ms.is_none());
    }
    assert!(
        owner
            .list_archived_sessions()
            .await
            .expect("list after restore")
            .is_empty()
    );
    assert_eq!(
        viewer.list_sessions().await.expect("list restored grant"),
        [session.as_str()]
    );
    let denied = reopened.client(&revoked.bearer_token);
    expect_http(denied.connect_session(&session).await, 401, None);
    let restored = viewer
        .session_snapshot(&session)
        .await
        .expect("restore persisted transcript");
    assert_eq!(restored.state.session_name.as_deref(), Some(SESSION_NAME));
    assert_eq!(restored.state.is_busy, Some(false));
    assert!(restored.active_run.is_none());
    assert_eq!(
        restored.last_run,
        Some(SessionRunSummary {
            run_id,
            outcome: SessionRunOutcome::Aborted,
            silent: false,
        })
    );
    assert!(
        restored
            .entries
            .entries
            .starts_with(&running.entries.entries)
    );
    let partial = last_assistant(&restored);
    assert_eq!(partial["text"], PARTIAL_TEXT);
    assert_eq!(partial["stop_reason"], "aborted");
    drop(release_model);
    assert_eq!(replies.lock().expect("model replies").len(), 1);

    let (mut writer, mut reader) = participant
        .connect_session(&session)
        .await
        .expect("full grant can reconnect after restore")
        .into_parts();
    let continued = prompt(&mut writer, &mut reader, "after-restore").await;
    let settlement = next_event(&mut reader, "session_settled").await;
    assert_eq!(settlement["runId"], continued);
    assert_eq!(settlement["outcome"], json!(SessionRunOutcome::Completed));
    let continued_snapshot = viewer
        .session_snapshot(&session)
        .await
        .expect("read continued transcript");
    assert!(
        continued_snapshot
            .entries
            .entries
            .starts_with(&restored.entries.entries)
    );
    assert_eq!(last_assistant(&continued_snapshot)["text"], FINAL_TEXT);
    assert!(replies.lock().expect("model replies").is_empty());
    writer.close().await.expect("close restored connection");

    reopened.stop().await;
    model_task.abort();
    let _ = model_task.await;
}

fn last_assistant(snapshot: &SessionSnapshotResponse) -> &Value {
    snapshot
        .entries
        .entries
        .iter()
        .rev()
        .find(|entry| entry["kind"] == "message" && entry["data"]["type"] == "assistant")
        .map(|entry| &entry["data"]["payload"])
        .expect("assistant in transcript")
}

async fn assert_archived(client: &RemoteServerClient, session: &str) {
    let code = Some(RemoteServerHttpErrorCode::SessionArchived);
    expect_http(client.session_snapshot(session).await, 409, code);
    expect_http(client.connect_session(session).await, 409, code);
}

fn expect_http<T>(result: anyhow::Result<T>, status: u16, code: Option<RemoteServerHttpErrorCode>) {
    let Err(error) = result else {
        panic!("expected HTTP {status}");
    };
    let http_error = error
        .downcast_ref::<RemoteServerHttpError>()
        .expect("HTTP error");
    assert_eq!(http_error.status(), status, "{error:#}");
    assert_eq!(http_error.code(), code, "{error:#}");
}

async fn expect_close(reader: &mut RemoteSessionReader) {
    timeout(WAIT, async {
        while reader
            .receive_record()
            .await
            .expect("receive close frame")
            .is_some()
        {}
    })
    .await
    .expect("archive did not close the connection");
}

async fn prompt(
    writer: &mut RemoteSessionWriter,
    reader: &mut RemoteSessionReader,
    id: &str,
) -> String {
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some(id.to_owned()),
            message: format!("Exercise the {id} scenario."),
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

async fn assert_success(reader: &mut RemoteSessionReader, id: &str) -> Value {
    receive(reader, id, |record| match record {
        RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id) => {
            assert!(response.success, "{:?}", response.error);
            Some(response.data.unwrap_or(Value::Null))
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

async fn next_text_delta(reader: &mut RemoteSessionReader) -> Value {
    receive(reader, "text delta", |record| match record {
        RpcOutputRecord::SessionEvent(envelope)
            if envelope.event["type"] == "message_update"
                && envelope.event["assistantMessageEvent"]["type"] == "text_delta" =>
        {
            Some(envelope.event)
        }
        _ => None,
    })
    .await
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

async fn model_reply(State(replies): State<ModelReplies>) -> impl IntoResponse {
    let reply = replies
        .lock()
        .expect("model replies")
        .pop_front()
        .expect("unexpected replayed model request");
    ([(header::CONTENT_TYPE, "text/event-stream")], reply)
}

fn completion(text: &str, pause: Option<oneshot::Receiver<()>>) -> Body {
    let chunk = |delta: Value, finish_reason: Option<&str>| {
        let value = json!({
            "id": "session-archive-test",
            "object": "chat.completion.chunk",
            "model": MODEL,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
        });
        format!("data: {value}\n\n")
    };
    let first = chunk(json!({ "role": "assistant", "content": text }), None);
    let end = chunk(json!({}), Some("stop"));
    let rest = stream::once(async move {
        if let Some(pause) = pause
            && pause.await.is_err()
        {
            return Ok(String::new());
        }
        Ok(format!("{end}data: [DONE]\n\n"))
    });
    Body::from_stream(stream::iter([Ok::<_, Infallible>(first)]).chain(rest))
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
        // Dropping the dedicated runtime also drops the spawned listener and its database handles.
        let task = tokio::task::spawn_blocking(move || {
            tokio::runtime::Builder::new_current_thread()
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

    fn client(&self, token: &str) -> RemoteServerClient {
        RemoteServerClient::new(&self.url, token).expect("build remote client")
    }

    async fn stop(self) {
        self.shutdown.send(()).expect("stop server");
        timeout(WAIT, self.task)
            .await
            .expect("server shutdown timeout")
            .expect("join server runtime");
    }
}
