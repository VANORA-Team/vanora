use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, duplex},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, handshake::derive_accept_key, protocol::Role},
};
use vanora::client::{
    RemoteForkPosition, RemoteServerClient, RemoteServerHttpError, RemoteServerHttpErrorCode,
    RemoteSessionConnectionStatus, RemoteSessionContinuity, RemoteSessionCoordinator,
    RemoteSessionUpdate,
};
use vanora::protocol::{
    MAX_RPC_REQUEST_ID_BYTES, MAX_SESSION_HISTORY_PAGE_ENTRIES, PROTOCOL_VERSION, RpcCommand,
    RpcInputRecord, RpcOutputRecord, SessionRunOutcome, SessionRunSummary,
};

const SESSION_ID: &str = "session-id";
const HTML_DOWNLOAD_HEADERS: &str = concat!(
    "Content-Type: text/html; charset=utf-8\r\n",
    "Content-Disposition: attachment; filename=\"vanora-session-session-id.html\"\r\n",
);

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

async fn read_json_request_body(stream: &mut TcpStream, headers: &str) -> Option<Value> {
    let length = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(name, value)| {
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or_default();
    if length == 0 {
        return None;
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.unwrap();
    Some(serde_json::from_slice(&body).unwrap())
}

async fn respond(stream: &mut TcpStream, status: &str, headers: &str, body: &str) {
    stream
        .write_all(http_reply(status, headers, body).as_bytes())
        .await
        .unwrap();
    stream.shutdown().await.unwrap();
}

#[tokio::test]
async fn lan_pairing_reports_unsupported_and_unavailable_cores_without_fallback() {
    for (status, code) in [("404 Not Found", 404), ("503 Service Unavailable", 503)] {
        let (listener, client) = listener_and_client().await;
        let server = tokio::spawn(async move {
            let (mut stream, request) = accept_session_request(&listener).await;
            assert!(request.starts_with("POST /v2/lan/advertised-invitations "));
            read_json_request_body(&mut stream, &request).await.unwrap();
            respond(&mut stream, status, "", "").await;
        });
        let result = client
            .create_lan_pairing_invitation(
                "test-host".into(),
                "https://192.168.0.10:7717".into(),
                "fixture".into(),
            )
            .await;
        let Err(error) = result else {
            panic!("expected a pairing code error")
        };
        assert_eq!(
            error
                .downcast_ref::<RemoteServerHttpError>()
                .unwrap()
                .status(),
            code
        );
        assert_eq!(error.to_string().contains("Restart the host"), code == 404);
        server.await.unwrap();
    }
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

async fn serve_session_api(
    replies: Vec<(&'static str, Value)>,
) -> (RemoteServerClient, JoinHandle<()>) {
    let (listener, client) = listener_and_client().await;
    let task = tokio::spawn(async move {
        for (expected, body) in replies {
            let (mut stream, request) = accept_session_request(&listener).await;
            assert!(request.starts_with(expected), "{request}");
            respond(
                &mut stream,
                "200 OK",
                "content-type: application/json\r\n",
                &body.to_string(),
            )
            .await;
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
async fn handshake_times_out_when_the_peer_keeps_the_socket_open_without_an_upgrade() {
    let (listener, client) = listener_and_client().await;
    let (finish, finished) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (socket, request) = accept_session_request(&listener).await;
        assert!(request.starts_with("GET /v2/sessions/session-id/ws "));
        // A peer can accept the TCP connection and then stop before upgrade.
        finished.await.unwrap();
        drop(socket);
    });

    let result = timeout(Duration::from_secs(25), client.connect_session(SESSION_ID))
        .await
        .expect("client should time out before the outer deadline");
    let Err(error) = result else {
        panic!("expected a WebSocket handshake timeout");
    };
    assert!(
        error
            .chain()
            .any(|cause| cause.is::<tokio::time::error::Elapsed>())
    );
    finish.send(()).unwrap();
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

#[tokio::test]
async fn session_archive_methods_preserve_the_default_list_and_use_the_archive_routes() {
    let mut item = json!({"sessionId": SESSION_ID, "createdAtMs": 1, "entryCount": 3});
    let active = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessions": [SESSION_ID],
        "sessionSummaries": [item]
    });
    item["archivedAtMs"] = json!(10);
    let archived = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessions": [SESSION_ID],
        "sessionSummaries": [item]
    });
    let mut archived_state = json!({"protocolVersion": PROTOCOL_VERSION, "sessionId": SESSION_ID});
    let restored_state = archived_state.clone();
    archived_state["archivedAtMs"] = json!(10);
    let (client, server) = serve_session_api(vec![
        ("GET /v2/sessions ", active.clone()),
        ("GET /v2/sessions ", active),
        ("PUT /v2/sessions/session-id/archive ", archived_state),
        ("GET /v2/sessions?archived=true ", archived),
        ("DELETE /v2/sessions/session-id/archive ", restored_state),
    ])
    .await;

    assert_eq!(client.list_sessions().await.unwrap(), [SESSION_ID]);
    let active = client.list_session_summaries().await.unwrap();
    assert_eq!(active[0].session_id, SESSION_ID);
    assert_eq!(active[0].archived_at_ms, None);
    let result = client.archive_session(SESSION_ID).await.unwrap();
    assert_eq!(result.session_id, SESSION_ID);
    assert_eq!(result.archived_at_ms, Some(10));
    let archived = client.list_archived_sessions().await.unwrap();
    assert_eq!(archived[0].session_id, SESSION_ID);
    assert_eq!(archived[0].archived_at_ms, Some(10));
    assert_eq!(
        client
            .restore_session(SESSION_ID)
            .await
            .unwrap()
            .archived_at_ms,
        None
    );
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn session_archive_methods_reject_unexpected_session_ids_and_states() {
    let unknown_session = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessionId": "different-session",
        "archivedAtMs": 10
    });
    let mut archived = json!({"protocolVersion": PROTOCOL_VERSION, "sessionId": SESSION_ID});
    let unarchived = archived.clone();
    archived["archivedAtMs"] = json!(10);
    let item = json!({"sessionId": SESSION_ID, "createdAtMs": 1, "entryCount": 3});
    let unarchived_list = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessions": [SESSION_ID],
        "sessionSummaries": [item]
    });
    let (client, server) = serve_session_api(vec![
        ("PUT /v2/sessions/session-id/archive ", unknown_session),
        ("PUT /v2/sessions/session-id/archive ", unarchived),
        ("DELETE /v2/sessions/session-id/archive ", archived),
        ("GET /v2/sessions?archived=true ", unarchived_list),
    ])
    .await;

    for error in [
        client.archive_session(SESSION_ID).await.unwrap_err(),
        client.archive_session(SESSION_ID).await.unwrap_err(),
        client.restore_session(SESSION_ID).await.unwrap_err(),
    ] {
        assert_eq!(
            error.to_string(),
            "Vanora server returned an unexpected session archive state"
        );
    }
    let error = client.list_archived_sessions().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Vanora server returned inconsistent session summaries"
    );
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn html_download_streams_through_a_relay_prefix_and_reports_a_truncated_body() {
    const START: &str = "<!doctype html><p>";
    const END: &str = "导出</p>";

    for tail in [Some(END), None] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/relay/host", listener.local_addr().unwrap());
        let client = RemoteServerClient::new(&base_url, "test-token").unwrap();
        let (release_tail, wait_for_first_write) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, request) = accept_session_request(&listener).await;
            assert!(request.starts_with("GET /relay/host/v2/sessions/session-id/export.html "));
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n{HTML_DOWNLOAD_HEADERS}\r\n{:X}\r\n{START}\r\n",
                        START.len(),
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            wait_for_first_write.await.unwrap();
            if let Some(tail) = tail {
                stream
                    .write_all(format!("{:X}\r\n{tail}\r\n0\r\n\r\n", tail.len()).as_bytes())
                    .await
                    .unwrap();
            }
            stream.shutdown().await.unwrap();
        });
        let (mut destination, mut reader) = duplex(8);
        let download = async move {
            client
                .download_session_html(SESSION_ID, &mut destination)
                .await
        };
        let read = async move {
            let mut start = [0; START.len()];
            reader.read_exact(&mut start).await.unwrap();
            assert_eq!(start, START.as_bytes());
            release_tail.send(()).unwrap();

            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).await.unwrap();
            assert_eq!(rest, tail.unwrap_or_default().as_bytes());
        };
        let (transfer, (), served) = timeout(Duration::from_secs(5), async {
            tokio::join!(download, read, server)
        })
        .await
        .unwrap();
        served.unwrap();
        match tail {
            Some(_) => transfer.unwrap(),
            None => assert_eq!(
                transfer.unwrap_err().to_string(),
                "read Vanora session HTML"
            ),
        }
    }
}

