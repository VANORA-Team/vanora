use std::time::Duration;

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
    time::timeout,
};
use vanora_client::{
    RemoteServerClient, RemoteServerHttpError, RemoteServerHttpErrorCode,
    RemoteSessionConnectionStatus, RemoteSessionCoordinator, RemoteSessionUpdate,
};

async fn serve_rejections(replies: Vec<String>) -> (RemoteServerClient, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut replies = replies.into_iter().peekable();
        while replies.peek().is_some() {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            let reply = if request.starts_with(b"GET /v2/health ") {
                let body = format!(
                    r#"{{"status":"ok","protocolVersion":{}}}"#,
                    vanora_protocol::PROTOCOL_VERSION,
                );
                http_reply("200 OK", "content-type: application/json\r\n", &body)
            } else {
                assert!(request.starts_with(b"GET /v2/sessions/session-id/ws "));
                replies.next().expect("expected WebSocket handshake")
            };
            stream.write_all(reply.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    (
        RemoteServerClient::new(&base_url, "test-token").unwrap(),
        task,
    )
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
