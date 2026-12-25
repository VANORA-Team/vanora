//! A device that follows `GET /v2/sessions/events` learns of conversations
//! that another client starts or changes, such as the terminal UI on the same
//! Core. No other test covers the host-level list socket: session sockets only
//! report changes to the conversation they are attached to.

use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use axum::{Router, extract::State, http::header, response::IntoResponse, routing::post};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::{net::TcpListener, net::TcpStream, sync::Semaphore, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{self, Message, client::IntoClientRequest},
};
use vanora_core::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, SESSION_LIST_SUBPROTOCOL, SessionActivity,
    SessionListEvent, SessionListItem,
};
use vanora_core::remote::{RemoteGrantPermission, RemotePeer, RemoteSessionReader};
use vanora_core::runtime::{SessionStore, ThinkingSelection};
use vanora_core::server::{SessionManager, serve_without_durable};

use crate::common::test_config;

const OWNER: &str = "loopback-only-session-list-events-test-token";
const MODEL: &str = "local-session-list-test-model";
const WAIT: Duration = Duration::from_secs(10);

type Events = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[tokio::test]
async fn devices_follow_conversations_that_another_client_starts_and_changes() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let model = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let model_url = format!("http://{}/v1", model.local_addr().unwrap());
    let answers = Arc::new(Semaphore::new(0));
    let model_routes = Router::new()
        .route("/v1/chat/completions", post(completion))
        .with_state(Arc::clone(&answers));
    tokio::spawn(async move { axum::serve(model, model_routes).await });
    let mut config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    config.provider = "deepseek".parse().unwrap();
    config.base_url = Some(model_url.clone());
    config.base_url_override = Some(model_url);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(serve_without_durable(
        listener,
        SessionManager::new(SessionStore::project(directory.path()), config),
        OWNER.to_owned(),
        directory.path().join("grants.sqlite"),
    ));
    let http = reqwest::Client::new();
    let terminal = RemotePeer::new(&url, OWNER).unwrap();

    // The phone lists, then subscribes. Its first frame repeats the revision
    // of that listing because nothing changed in between.
    let (mut seen, listed) = list(&http, &url).await;
    assert!(listed.is_empty());
    let mut events = connect(&url, OWNER).await.expect("subscribe as the owner");
    assert_eq!(next_revision(&mut events).await, seen);
    let mut activity = connect(&url, OWNER).await.expect("subscribe as the owner");
    assert!(next_active(&mut activity).await.is_empty());

    // The terminal opens a conversation. Its file, and so its place in the
    // list, appears with the first message.
    let session = terminal.create_session().await.unwrap();
    let (mut writer, mut reader) = terminal
        .connect_session(&session)
        .await
        .unwrap()
        .into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetSessionName {
            id: Some("name".to_owned()),
            name: "Started on the PC".to_owned(),
        }))
        .await
        .unwrap();
    assert_success(&mut reader, "name").await;
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Prompt {
            id: Some("prompt".to_owned()),
            message: "Start a conversation on the PC.".to_owned(),
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        }))
        .await
        .unwrap();
    assert_success(&mut reader, "prompt").await;
    let active = |pending_message_count| {
        vec![SessionActivity {
            session_id: session.clone(),
            running: true,
            pending_message_count,
        }]
    };
    while next_active(&mut activity).await != active(0) {}
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::FollowUp {
            id: Some("follow-up".to_owned()),
            message: "Go on after that.".to_owned(),
            images: Vec::new(),
            intent: None,
        }))
        .await
        .unwrap();
    assert_success(&mut reader, "follow-up").await;
    while next_active(&mut activity).await != active(1) {}
    answers.add_permits(Semaphore::MAX_PERMITS);
    while !next_active(&mut activity).await.is_empty() {}
    let listed = changed(&mut events, &http, &url, &mut seen).await;
    assert_eq!(
        names(&listed),
        [(session.as_str(), Some("Started on the PC"))]
    );

    // A session grant covers one conversation and has no list to follow.
    let grant = terminal
        .create_session_grant(&session, RemoteGrantPermission::Full)
        .await
        .unwrap();
    match connect(&url, &grant.bearer_token).await {
        Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), 401),
        other => panic!("a session grant subscribed to the session list: {other:?}"),
    }

    terminal
        .rename_saved_session(&session, "Renamed on the PC")
        .await
        .unwrap();
    let listed = changed(&mut events, &http, &url, &mut seen).await;
    assert_eq!(
        names(&listed),
        [(session.as_str(), Some("Renamed on the PC"))]
    );

    terminal.archive_session(&session).await.unwrap();
    assert!(
        changed(&mut events, &http, &url, &mut seen)
            .await
            .is_empty()
    );

    terminal.restore_session(&session).await.unwrap();
    let listed = changed(&mut events, &http, &url, &mut seen).await;
    assert_eq!(
        names(&listed),
        [(session.as_str(), Some("Renamed on the PC"))]
    );

    terminal.delete_saved_session(&session).await.unwrap();
    assert!(
        changed(&mut events, &http, &url, &mut seen)
            .await
            .is_empty()
    );
}