#[tokio::test]
async fn html_download_rejections_preserve_the_destination_and_typed_http_error() {
    let (listener, client) = listener_and_client().await;
    let server = tokio::spawn(async move {
        for (status, headers) in [
            ("409 Conflict", "x-vanora-error-code: session_archived\r\n"),
            ("200 OK", "Content-Type: text/html; charset=utf-8\r\n"),
            ("200 OK", "Content-Disposition: attachment\r\n"),
            ("206 Partial Content", HTML_DOWNLOAD_HEADERS),
        ] {
            let (mut stream, request) = accept_session_request(&listener).await;
            assert!(request.starts_with("GET /v2/sessions/session-id/export.html "));
            respond(&mut stream, status, headers, "unexpected response").await;
        }
    });

    let mut destination = b"existing bytes".to_vec();
    let error = client
        .download_session_html(SESSION_ID, &mut destination)
        .await
        .unwrap_err();
    let http_error = error.downcast_ref::<RemoteServerHttpError>().unwrap();
    assert_eq!(http_error.status(), 409);
    assert_eq!(
        http_error.code(),
        Some(RemoteServerHttpErrorCode::SessionArchived)
    );
    for _ in 0..3 {
        let error = client
            .download_session_html(SESSION_ID, &mut destination)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Vanora server did not return a complete HTML attachment"
        );
    }
    assert_eq!(destination, b"existing bytes");
    server.await.unwrap();
}

