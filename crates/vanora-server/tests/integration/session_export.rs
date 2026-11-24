use crate::common;

use std::{
    collections::HashMap,
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    time::Duration,
};

use common::test_config;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};
use vanora_client::{
    RemoteGrantPermission, RemoteServerClient, RemoteServerHttpError, RemoteServerHttpErrorCode,
};
use vanora_core::{SessionId, SessionMetadata, SessionStore, ThinkingSelection};
use vanora_server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-session-export-test-token";
const WAIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn downloads_the_saved_tree_with_session_scoped_authorization() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let project = directory.path();
    let store = SessionStore::project(project);
    let session_id = store
        .create(SessionMetadata::new(json!({"name": "Branches <&>"})))
        .expect("create persisted session")
        .id;
    let parent = store
        .append(
            session_id,
            "message",
            json!({"type": "user", "payload": "Root message 根"}),
        )
        .expect("append root");
    let inactive = store
        .append(
            session_id,
            "message",
            json!({"type": "user", "payload": "<script>saved sibling</script>"}),
        )
        .expect("append first branch");
    store.fork(session_id, parent.id).expect("fork at root");
    let long_answer = format!("Selected branch {} end of branch", "界".repeat(50_000));
    let leaf = store
        .append(
            session_id,
            "message",
            json!({"type": "assistant", "payload": {"text": long_answer}}),
        )
        .expect("append selected leaf");
    let other_id = store
        .create(SessionMetadata::default())
        .expect("create unrelated session")
        .id;
    let source_path = store.sessions_dir().join(format!("{session_id}.jsonl"));
    let source = fs::read(&source_path).expect("read saved session before download");
    let server = TestServer::start(project).await;
    let owner = server.client(OWNER_TOKEN);
    let session = session_id.to_string();
    let other = other_id.to_string();

    let view = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .expect("create matching view grant");
    let full = owner
        .create_session_grant(&session, RemoteGrantPermission::Full)
        .await
        .expect("create matching full grant");

    let html = download(&owner, &session).await;
    assert!(html.starts_with("<!doctype html>"));
    assert!(html.ends_with("</html>\n"));
    assert!(html.contains("<title>Branches &lt;&amp;&gt;</title>"));
    assert!(html.contains("Root message 根"));
    assert!(html.contains("&lt;script&gt;saved sibling&lt;/script&gt;"));
    assert!(!html.contains("<script>"));
    assert!(html.contains(&long_answer), "incomplete assistant content");
    for id in [parent.id, inactive.id, leaf.id] {
        assert!(html.contains(&format!("href=\"#entry-{id}\"")));
    }
    assert!(html.contains(&format!("class=\"entry active\" id=\"entry-{}\"", leaf.id)));
    assert!(html.contains(&format!("class=\"entry\" id=\"entry-{}\"", inactive.id)));

    let (status, headers) = server.head(&session, Some(OWNER_TOKEN)).await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(
        headers["content-disposition"],
        format!("attachment; filename=\"vanora-session-{session}.html\"")
    );
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert!(headers["content-security-policy"].contains("default-src 'none'"));
    let (status, headers) = server.head(&session, None).await;
    assert_eq!(status, 401);
    assert!(!headers.contains_key("content-disposition"));

    let mut jsonl = Vec::new();
    timeout(WAIT, owner.download_session_jsonl(&session, &mut jsonl))
        .await
        .expect("JSONL download timeout")
        .expect("download session JSONL");
    assert_eq!(jsonl, source);

    let viewer = server.client(&view.bearer_token);
    let participant = server.client(&full.bearer_token);
    for client in [&viewer, &participant] {
        assert_eq!(download(client, &session).await, html);
        assert_download_error(client, &other, 403, None).await;
        let mut jsonl = Vec::new();
        let error = timeout(WAIT, client.download_session_jsonl(&session, &mut jsonl))
            .await
            .expect("unauthorized JSONL download timeout")
            .expect_err("session grants cannot download the native JSONL");
        assert_eq!(
            error
                .downcast_ref::<RemoteServerHttpError>()
                .expect("HTTP error")
                .status(),
            403
        );
        assert!(jsonl.is_empty());
    }
    for missing in [
        SessionId::new().to_string(),
        "invalid-session-id".to_owned(),
    ] {
        assert_download_error(
            &owner,
            &missing,
            404,
            Some(RemoteServerHttpErrorCode::SessionNotFound),
        )
        .await;
    }

    let error = owner
        .session_snapshot(&session)
        .await
        .expect_err("worker cannot start with the missing working directory");
    let error = error
        .downcast_ref::<RemoteServerHttpError>()
        .expect("snapshot error has HTTP status");
    assert_eq!(error.status(), 503);

    owner
        .archive_session(&session)
        .await
        .expect("archive session");
    for client in [&owner, &viewer] {
        assert_download_error(
            client,
            &session,
            409,
            Some(RemoteServerHttpErrorCode::SessionArchived),
        )
        .await;
    }
    owner
        .restore_session(&session)
        .await
        .expect("restore session");
    owner
        .revoke_session_grant(&view.grant.grant_id)
        .await
        .expect("revoke view grant");
    assert_download_error(&viewer, &session, 401, None).await;
    server.stop().await;

    let server = TestServer::start(project).await;
    let participant = server.client(&full.bearer_token);
    assert_eq!(download(&participant, &session).await, html);
    let viewer = server.client(&view.bearer_token);
    assert_download_error(&viewer, &session, 401, None).await;
    server.stop().await;

    assert_eq!(
        fs::read(&source_path).expect("read session after download"),
        source
    );
    assert!(
        !project
            .join(format!("vanora-session-{session_id}.html"))
            .exists()
    );
    assert!(!project.join("missing-workspace").exists());
}