/// Wait for the frame a change sends, then list again: the listing reports
/// the frame's revision and shows the change.
async fn changed(
    events: &mut Events,
    http: &reqwest::Client,
    url: &str,
    seen: &mut String,
) -> Vec<SessionListItem> {
    let revision = next_revision(events).await;
    assert_ne!(&revision, seen, "a frame without a change");
    let (listed_at, listed) = list(http, url).await;
    assert_eq!(listed_at, revision);
    *seen = revision;
    listed
}

async fn list(http: &reqwest::Client, url: &str) -> (String, Vec<SessionListItem>) {
    let body: Value = http
        .get(format!("{url}/v2/sessions"))
        .bearer_auth(OWNER)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    (
        body["listRevision"]
            .as_str()
            .expect("listing revision")
            .to_owned(),
        serde_json::from_value(body["sessionSummaries"].clone()).unwrap(),
    )
}

fn names(listed: &[SessionListItem]) -> Vec<(&str, Option<&str>)> {
    listed
        .iter()
        .map(|item| (item.session_id.as_str(), item.session_name.as_deref()))
        .collect()
}

async fn connect(url: &str, token: &str) -> Result<Events, tungstenite::Error> {
    let mut request =
        format!("ws{}/v2/sessions/events", url.trim_start_matches("http")).into_client_request()?;
    let headers = request.headers_mut();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    headers.insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        SESSION_LIST_SUBPROTOCOL.parse().unwrap(),
    );
    Ok(tokio_tungstenite::connect_async(request).await?.0)
}

async fn next_revision(events: &mut Events) -> String {
    loop {
        if let SessionListEvent::SessionsChanged { revision } = next_event(events).await {
            return revision;
        }
    }
}

async fn next_active(events: &mut Events) -> Vec<SessionActivity> {
    loop {
        if let SessionListEvent::SessionsActive { sessions } = next_event(events).await {
            return sessions;
        }
    }
}

async fn next_event(events: &mut Events) -> SessionListEvent {
    timeout(WAIT, async {
        loop {
            match events.next().await {
                Some(Ok(Message::Text(text))) => {
                    return serde_json::from_str(&text).expect("session list frame");
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => panic!("session list socket ended: {other:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for a session list frame")
}

async fn assert_success(reader: &mut RemoteSessionReader, id: &str) {
    receive(reader, id, |record| match record {
        RpcOutputRecord::Response(response) if response.id.as_deref() == Some(id) => {
            assert!(response.success, "{:?}", response.error);
            true
        }
        _ => false,
    })
    .await;
}

async fn receive(
    reader: &mut RemoteSessionReader,
    what: &str,
    mut find: impl FnMut(RpcOutputRecord) -> bool,
) {
    timeout(WAIT, async {
        while !find(reader.receive_record().await.unwrap().expect("open socket")) {}
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// The model answers once `answers` has a permit.
async fn completion(State(answers): State<Arc<Semaphore>>) -> impl IntoResponse {
    let _permit = answers.acquire().await.unwrap();
    let chunk = |delta: Value, finish_reason: Option<&str>| {
        let value = json!({
            "id": "session-list-test",
            "object": "chat.completion.chunk",
            "model": MODEL,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
        });
        format!("data: {value}\n\n")
    };
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!(
            "{}{}data: [DONE]\n\n",
            chunk(json!({ "role": "assistant", "content": "Done." }), None),
            chunk(json!({}), Some("stop")),
        ),
    )
}