#[tokio::test]
async fn archived_session_stops_the_coordinator_during_snapshot_and_websocket_requests() {
    for (cursor, expected) in [
        (None, "GET /v2/sessions/session-id/snapshot "),
        (Some(9), "GET /v2/sessions/session-id/ws?after=9 "),
    ] {
        let (listener, client) = listener_and_client().await;
        let server = tokio::spawn(async move {
            let (mut stream, request) = accept_session_request(&listener).await;
            assert!(request.starts_with(expected), "{request}");
            respond(
                &mut stream,
                "409 Conflict",
                "x-vanora-error-code: session_archived\r\n",
                "",
            )
            .await;
        });
        let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, cursor).unwrap();
        assert!(matches!(
            next_status(&mut coordinator).await,
            Some(RemoteSessionConnectionStatus::Connecting { attempt: 1 })
        ));
        let Some(RemoteSessionConnectionStatus::Rejected { error }) =
            next_status(&mut coordinator).await
        else {
            panic!("expected terminal rejection for an archived session");
        };
        assert_eq!(error.status(), 409);
        assert_eq!(
            error.code(),
            Some(RemoteServerHttpErrorCode::SessionArchived)
        );
        assert!(next_status(&mut coordinator).await.is_none());
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn session_request_methods_preserve_fork_data_and_legacy_routes() {
    let (listener, client) = listener_and_client().await;
    let images = vec![json!({"type": "image", "mimeType": "image/png", "data": "AA=="})];
    let forked = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sourceSessionId": SESSION_ID,
        "sessionId": "fork-id",
        "selectedText": "continue from here",
        "selectedImages": images
    });
    let created = json!({"protocolVersion": PROTOCOL_VERSION, "sessionId": SESSION_ID});
    let replies = [
        (
            "POST /v2/session-requests ",
            Some(json!({"type": "create", "requestId": "create-key"})),
            created.clone(),
        ),
        (
            "POST /v2/session-requests ",
            Some(json!({
                "type": "fork",
                "requestId": "fork-key",
                "sourceSessionId": SESSION_ID,
                "entryId": "selected-entry",
                "position": "before"
            })),
            forked.clone(),
        ),
        ("POST /v2/sessions ", None, created),
        (
            "POST /v2/sessions/session-id/fork ",
            Some(json!({"entryId": "selected-entry", "position": "before"})),
            forked,
        ),
    ];
    let server = tokio::spawn(async move {
        for (expected_path, expected_body, response) in replies {
            let (mut stream, request) = accept_session_request(&listener).await;
            assert!(request.starts_with(expected_path), "{request}");
            assert_eq!(
                read_json_request_body(&mut stream, &request).await,
                expected_body
            );
            respond(
                &mut stream,
                "200 OK",
                "content-type: application/json\r\n",
                &response.to_string(),
            )
            .await;
        }
    });

    assert_eq!(
        client
            .create_session_with_request_id("create-key")
            .await
            .unwrap(),
        SESSION_ID
    );
    let forked = client
        .fork_session_with_request_id(
            SESSION_ID,
            Some("selected-entry"),
            Some(RemoteForkPosition::Before),
            "fork-key",
        )
        .await
        .unwrap();
    assert_eq!(forked.source_session_id, SESSION_ID);
    assert_eq!(forked.session_id, "fork-id");
    assert_eq!(forked.selected_text.as_deref(), Some("continue from here"));
    assert_eq!(forked.selected_images, images);

    assert_eq!(client.create_session().await.unwrap(), SESSION_ID);
    let legacy = client
        .fork_session(
            SESSION_ID,
            Some("selected-entry"),
            Some(RemoteForkPosition::Before),
        )
        .await
        .unwrap();
    assert_eq!(legacy.session_id, forked.session_id);
    assert_eq!(legacy.selected_text, forked.selected_text);
    assert_eq!(legacy.selected_images, forked.selected_images);
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn session_request_methods_return_conflicts_and_stop_on_unsupported_endpoints() {
    let (listener, client) = listener_and_client().await;
    let (finished, completed) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut stream, request) = accept_session_request(&listener).await;
        assert!(
            request.starts_with("POST /v2/session-requests "),
            "{request}"
        );
        assert_eq!(
            read_json_request_body(&mut stream, &request).await,
            Some(json!({"type": "create", "requestId": "occupied-key"}))
        );
        respond(
            &mut stream,
            "409 Conflict",
            "x-vanora-error-code: request_id_conflict\r\n",
            "",
        )
        .await;

        let (mut stream, request) = accept_session_request(&listener).await;
        assert!(
            request.starts_with("POST /v2/session-requests "),
            "{request}"
        );
        assert_eq!(
            read_json_request_body(&mut stream, &request).await,
            Some(json!({"type": "fork", "requestId": "fork-key", "sourceSessionId": SESSION_ID}))
        );
        respond(&mut stream, "404 Not Found", "", "").await;
        tokio::select! {
            biased;
            _ = listener.accept() => panic!("unexpected follow-up request after HTTP 404"),
            result = completed => result.unwrap(),
        }
    });

    let error = client
        .create_session_with_request_id("occupied-key")
        .await
        .unwrap_err();
    let error = error.downcast_ref::<RemoteServerHttpError>().unwrap();
    assert_eq!(error.status(), 409);
    assert_eq!(
        error.code(),
        Some(RemoteServerHttpErrorCode::RequestIdConflict)
    );
    assert_eq!(error.code().unwrap().as_str(), "request_id_conflict");
    let error = client
        .fork_session_with_request_id(SESSION_ID, None, None, "fork-key")
        .await
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .unwrap()
            .status(),
        404
    );
    finished.send(()).unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn session_request_methods_validate_request_ids_before_sending() {
    let client = RemoteServerClient::new("http://127.0.0.1:0", "test-token").unwrap();
    let oversized = "é".repeat(MAX_RPC_REQUEST_ID_BYTES / 2 + 1);
    let expected =
        format!("Vanora request ID must contain 1 to {MAX_RPC_REQUEST_ID_BYTES} UTF-8 bytes");
    for request_id in ["", " \u{2003}", oversized.as_str()] {
        let error = client
            .create_session_with_request_id(request_id)
            .await
            .unwrap_err();
        assert_eq!(error.root_cause().to_string(), expected);
        let error = client
            .fork_session_with_request_id(SESSION_ID, None, None, request_id)
            .await
            .unwrap_err();
        assert_eq!(error.root_cause().to_string(), expected);
    }
}

fn recent_snapshot_response(cursor: u64, leaf: &str) -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "cursor": cursor,
        "state": {"sessionId": SESSION_ID, "messageCount": 3},
        "entries": [
            {"id": "middle", "parent_id": "root", "kind": "message", "data": "middle message"},
            {"id": leaf, "parent_id": "middle", "kind": "message", "data": leaf},
        ],
        "leafId": leaf,
        "recentHistory": {"olderBefore": "middle"},
    })
}