async fn download(client: &RemoteServerClient, session: &str) -> String {
    let mut html = Vec::new();
    timeout(WAIT, client.download_session_html(session, &mut html))
        .await
        .expect("HTML download timeout")
        .expect("download session HTML");
    String::from_utf8(html).expect("UTF-8 HTML attachment")
}

async fn assert_download_error(
    client: &RemoteServerClient,
    session: &str,
    status: u16,
    code: Option<RemoteServerHttpErrorCode>,
) {
    let mut html = Vec::new();
    let error = timeout(WAIT, client.download_session_html(session, &mut html))
        .await
        .expect("failed HTML download timeout")
        .expect_err("expected download error");
    let error = error
        .downcast_ref::<RemoteServerHttpError>()
        .expect("download error has HTTP status");
    assert_eq!(error.status(), status);
    assert_eq!(error.code(), code);
    assert!(html.is_empty());
}

struct TestServer {
    address: SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl TestServer {
    async fn start(project: &Path) -> Self {
        let project = project.to_path_buf();
        let (ready, address) = oneshot::channel();
        let (shutdown, stopping) = oneshot::channel();
        // Dropping the dedicated runtime also releases the listener's database handles.
        let task = tokio::task::spawn_blocking(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build server runtime")
                .block_on(async move {
                    let config = test_config(
                        &project.join("missing-workspace"),
                        "chat-latest",
                        ThinkingSelection::Unspecified,
                    );
                    let sessions = SessionManager::new(SessionStore::project(&project), config);
                    let durable =
                        DurableManager::open(project.join("durable.sqlite")).expect("open Durable");
                    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                        .await
                        .expect("bind server");
                    ready
                        .send(listener.local_addr().expect("listener address"))
                        .expect("report server address");
                    tokio::select! {
                        result = serve(
                            listener,
                            sessions.clone(),
                            durable,
                            OWNER_TOKEN.to_owned(),
                            project.join("grants.sqlite"),
                        ) => panic!("test server stopped early: {result:?}"),
                        _ = stopping => {},
                    }
                    sessions.shutdown_workers().await.expect("stop workers");
                });
        });
        let address = timeout(WAIT, address)
            .await
            .expect("server startup timeout")
            .expect("server address");
        Self {
            address,
            shutdown,
            task,
        }
    }

    fn client(&self, token: &str) -> RemoteServerClient {
        RemoteServerClient::new(&format!("http://{}", self.address), token).expect("remote client")
    }

    async fn head(&self, session: &str, token: Option<&str>) -> (u16, HashMap<String, String>) {
        timeout(WAIT, async {
            let mut stream = TcpStream::connect(self.address)
                .await
                .expect("connect HTTP");
            let authorization = token
                .map(|token| format!("Authorization: Bearer {token}\r\n"))
                .unwrap_or_default();
            let request = format!(
                "HEAD /v2/sessions/{session}/export.html HTTP/1.1\r\nHost: {}\r\n{authorization}Connection: close\r\n\r\n",
                self.address
            );
            stream
                .write_all(request.as_bytes())
                .await
                .expect("send HEAD request");
            let mut response = String::new();
            stream
                .read_to_string(&mut response)
                .await
                .expect("read HEAD response");
            let (head, body) = response.split_once("\r\n\r\n").expect("HEAD delimiter");
            assert!(body.is_empty(), "HEAD must have no body");
            let mut lines = head.lines();
            let status = lines
                .next()
                .expect("HTTP status line")
                .split_whitespace()
                .nth(1)
                .expect("HTTP status code")
                .parse()
                .expect("numeric HTTP status");
            let headers = lines
                .map(|line| {
                    let (name, value) = line.split_once(':').expect("HTTP header");
                    (name.to_ascii_lowercase(), value.trim().to_owned())
                })
                .collect();
            (status, headers)
        })
        .await
        .expect("HTTP HEAD timeout")
    }

    async fn stop(self) {
        self.shutdown.send(()).expect("stop server");
        timeout(WAIT, self.task)
            .await
            .expect("server shutdown timeout")
            .expect("join server runtime");
    }
}
