use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, handshake::derive_accept_key, protocol::Role},
};
use vanora_client::{
    RemoteServerClient, RemoteServerHttpError, RemoteServerHttpErrorCode,
    RemoteSessionConnectionStatus, RemoteSessionContinuity, RemoteSessionCoordinator,
    RemoteSessionUpdate,
};
use vanora_protocol::{
    PROTOCOL_VERSION, RpcCommand, RpcInputRecord, RpcOutputRecord, SessionRunOutcome,
    SessionRunSummary,
};

const SESSION_ID: &str = "session-id";

async fn listener_and_client() -> (TcpListener, RemoteServerClient) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let client = RemoteServerClient::new(&base_url, "test-token").unwrap();
    (listener, client)
}

async fn accept_session_request(listener: &TcpListener) -> (TcpStream, String) {
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
        }
        let request = String::from_utf8(request).unwrap();
        if !request.starts_with("GET /v2/health ") {
            assert!(
                request
                    .lines()
                    .any(|line| { line.eq_ignore_ascii_case("authorization: Bearer test-token") })
            );
            return (stream, request);
        }
        let body = json!({"status": "ok", "protocolVersion": PROTOCOL_VERSION});
        respond(
            &mut stream,
            "200 OK",
            "content-type: application/json\r\n",
            &body.to_string(),
        )
        .await;
    }
}

async fn respond(stream: &mut TcpStream, status: &str, headers: &str, body: &str) {
    stream
        .write_all(http_reply(status, headers, body).as_bytes())
        .await
        .unwrap();
    stream.shutdown().await.unwrap();
}

async fn serve_rejections(replies: Vec<String>) -> (RemoteServerClient, JoinHandle<()>) {
    let (listener, client) = listener_and_client().await;
    let task = tokio::spawn(async move {
        let mut replies = replies.into_iter().peekable();
        while replies.peek().is_some() {
            let (mut stream, request) = accept_session_request(&listener).await;
            if request.starts_with("GET /v2/sessions/session-id/snapshot ") {
                respond(&mut stream, "404 Not Found", "", "").await;
                continue;
            }
            assert!(request.starts_with("GET /v2/sessions/session-id/ws "));
            let reply = replies.next().expect("expected WebSocket handshake");
            stream.write_all(reply.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    (client, task)
}

fn http_reply(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len(),
    )
}

async fn next_status(
    coordinator: &mut RemoteSessionCoordinator,
) -> Option<RemoteSessionConnectionStatus> {
    match timeout(Duration::from_secs(5), coordinator.next_update())
        .await
        .expect("timed out waiting for connection update")
    {
        Some(RemoteSessionUpdate::Connection(status)) => Some(status),
        None => None,
        update => panic!("expected a connection status, got {update:?}"),
    }
}

#[tokio::test]
async fn handshake_preserves_http_status_and_vanora_error_code_without_a_body() {
    let (client, server) = serve_rejections(vec![http_reply(
        "503 Service Unavailable",
        "x-vanora-error-code: session_restore_failed\r\nRetry-After: 1\r\n",
        "",
    )])
    .await;
    let Err(error) = client.connect_session("session-id").await else {
        panic!("expected failed handshake");
    };
    assert!(error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<tokio_tungstenite::tungstenite::Error>(),
            Some(tokio_tungstenite::tungstenite::Error::Http(response))
                if response.status().as_u16() == 503
        )
    }));
    let error = error.downcast_ref::<RemoteServerHttpError>().unwrap();
    assert_eq!(error.status(), 503);
    assert_eq!(
        error.code(),
        Some(RemoteServerHttpErrorCode::SessionRestoreFailed)
    );
    assert_eq!(error.retry_after(), Some(Duration::from_secs(1)));
    server.await.unwrap();
}