#[tokio::test]
async fn history_pages_follow_the_relay_prefix_and_preserve_typed_anchor_errors() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/relay/host", listener.local_addr().unwrap());
    let client = RemoteServerClient::new(&url, "test-token").unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, request) = accept_session_request(&listener).await;
        assert!(
            request.starts_with("GET /relay/host/v2/sessions/session-id/snapshot/recent?limit=2 ")
        );
        respond(
            &mut stream,
            "200 OK",
            "content-type: application/json\r\n",
            &recent_snapshot_response(41, "leaf").to_string(),
        )
        .await;
        let (mut stream, request) = accept_session_request(&listener).await;
        assert!(
            request.starts_with(
                "GET /relay/host/v2/sessions/session-id/history?before=middle&limit=2 "
            )
        );
        let page = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "sessionId": SESSION_ID,
            "before": "middle",
            "entries": [{"id": "root", "parent_id": null, "kind": "message", "data": "root message"}],
        });
        respond(
            &mut stream,
            "200 OK",
            "content-type: application/json\r\n",
            &page.to_string(),
        )
        .await;
        let (mut stream, request) = accept_session_request(&listener).await;
        assert!(
            request.starts_with(
                "GET /relay/host/v2/sessions/session-id/history?before=missing&limit=2 "
            )
        );
        respond(
            &mut stream,
            "404 Not Found",
            "x-vanora-error-code: session_entry_not_found\r\n",
            "",
        )
        .await;
    });

    assert!(client.session_snapshot_recent(SESSION_ID, 0).await.is_err());
    assert!(
        client
            .session_history_before(SESSION_ID, "middle", MAX_SESSION_HISTORY_PAGE_ENTRIES + 1)
            .await
            .is_err()
    );
    let snapshot = client.session_snapshot_recent(SESSION_ID, 2).await.unwrap();
    assert_eq!(snapshot.entries.entries.len(), 2);
    assert_eq!(snapshot.state.message_count, 3);
    let older_before = snapshot.recent_history.unwrap().older_before.unwrap();
    let page = client
        .session_history_before(SESSION_ID, &older_before, 2)
        .await
        .unwrap();
    assert_eq!(page.entries[0]["id"], "root");
    assert!(page.older_before.is_none());
    let error = client
        .session_history_before(SESSION_ID, "missing", 2)
        .await
        .unwrap_err();
    let error = error.downcast_ref::<RemoteServerHttpError>().unwrap();
    assert_eq!(error.status(), 404);
    assert_eq!(
        error.code(),
        Some(RemoteServerHttpErrorCode::SessionEntryNotFound)
    );
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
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
async fn recent_coordinator_fetches_a_window_before_initial_and_recovered_events() {
    let (listener, client) = listener_and_client().await;
    assert!(RemoteSessionCoordinator::spawn_recent(client.clone(), SESSION_ID, None, 0).is_err());
    let server = tokio::spawn(async move {
        for (cursor, leaf) in [(41, "original"), (72, "recovered")] {
            let (mut stream, request) = accept_session_request(&listener).await;
            assert!(request.starts_with("GET /v2/sessions/session-id/snapshot/recent?limit=2 "));
            respond(
                &mut stream,
                "200 OK",
                "content-type: application/json\r\n",
                &recent_snapshot_response(cursor, leaf).to_string(),
            )
            .await;
            let mut socket = accept_websocket(&listener, Some(cursor)).await;
            socket_event(&mut socket, cursor + 1, "retained").await;
            socket_event(&mut socket, cursor + 1, "server_event_stream_ready").await;
            if cursor == 41 {
                socket_event(&mut socket, cursor + 3, "server_resync_required").await;
            } else {
                assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
            }
        }
    });
    let mut coordinator =
        RemoteSessionCoordinator::spawn_recent(client, SESSION_ID, None, 2).unwrap();
    for (cursor, leaf, continuity) in [
        (41, "original", RemoteSessionContinuity::Initial),
        (72, "recovered", RemoteSessionContinuity::Recovered),
    ] {
        expect_open(&mut coordinator, Some(cursor)).await;
        let RemoteSessionUpdate::Snapshot(snapshot) = require_update(&mut coordinator).await else {
            panic!("expected recent history before replayed events");
        };
        assert_eq!(snapshot.cursor, Some(cursor));
        assert_eq!(snapshot.state.message_count, 3);
        assert_eq!(snapshot.tree.leaf_id.as_deref(), Some(leaf));
        assert!(snapshot.tree.tree.is_empty());
        assert_eq!(
            snapshot.messages.messages,
            vec![json!("middle message"), json!(leaf)]
        );
        assert_eq!(snapshot.flat_entries.unwrap().entries.len(), 2);
        assert_eq!(
            snapshot.recent_history.unwrap().older_before.as_deref(),
            Some("middle")
        );
        expect_event(&mut coordinator, cursor + 1, "retained").await;
        expect_ready(&mut coordinator, cursor + 1, continuity).await;
        if cursor == 41 {
            assert!(matches!(
                require_update(&mut coordinator).await,
                RemoteSessionUpdate::PendingInteractionsReset
            ));
            assert!(matches!(
                next_status(&mut coordinator).await,
                Some(RemoteSessionConnectionStatus::Resyncing { cursor: Some(42) })
            ));
        }
    }
    coordinator.close().await.unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn recent_coordinator_reports_a_missing_recent_endpoint() {
    let (listener, client) = listener_and_client().await;
    let server = tokio::spawn(async move {
        let (mut stream, request) = accept_session_request(&listener).await;
        assert!(request.starts_with("GET /v2/sessions/session-id/snapshot/recent?limit=2 "));
        respond(&mut stream, "404 Not Found", "", "").await;
    });
    let mut coordinator =
        RemoteSessionCoordinator::spawn_recent(client, SESSION_ID, None, 2).unwrap();
    assert!(matches!(
        next_status(&mut coordinator).await,
        Some(RemoteSessionConnectionStatus::Connecting { .. })
    ));
    let RemoteSessionUpdate::SnapshotFailed { error } = require_update(&mut coordinator).await
    else {
        panic!("expected the endpoint error before any unbounded snapshot or WebSocket attempt");
    };
    assert!(error.contains("HTTP 404"), "{error}");
    coordinator.close().await.unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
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
    assert!(snapshot.flat_entries.is_none());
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
            silent: false,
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
async fn snapshot_restores_direct_bash_activity_before_replayed_output() {
    let (listener, client) = listener_and_client().await;
    let active = json!({
        "executionId": "active-bash",
        "id": "command-id",
        "command": "printf hello",
        "commandTruncated": false,
        "excludeFromContext": true,
        "output": "bounded output tail",
        "truncated": true
    });
    let last = json!({
        "executionId": "previous-bash",
        "success": true,
        "cancelled": false,
        "exitCode": 7
    });
    let body = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "cursor": 71,
        "state": {"sessionId": SESSION_ID, "isBusy": true, "isBashRunning": true},
        "entries": [],
        "activeBash": active,
        "lastBash": last
    });
    let delta = json!({
        "type": "bash_execution_update",
        "executionId": "active-bash",
        "id": "command-id",
        "delta": "next chunk"
    });
    let replayed_delta = delta.clone();
    let server = tokio::spawn(async move {
        let (mut stream, request) = accept_session_request(&listener).await;
        assert!(request.starts_with("GET /v2/sessions/session-id/snapshot "));
        respond(
            &mut stream,
            "200 OK",
            "content-type: application/json\r\n",
            &body.to_string(),
        )
        .await;
        let mut socket = accept_websocket(&listener, Some(71)).await;
        socket_json(
            &mut socket,
            json!({
                "type": "session_event",
                "sessionId": SESSION_ID,
                "cursor": 72,
                "replayed": true,
                "event": replayed_delta,
            }),
        )
        .await;
        socket_event(&mut socket, 72, "server_event_stream_ready").await;
        assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
    });

    let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, None).unwrap();
    expect_open(&mut coordinator, Some(71)).await;
    let RemoteSessionUpdate::Snapshot(snapshot) = require_update(&mut coordinator).await else {
        panic!("expected Bash activity snapshot before replayed output");
    };
    assert_eq!(snapshot.cursor, Some(71));
    assert_eq!(snapshot.state.is_bash_running, Some(true));
    assert_eq!(serde_json::to_value(&snapshot.active_bash).unwrap(), active);
    assert_eq!(serde_json::to_value(&snapshot.last_bash).unwrap(), last);
    let RemoteSessionUpdate::Record(RpcOutputRecord::SessionEvent(event)) =
        require_update(&mut coordinator).await
    else {
        panic!("expected replayed output after the Bash activity snapshot");
    };
    assert_eq!(event.cursor, 72);
    assert!(event.replayed);
    assert_eq!(event.event, delta);
    expect_ready(&mut coordinator, 72, RemoteSessionContinuity::Initial).await;
    coordinator.close().await.unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn snapshot_restores_compaction_before_the_replayed_end() {
    let (listener, client) = listener_and_client().await;
    let active = json!({
        "compactionId": "manual-attempt",
        "reason": "manual",
        "commandId": "compact-1"
    });
    let last = json!({
        "compactionId": "automatic-attempt",
        "reason": "threshold",
        "runId": "previous-run",
        "outcome": "failed",
        "willRetry": false,
        "error": "could not summarize context"
    });
    let snapshot_body = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "cursor": 71,
        "state": {"sessionId": SESSION_ID, "isBusy": true, "isCompacting": true},
        "entries": [],
        "activeCompaction": active,
        "lastCompaction": last
    });
    let end = json!({
        "type": "compaction_end",
        "compactionId": "manual-attempt",
        "reason": "manual",
        "commandId": "compact-1",
        "outcome": "completed",
        "aborted": false,
        "will_retry": false
    });
    let replayed_end = end.clone();
    let server = tokio::spawn(async move {
        let (mut stream, request) = accept_session_request(&listener).await;
        assert!(request.starts_with("GET /v2/sessions/session-id/snapshot "));
        respond(
            &mut stream,
            "200 OK",
            "content-type: application/json\r\n",
            &snapshot_body.to_string(),
        )
        .await;
        let mut socket = accept_websocket(&listener, Some(71)).await;
        socket_json(
            &mut socket,
            json!({
                "type": "session_event",
                "sessionId": SESSION_ID,
                "cursor": 72,
                "replayed": true,
                "event": replayed_end,
            }),
        )
        .await;
        socket_event(&mut socket, 72, "server_event_stream_ready").await;
        assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
    });

    let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, None).unwrap();
    expect_open(&mut coordinator, Some(71)).await;
    let RemoteSessionUpdate::Snapshot(snapshot) = require_update(&mut coordinator).await else {
        panic!("expected the compaction snapshot before replay");
    };
    assert_eq!(snapshot.cursor, Some(71));
    assert_eq!(snapshot.state.is_compacting, Some(true));
    assert_eq!(
        serde_json::to_value(&snapshot.active_compaction).unwrap(),
        active
    );
    assert_eq!(
        serde_json::to_value(&snapshot.last_compaction).unwrap(),
        last
    );
    let RemoteSessionUpdate::Record(RpcOutputRecord::SessionEvent(event)) =
        require_update(&mut coordinator).await
    else {
        panic!("expected compaction end after the snapshot");
    };
    assert_eq!(event.cursor, 72);
    assert!(event.replayed);
    assert_eq!(event.event, end);
    expect_ready(&mut coordinator, 72, RemoteSessionContinuity::Initial).await;
    coordinator.close().await.unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn session_snapshot_decodes_pending_message_texts() {
    let (listener, client) = listener_and_client().await;
    let queued = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "cursor": 11,
        "state": {
            "sessionId": SESSION_ID,
            "messageCount": 2,
            "pendingMessageCount": 2,
            "pendingSteeringCount": 1,
            "pendingFollowUpCount": 1,
            "pendingSteering": ["apply this steering input"],
            "pendingFollowUp": ["then this follow-up"],
        },
        "entries": [],
        "leafId": null,
    });
    let counts_only = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "cursor": 12,
        "state": {
            "sessionId": SESSION_ID,
            "messageCount": 2,
            "pendingMessageCount": 2,
            "pendingSteeringCount": 1,
            "pendingFollowUpCount": 1,
        },
        "entries": [],
        "leafId": null,
    });
    let server = tokio::spawn(async move {
        for body in [queued, counts_only] {
            let (mut stream, request) = accept_session_request(&listener).await;
            assert!(request.starts_with("GET /v2/sessions/session-id/snapshot "));
            respond(
                &mut stream,
                "200 OK",
                "content-type: application/json\r\n",
                &body.to_string(),
            )
            .await;
        }
    });

    let snapshot = client.session_snapshot(SESSION_ID).await.unwrap();
    assert_eq!(
        snapshot.state.pending_steering,
        Some(vec!["apply this steering input".to_owned()])
    );
    assert_eq!(
        snapshot.state.pending_follow_up,
        Some(vec!["then this follow-up".to_owned()])
    );
    assert_eq!(snapshot.state.pending_steering_count, Some(1));
    assert_eq!(snapshot.state.pending_follow_up_count, Some(1));

    // A snapshot without the arrays keeps its counts and reports unknown texts.
    let legacy = client.session_snapshot(SESSION_ID).await.unwrap();
    assert_eq!(legacy.state.pending_steering, None);
    assert_eq!(legacy.state.pending_follow_up, None);
    assert_eq!(legacy.state.pending_steering_count, Some(1));
    assert_eq!(legacy.state.pending_follow_up_count, Some(1));
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