#[tokio::test]
async fn authentication_and_authorization_rejections_stop_the_coordinator() {
    for (status, expected_status) in [("401 Unauthorized", 401), ("403 Forbidden", 403)] {
        let (client, server) = serve_rejections(vec![http_reply(status, "", "")]).await;
        let mut coordinator = RemoteSessionCoordinator::spawn(client, "session-id", None).unwrap();
        assert!(matches!(
            next_status(&mut coordinator).await,
            Some(RemoteSessionConnectionStatus::Connecting { attempt: 1 })
        ));
        let Some(RemoteSessionConnectionStatus::Rejected { error }) =
            next_status(&mut coordinator).await
        else {
            panic!("expected terminal connection rejection");
        };
        assert_eq!(error.status(), expected_status);
        assert!(next_status(&mut coordinator).await.is_none());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn retries_relay_404_and_restore_503_until_session_not_found() {
    let (client, server) = serve_rejections(vec![
        http_reply("404 Not Found", "", "Relay route unavailable"),
        http_reply("503 Service Unavailable", "Retry-After: 1\r\n", ""),
        http_reply(
            "404 Not Found",
            "x-vanora-error-code: session_not_found\r\n",
            "",
        ),
    ])
    .await;
    let mut coordinator = RemoteSessionCoordinator::spawn(client, "session-id", None).unwrap();

    for (attempt, delay) in [(1, Duration::from_millis(250)), (2, Duration::from_secs(1))] {
        assert!(matches!(
            next_status(&mut coordinator).await,
            Some(RemoteSessionConnectionStatus::Connecting { attempt: actual }) if actual == attempt
        ));
        assert!(matches!(
            next_status(&mut coordinator).await,
            Some(RemoteSessionConnectionStatus::Disconnected { retry_in, .. }) if retry_in == delay
        ));
    }
    assert!(matches!(
        next_status(&mut coordinator).await,
        Some(RemoteSessionConnectionStatus::Connecting { attempt: 3 })
    ));
    let Some(RemoteSessionConnectionStatus::Rejected { error }) =
        next_status(&mut coordinator).await
    else {
        panic!("expected terminal connection rejection");
    };
    assert_eq!(error.status(), 404);
    assert_eq!(
        error.code(),
        Some(RemoteServerHttpErrorCode::SessionNotFound)
    );
    assert!(next_status(&mut coordinator).await.is_none());
    server.await.unwrap();
}

async fn send_snapshot(
    listener: &TcpListener,
    cursor: u64,
    name: &str,
    active_run: Option<Value>,
    last_run: Option<Value>,
) {
    let (mut stream, request) = accept_session_request(listener).await;
    assert!(request.starts_with("GET /v2/sessions/session-id/snapshot "));
    let mut body = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "cursor": cursor,
        "state": {"sessionId": SESSION_ID, "sessionName": name, "messageCount": 2},
        "entries": [
            {"id": "root", "parent_id": null, "kind": "message", "data": "first"},
            {"id": "chosen", "parent_id": "root", "kind": "message", "data": name},
            {"id": "other", "parent_id": "root", "kind": "message", "data": "other branch"}
        ],
        "leafId": "chosen"
    });
    if let Some(active_run) = active_run {
        body["activeRun"] = active_run;
    }
    if let Some(last_run) = last_run {
        body["lastRun"] = last_run;
    }
    respond(
        &mut stream,
        "200 OK",
        "content-type: application/json\r\n",
        &body.to_string(),
    )
    .await;
}

async fn accept_websocket(
    listener: &TcpListener,
    after: Option<u64>,
) -> WebSocketStream<TcpStream> {
    let (mut stream, request) = accept_session_request(listener).await;
    let query = after
        .map(|cursor| format!("?after={cursor}"))
        .unwrap_or_default();
    assert!(request.starts_with(&format!("GET /v2/sessions/{SESSION_ID}/ws{query} ")));
    let key = request
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(header, _)| header.eq_ignore_ascii_case("Sec-WebSocket-Key"))
        .map(|(_, value)| derive_accept_key(value.trim().as_bytes()))
        .unwrap();
    let reply = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {key}\r\nSec-WebSocket-Protocol: vanora.v{PROTOCOL_VERSION}\r\n\r\n"
    );
    stream.write_all(reply.as_bytes()).await.unwrap();
    WebSocketStream::from_raw_socket(stream, Role::Server, None).await
}