async fn serve_linear_snapshot(depth: usize) -> (RemoteServerClient, JoinHandle<()>) {
    let (listener, client) = listener_and_client().await;
    let server = tokio::spawn(async move {
        let (mut stream, request) = accept_session_request(&listener).await;
        assert!(request.starts_with("GET /v2/sessions/session-id/snapshot "));
        let entries = (0..depth)
            .map(|index| {
                json!({
                    "id": index.to_string(),
                    "parent_id": index.checked_sub(1).map(|parent| parent.to_string()),
                    "kind": "message",
                    "data": index,
                })
            })
            .collect::<Vec<_>>();
        let body = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "cursor": 80,
            "state": {"sessionId": SESSION_ID, "messageCount": depth},
            "entries": entries,
            "leafId": (depth - 1).to_string(),
        });
        respond(
            &mut stream,
            "200 OK",
            "content-type: application/json\r\n",
            &body.to_string(),
        )
        .await;
        let mut socket = accept_websocket(&listener, Some(80)).await;
        socket_event(&mut socket, 81, "following_snapshot").await;
        socket_event(&mut socket, 81, "server_event_stream_ready").await;
        assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
    });
    (client, server)
}

#[tokio::test]
async fn coordinator_preserves_nested_tree_for_an_82_entry_branch() {
    let (client, server) = serve_linear_snapshot(82).await;
    let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, None).unwrap();
    expect_open(&mut coordinator, Some(80)).await;
    let RemoteSessionUpdate::Snapshot(snapshot) = require_update(&mut coordinator).await else {
        panic!("expected the history snapshot");
    };
    assert!(snapshot.flat_entries.is_none());
    assert_eq!(snapshot.tree.leaf_id.as_deref(), Some("81"));
    let mut branch = snapshot.tree.tree.as_slice();
    for index in 0..82 {
        let [node] = branch else {
            panic!("expected one nested node at entry {index}");
        };
        assert_eq!(node["entry"]["id"], index.to_string());
        assert_eq!(node["entry"]["data"], index);
        branch = node["children"].as_array().expect("nested children");
    }
    assert!(branch.is_empty());

    expect_event(&mut coordinator, 81, "following_snapshot").await;
    expect_ready(&mut coordinator, 81, RemoteSessionContinuity::Initial).await;
    coordinator.close().await.unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn coordinator_drops_a_deep_flat_snapshot_and_keeps_receiving_events() {
    const DEPTH: usize = 40_000;
    let (client, server) = serve_linear_snapshot(DEPTH).await;

    let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, None).unwrap();
    expect_open(&mut coordinator, Some(80)).await;
    let RemoteSessionUpdate::Snapshot(snapshot) = require_update(&mut coordinator).await else {
        panic!("expected the deep history snapshot");
    };
    assert_eq!(snapshot.cursor, Some(80));
    assert_eq!(snapshot.messages.messages.len(), DEPTH);
    assert_eq!(snapshot.messages.messages[0], 0);
    assert_eq!(snapshot.messages.messages[DEPTH - 1], DEPTH - 1);
    assert_eq!(snapshot.tree.leaf_id, Some((DEPTH - 1).to_string()));
    assert!(snapshot.tree.tree.is_empty());
    let flat = snapshot
        .flat_entries
        .as_ref()
        .expect("deep history entries");
    assert_eq!(flat.leaf_id, snapshot.tree.leaf_id);
    assert_eq!(flat.entries.len(), DEPTH);
    assert_eq!(flat.entries[0]["id"], "0");
    assert!(flat.entries[0]["parent_id"].is_null());
    assert_eq!(flat.entries[DEPTH - 1]["id"], (DEPTH - 1).to_string());
    assert_eq!(
        flat.entries[DEPTH - 1]["parent_id"],
        (DEPTH - 2).to_string()
    );

    tokio::spawn(async move { drop(snapshot) }).await.unwrap();

    expect_event(&mut coordinator, 81, "following_snapshot").await;
    expect_ready(&mut coordinator, 81, RemoteSessionContinuity::Initial).await;
    coordinator.close().await.unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_pending_request_can_drain_a_backpressured_update_stream() {
    let (listener, client) = listener_and_client().await;
    let (burst_sent, burst) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_websocket(&listener, Some(80)).await;
        socket_event(&mut socket, 80, "server_event_stream_ready").await;
        for cursor in 81..=280 {
            socket_event(&mut socket, cursor, "streaming").await;
        }
        burst_sent.send(()).unwrap();
        let command = socket.next().await.unwrap().unwrap().into_text().unwrap();
        let command: Value = serde_json::from_str(command.as_str()).unwrap();
        assert_eq!(command["requestId"], "during-stream");
        assert_eq!(command["command"]["type"], "abort");
    });

    let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, Some(80)).unwrap();
    expect_open(&mut coordinator, Some(80)).await;
    expect_ready(&mut coordinator, 80, RemoteSessionContinuity::SameWorker).await;
    timeout(Duration::from_secs(5), burst)
        .await
        .unwrap()
        .unwrap();
    let command = coordinator.send_request(
        "during-stream",
        RpcCommand::Abort {
            id: Some("abort".to_owned()),
        },
    );
    tokio::pin!(command);
    timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                result = &mut command => {
                    result.expect("request sent");
                    break;
                }
                update = coordinator.next_update() => assert!(update.is_some()),
            }
        }
    })
    .await
    .expect("send must complete while the client consumes updates");
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn silent_socket_reconnects_from_last_cursor_without_resending_an_unanswered_command() {
    let (listener, client) = listener_and_client().await;
    let (report_probe, probe) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut old = accept_websocket(&listener, Some(80)).await;
        socket_event(&mut old, 81, "retained").await;
        socket_event(&mut old, 81, "server_event_stream_ready").await;
        let command = old.next().await.unwrap().unwrap().into_text().unwrap();
        let command: Value = serde_json::from_str(command.as_str()).unwrap();
        assert_eq!(command["requestId"], "idle-rename");
        assert_eq!(command["command"]["id"], "rename");

        assert!(matches!(old.next().await, Some(Ok(Message::Ping(_)))));
        report_probe.send(()).unwrap();
        // Stop reading and writing without closing the first socket. The
        // automatic Pong queued by Tungstenite stays unsent.
        let mut new = accept_websocket(&listener, Some(81)).await;
        drop(old);
        socket_json(
            &mut new,
            json!({
                "type": "session_event",
                "sessionId": SESSION_ID,
                "cursor": 82,
                "replayed": true,
                "event": {"type": "unseen_while_disconnected"},
            }),
        )
        .await;
        socket_event(&mut new, 82, "server_event_stream_ready").await;
        let next = new.next().await;
        assert!(
            matches!(next, Some(Ok(Message::Close(_)))),
            "unexpected RPC after reconnect: {next:?}"
        );
    });

    let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, Some(80)).unwrap();
    expect_open(&mut coordinator, Some(80)).await;
    expect_event(&mut coordinator, 81, "retained").await;
    expect_ready(&mut coordinator, 81, RemoteSessionContinuity::SameWorker).await;
    coordinator
        .send_request(
            "idle-rename",
            RpcCommand::SetSessionName {
                id: Some("rename".to_owned()),
                name: "requested-name".to_owned(),
            },
        )
        .await
        .unwrap();

    timeout(Duration::from_secs(20), probe)
        .await
        .expect("client should probe an idle peer")
        .expect("peer should receive a WebSocket Ping");
    let update = timeout(Duration::from_secs(20), coordinator.next_update())
        .await
        .expect("client should abandon the silent socket after its probe")
        .expect("coordinator should continue reconnecting");
    assert!(
        matches!(update, RemoteSessionUpdate::RequestOutcomeUnknown { request_id: Some(ref request_id), ref command_id, ref command } if request_id == "idle-rename" && command_id == "rename" && command == "set_session_name"),
        "unexpected update: {update:?}"
    );
    assert!(matches!(
        next_status(&mut coordinator).await,
        Some(RemoteSessionConnectionStatus::Disconnected { error, .. })
            if error.contains("heartbeat timed out")
    ));

    expect_open(&mut coordinator, Some(81)).await;
    let RemoteSessionUpdate::Record(RpcOutputRecord::SessionEvent(event)) =
        require_update(&mut coordinator).await
    else {
        panic!("expected replay from the last received cursor");
    };
    assert_eq!(event.cursor, 82);
    assert!(event.replayed);
    assert_eq!(event.event["type"], "unseen_while_disconnected");
    expect_ready(&mut coordinator, 82, RemoteSessionContinuity::SameWorker).await;
    coordinator.close().await.unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn pong_keeps_an_idle_session_connected_past_the_first_deadline() {
    let (listener, client) = listener_and_client().await;
    let server = tokio::spawn(async move {
        let mut socket = accept_websocket(&listener, Some(81)).await;
        socket_event(&mut socket, 81, "server_event_stream_ready").await;
        for _ in 0..2 {
            assert!(matches!(socket.next().await, Some(Ok(Message::Ping(_)))));
            // Reading the Ping queued a matching Pong. Send it before waiting
            // for the next probe so the client sees traffic between probes.
            socket.flush().await.unwrap();
        }
        socket_event(&mut socket, 82, "following_pong").await;
        assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
    });

    let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, Some(81)).unwrap();
    expect_open(&mut coordinator, Some(81)).await;
    expect_ready(&mut coordinator, 81, RemoteSessionContinuity::SameWorker).await;
    let update = timeout(Duration::from_secs(36), coordinator.next_update())
        .await
        .expect("expected an event after two answered probes");
    assert!(
        matches!(update, Some(RemoteSessionUpdate::Record(RpcOutputRecord::SessionEvent(ref event))) if event.cursor == 82 && event.event["type"] == "following_pong"),
        "unexpected update: {update:?}"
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
    assert!(snapshot.flat_entries.is_none());
    assert!(snapshot.active_run.is_none());
    assert!(snapshot.last_run.is_none());
    assert!(snapshot.state.is_compacting.is_none());
    assert!(snapshot.active_compaction.is_none());
    assert!(snapshot.last_compaction.is_none());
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

#[tokio::test]
async fn protocol_version_mismatch_stops_coordinator_without_reconnecting() {
    // 1. /v2/health returns a different protocol version.
    {
        let (listener, client) = listener_and_client().await;
        let server = tokio::spawn(async move {
            let (mut stream, request) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            while !raw.ends_with(b"\r\n\r\n") {
                raw.push(stream.read_u8().await.unwrap());
            }
            let text = String::from_utf8(raw).unwrap();
            assert!(text.starts_with("GET /v2/health "), "{text}");
            let body = json!({"status": "ok", "protocolVersion": PROTOCOL_VERSION + 1});
            respond(
                &mut stream,
                "200 OK",
                "content-type: application/json\r\n",
                &body.to_string(),
            )
            .await;
            let _ = request;
        });
        let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, Some(1)).unwrap();
        assert!(matches!(
            next_status(&mut coordinator).await,
            Some(RemoteSessionConnectionStatus::Connecting { attempt: 1 })
        ));
        let Some(RemoteSessionConnectionStatus::Rejected { error }) =
            next_status(&mut coordinator).await
        else {
            panic!("expected terminal rejection on health protocol version mismatch");
        };
        assert_eq!(error.status(), 426);
        assert_eq!(
            error.code(),
            Some(RemoteServerHttpErrorCode::ProtocolVersionMismatch)
        );
        assert!(next_status(&mut coordinator).await.is_none());
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    // 2. WebSocket handshake omits the expected vanora.v4 subprotocol.
    {
        let (listener, client) = listener_and_client().await;
        let server = tokio::spawn(async move {
            let (mut stream, request) = accept_session_request(&listener).await;
            assert!(request.starts_with("GET /v2/sessions/session-id/ws?after=1 "));
            let key = request
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| value.trim().to_owned())
                })
                .unwrap();
            let accept = derive_accept_key(key.as_bytes());
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });
        let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, Some(1)).unwrap();
        assert!(matches!(
            next_status(&mut coordinator).await,
            Some(RemoteSessionConnectionStatus::Connecting { attempt: 1 })
        ));
        let status = next_status(&mut coordinator).await;
        let Some(RemoteSessionConnectionStatus::Rejected { error }) = status else {
            panic!("expected terminal rejection on WebSocket subprotocol mismatch, got {status:?}");
        };
        assert_eq!(error.status(), 426);
        assert_eq!(
            error.code(),
            Some(RemoteServerHttpErrorCode::ProtocolVersionMismatch)
        );
        assert!(next_status(&mut coordinator).await.is_none());
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    // 3. Server rejects WebSocket handshake with HTTP 426 Upgrade Required.
    {
        let (client, server) = serve_rejections(vec![http_reply(
            "426 Upgrade Required",
            "x-vanora-error-code: protocol_version_mismatch\r\n",
            "",
        )])
        .await;
        let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, None).unwrap();
        assert!(matches!(
            next_status(&mut coordinator).await,
            Some(RemoteSessionConnectionStatus::Connecting { attempt: 1 })
        ));
        let Some(RemoteSessionConnectionStatus::Rejected { error }) =
            next_status(&mut coordinator).await
        else {
            panic!("expected terminal rejection on HTTP 426");
        };
        assert_eq!(error.status(), 426);
        assert_eq!(
            error.code(),
            Some(RemoteServerHttpErrorCode::ProtocolVersionMismatch)
        );
        assert!(next_status(&mut coordinator).await.is_none());
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn snapshot_projection_counts_and_retains_compaction_branch_summary_and_runtime_notifications()
 {
    let entries = vec![
        json!({"id": "e1", "parent_id": null, "kind": "message", "data": {"type": "user", "payload": "hi"}}),
        json!({"id": "e2", "parent_id": "e1", "kind": "goal_state", "data": {"active": true}}),
        json!({"id": "e3", "parent_id": "e2", "kind": "compaction", "data": {"summary": "compacted"}}),
        json!({"id": "e4", "parent_id": "e3", "kind": "branch_summary", "data": {"summary": "branched"}}),
        json!({"id": "e5", "parent_id": "e4", "kind": "custom_message", "data": {"customType": "other", "text": "skip"}}),
        json!({"id": "e6", "parent_id": "e5", "kind": "custom_message", "data": {"customType": "runtime_notification", "text": "notice"}}),
        json!({"id": "e7", "parent_id": "e6", "kind": "plan_state", "data": {"active": false}}),
    ];
    let expected_messages = vec![
        entries[0]["data"].clone(),
        entries[2]["data"].clone(),
        entries[3]["data"].clone(),
        entries[5]["data"].clone(),
    ];

    // 1. Full snapshot through RemoteSessionCoordinator.
    {
        let (listener, client) = listener_and_client().await;
        let full_body = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "cursor": 10,
            "state": {"sessionId": SESSION_ID, "messageCount": 4},
            "entries": entries,
            "leafId": "e7",
        });
        let server = tokio::spawn(async move {
            let (mut stream, request) = accept_session_request(&listener).await;
            assert!(request.starts_with("GET /v2/sessions/session-id/snapshot "));
            respond(
                &mut stream,
                "200 OK",
                "content-type: application/json\r\n",
                &full_body.to_string(),
            )
            .await;
            let mut socket = accept_websocket(&listener, Some(10)).await;
            socket_event(&mut socket, 10, "server_event_stream_ready").await;
            assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
        });
        let mut coordinator = RemoteSessionCoordinator::spawn(client, SESSION_ID, None).unwrap();
        expect_open(&mut coordinator, Some(10)).await;
        let RemoteSessionUpdate::Snapshot(snapshot) = require_update(&mut coordinator).await else {
            panic!("expected full snapshot");
        };
        assert_eq!(snapshot.messages.messages, expected_messages);
        expect_ready(&mut coordinator, 10, RemoteSessionContinuity::Initial).await;
        coordinator.close().await.unwrap();
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    // 2. Recent snapshot with full active branch in window.
    {
        let (listener, client) = listener_and_client().await;
        let recent_body = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "cursor": 12,
            "state": {"sessionId": SESSION_ID, "messageCount": 4},
            "entries": entries,
            "leafId": "e7",
            "recentHistory": {"olderBefore": null},
        });
        let server = tokio::spawn(async move {
            let (mut stream, request) = accept_session_request(&listener).await;
            assert!(request.starts_with("GET /v2/sessions/session-id/snapshot/recent?limit=10 "));
            respond(
                &mut stream,
                "200 OK",
                "content-type: application/json\r\n",
                &recent_body.to_string(),
            )
            .await;
            let mut socket = accept_websocket(&listener, Some(12)).await;
            socket_event(&mut socket, 12, "server_event_stream_ready").await;
            assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
        });
        let mut coordinator =
            RemoteSessionCoordinator::spawn_recent(client, SESSION_ID, None, 10).unwrap();
        expect_open(&mut coordinator, Some(12)).await;
        let RemoteSessionUpdate::Snapshot(snapshot) = require_update(&mut coordinator).await else {
            panic!("expected recent snapshot");
        };
        assert_eq!(snapshot.messages.messages, expected_messages);
        expect_ready(&mut coordinator, 12, RemoteSessionContinuity::Initial).await;
        coordinator.close().await.unwrap();
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
}