async fn socket_json(socket: &mut WebSocketStream<TcpStream>, value: Value) {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn socket_event(socket: &mut WebSocketStream<TcpStream>, cursor: u64, event: &str) {
    socket_json(
        socket,
        json!({
            "type": "session_event",
            "sessionId": SESSION_ID,
            "cursor": cursor,
            "event": {"type": event},
        }),
    )
    .await;
}

async fn require_update(coordinator: &mut RemoteSessionCoordinator) -> RemoteSessionUpdate {
    timeout(Duration::from_secs(5), coordinator.next_update())
        .await
        .expect("timed out waiting for update")
        .expect("update stream closed")
}

async fn expect_open(coordinator: &mut RemoteSessionCoordinator, after_cursor: Option<u64>) {
    assert!(matches!(
        next_status(coordinator).await,
        Some(RemoteSessionConnectionStatus::Connecting { .. })
    ));
    assert!(
        matches!(next_status(coordinator).await, Some(RemoteSessionConnectionStatus::Connected { after_cursor: cursor, .. }) if cursor == after_cursor)
    );
    assert!(matches!(
        require_update(coordinator).await,
        RemoteSessionUpdate::PendingInteractionsReset
    ));
}

async fn expect_event(coordinator: &mut RemoteSessionCoordinator, cursor: u64, kind: &str) {
    let RemoteSessionUpdate::Record(RpcOutputRecord::SessionEvent(event)) =
        require_update(coordinator).await
    else {
        panic!("expected session event {kind}");
    };
    assert_eq!(event.cursor, cursor);
    assert_eq!(event.event["type"], kind);
}

async fn expect_ready(
    coordinator: &mut RemoteSessionCoordinator,
    cursor: u64,
    continuity: RemoteSessionContinuity,
) {
    expect_event(coordinator, cursor, "server_event_stream_ready").await;
    assert!(
        matches!(next_status(coordinator).await, Some(RemoteSessionConnectionStatus::Ready { cursor: Some(received), continuity: actual }) if received == cursor && actual == continuity)
    );
}

#[tokio::test]
async fn snapshot_precedes_replayed_events_and_ready() {
    let (listener, client) = listener_and_client().await;
    let activity = json!({
        "runId": "active-run",
        "promptId": "prompt",
        "turn": 2,
        "events": [
            {"type": "text_delta", "runId": "active-run", "text": "partial "},
            {"type": "text_delta", "runId": "active-run", "text": "draft "}
        ],
        "truncated": true
    });
    let server_activity = activity.clone();
    let server = tokio::spawn(async move {
        send_snapshot(
            &listener,
            41,
            "snapshot-name",
            Some(server_activity),
            Some(json!({"runId": "previous-run", "outcome": "aborted"})),
        )
        .await;
        let mut socket = accept_websocket(&listener, Some(41)).await;
        socket_event(&mut socket, 40, "stale").await;
        socket_json(
            &mut socket,
            json!({
                "type": "session_event",
                "sessionId": SESSION_ID,
                "cursor": 42,
                "replayed": true,
                "event": {"type": "text_delta", "runId": "active-run", "text": "answer"},
            }),
        )
        .await;
        socket_event(&mut socket, 42, "server_event_stream_ready").await;
        assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
    });
    let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, None).unwrap();
    expect_open(&mut coordinator, Some(41)).await;
    let RemoteSessionUpdate::Snapshot(snapshot) = require_update(&mut coordinator).await else {
        panic!("expected snapshot before events");
    };
    assert_eq!(snapshot.cursor, Some(41));
    assert_eq!(
        snapshot.state.session_name.as_deref(),
        Some("snapshot-name")
    );
    assert_eq!(
        snapshot.messages.messages,
        vec![json!("first"), json!("snapshot-name")]
    );
    assert_eq!(snapshot.tree.leaf_id.as_deref(), Some("chosen"));
    assert_eq!(
        snapshot.tree.tree[0]["children"][0]["entry"]["id"],
        "chosen"
    );
    assert_eq!(snapshot.tree.tree[0]["children"][1]["entry"]["id"], "other");
    assert_eq!(
        serde_json::to_value(&snapshot.active_run).unwrap(),
        activity
    );
    assert_eq!(
        snapshot.last_run,
        Some(SessionRunSummary {
            run_id: "previous-run".to_owned(),
            outcome: SessionRunOutcome::Aborted,
        })
    );
    let RemoteSessionUpdate::Record(RpcOutputRecord::SessionEvent(event)) =
        require_update(&mut coordinator).await
    else {
        panic!("expected the replay after the active run snapshot");
    };
    assert_eq!(event.cursor, 42);
    assert!(event.replayed);
    assert_eq!(
        event.event,
        json!({"type": "text_delta", "runId": "active-run", "text": "answer"})
    );
    expect_ready(&mut coordinator, 42, RemoteSessionContinuity::Initial).await;
    assert!(
        coordinator
            .send_record(RpcInputRecord::Command(RpcCommand::Clone {
                id: Some("switch".to_owned()),
            }))
            .await
            .is_err()
    );
    coordinator.close().await.unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn resync_and_cursor_gap_refresh_snapshot_without_retrying_commands() {
    for cause in ["server_resync_required", "out_of_order"] {
        let (listener, client) = listener_and_client().await;
        let server = tokio::spawn(async move {
            let mut old = accept_websocket(&listener, Some(80)).await;
            socket_event(&mut old, 79, "stale").await;
            socket_event(&mut old, 81, "retained").await;
            socket_event(&mut old, 81, "server_event_stream_ready").await;
            let command = old.next().await.unwrap().unwrap().into_text().unwrap();
            let command: Value = serde_json::from_str(command.as_str()).unwrap();
            assert_eq!(command["requestId"], "stable-key");
            assert_eq!(command["command"]["id"], "rename");
            socket_event(&mut old, 100, cause).await;
            drop(old);

            send_snapshot(&listener, 115, "recovered", None, None).await;
            let mut new = accept_websocket(&listener, Some(115)).await;
            socket_event(&mut new, 116, "following_recovery").await;
            socket_event(&mut new, 116, "server_event_stream_ready").await;
            assert!(matches!(new.next().await, Some(Ok(Message::Close(_)))));
        });
        let mut coordinator =
            RemoteSessionCoordinator::spawn(client, SESSION_ID, Some(80)).unwrap();
        expect_open(&mut coordinator, Some(80)).await;
        expect_event(&mut coordinator, 81, "retained").await;
        expect_ready(&mut coordinator, 81, RemoteSessionContinuity::SameWorker).await;
        coordinator
            .send_request(
                "stable-key",
                RpcCommand::SetSessionName {
                    id: Some("rename".to_owned()),
                    name: "requested-name".to_owned(),
                },
            )
            .await
            .unwrap();

        assert!(matches!(
            require_update(&mut coordinator).await,
            RemoteSessionUpdate::PendingInteractionsReset
        ));
        assert!(matches!(
            next_status(&mut coordinator).await,
            Some(RemoteSessionConnectionStatus::Resyncing { cursor: Some(81) })
        ));
        assert!(
            matches!(require_update(&mut coordinator).await, RemoteSessionUpdate::RequestOutcomeUnknown { request_id: Some(ref request_id), ref command_id, .. } if request_id == "stable-key" && command_id == "rename")
        );
        expect_open(&mut coordinator, Some(115)).await;
        let RemoteSessionUpdate::Snapshot(snapshot) = require_update(&mut coordinator).await else {
            panic!("expected a fresh snapshot after the gap");
        };
        assert_eq!(snapshot.cursor, Some(115));
        assert_eq!(snapshot.state.session_name.as_deref(), Some("recovered"));
        assert!(snapshot.active_run.is_none());
        assert!(snapshot.last_run.is_none());
        expect_event(&mut coordinator, 116, "following_recovery").await;
        expect_ready(&mut coordinator, 116, RemoteSessionContinuity::Recovered).await;
        coordinator.close().await.unwrap();
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn legacy_snapshot_waits_for_all_three_read_responses() {
    let (listener, client) = listener_and_client().await;
    let server = tokio::spawn(async move {
        let (mut stream, request) = accept_session_request(&listener).await;
        assert!(request.starts_with("GET /v2/sessions/session-id/snapshot "));
        respond(&mut stream, "404 Not Found", "", "").await;
        let mut socket = accept_websocket(&listener, None).await;
        socket_event(&mut socket, 9, "server_event_stream_ready").await;
        for (command, data) in [
            ("get_state", json!({"sessionId": SESSION_ID})),
            ("get_messages", json!({"messages": []})),
            ("get_tree", json!({"tree": []})),
        ] {
            let request = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let request: Value = serde_json::from_str(request.as_str()).unwrap();
            assert_eq!(request["type"], command);
            socket_json(
                &mut socket,
                json!({
                    "type": "response",
                    "id": request["id"],
                    "command": command,
                    "success": true,
                    "data": data,
                }),
            )
            .await;
        }
        assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
    });
    let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, None).unwrap();
    expect_open(&mut coordinator, None).await;
    expect_event(&mut coordinator, 9, "server_event_stream_ready").await;
    let RemoteSessionUpdate::Snapshot(snapshot) = require_update(&mut coordinator).await else {
        panic!("expected the legacy snapshot");
    };
    assert!(snapshot.cursor.is_none());
    assert!(snapshot.active_run.is_none());
    assert!(snapshot.last_run.is_none());
    assert!(matches!(
        next_status(&mut coordinator).await,
        Some(RemoteSessionConnectionStatus::Ready {
            cursor: Some(9),
            ..
        })
    ));
    coordinator.close().await.unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn snapshot_access_rejection_stops_before_websocket_upgrade() {
    let (listener, client) = listener_and_client().await;
    let server = tokio::spawn(async move {
        let (mut stream, request) = accept_session_request(&listener).await;
        assert!(request.starts_with("GET /v2/sessions/session-id/snapshot "));
        respond(&mut stream, "403 Forbidden", "", "").await;
    });
    let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, None).unwrap();
    assert!(matches!(
        next_status(&mut coordinator).await,
        Some(RemoteSessionConnectionStatus::Connecting { .. })
    ));
    assert!(
        matches!(next_status(&mut coordinator).await, Some(RemoteSessionConnectionStatus::Rejected { error }) if error.status() == 403)
    );
    assert!(next_status(&mut coordinator).await.is_none());
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}
