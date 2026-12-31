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
    net::{TcpListener, TcpSocket, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};
use vanora_core::protocol::{
    PermissionPreset, RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse, SandboxMode,
};
use vanora_core::remote::{
    RemoteGrantPermission, RemotePeer, RemoteServerHttpError, RemoteServerHttpErrorCode,
    RemoteSessionReader,
};
use vanora_core::runtime::{
    SessionId, SessionImport, SessionMetadata, SessionStore, ThinkingSelection,
};
use vanora_core::server::{DurableManager, SessionManager, serve};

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
    let owner = server.peer(OWNER_TOKEN);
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

    let viewer = server.peer(&view.bearer_token);
    let participant = server.peer(&full.bearer_token);
    for peer in [&viewer, &participant] {
        assert_eq!(download(peer, &session).await, html);
        assert_download_error(peer, &other, 403, None).await;
        let mut jsonl = Vec::new();
        let error = timeout(WAIT, peer.download_session_jsonl(&session, &mut jsonl))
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
    for peer in [&owner, &viewer] {
        assert_download_error(
            peer,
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
    let participant = server.peer(&full.bearer_token);
    assert_eq!(download(&participant, &session).await, html);
    let viewer = server.peer(&view.bearer_token);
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

#[tokio::test]
async fn guests_who_stop_reading_delay_only_guests_and_end_with_their_grant() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let project = directory.path();
    let store = SessionStore::project(project);
    let session_id = store
        .create(SessionMetadata::default())
        .expect("create persisted session")
        .id;
    // More than the socket buffers between the server and a client can hold, as
    // a code block, which takes the least time to render.
    let long_message = format!("```\n{}\n```", "界".repeat(4 * 1024 * 1024));
    store
        .append(
            session_id,
            "message",
            json!({"type": "user", "payload": long_message}),
        )
        .expect("append long message");
    let server = TestServer::start(project).await;
    let owner = server.peer(OWNER_TOKEN);
    let session = session_id.to_string();
    let view = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .expect("create view grant");

    let stalled = server.fill_guest_slots(&session, &view.bearer_token).await;
    // One more guest waits for the others. The owner does not.
    let mut next = Box::pin(server.begin_download(&session, &view.bearer_token));
    tokio::select! {
        biased;
        (status, _) = &mut next => panic!("a fifth guest download began: {status}"),
        html = download(&owner, &session) => assert!(html.ends_with("</html>\n")),
    }

    owner
        .revoke_session_grant(&view.grant.grant_id)
        .await
        .expect("revoke view grant");
    let (status, _) = timeout(WAIT, next).await.expect("next guest download");
    assert_eq!(status, 401);
    // Each of the four notices the revocation by itself. Only once the last
    // one has are all of their slots free again.
    let other_view = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .expect("create another view grant");
    let _others = server
        .fill_guest_slots(&session, &other_view.bearer_token)
        .await;
    for mut body in stalled {
        let mut rest = Vec::new();
        // A download that is cut off can also end with a reset.
        let _ = timeout(WAIT, body.read_to_end(&mut rest))
            .await
            .expect("end of the guest download");
        assert!(!rest.ends_with(b"0\r\n\r\n"), "complete download");
    }
    server.stop().await;
}

#[tokio::test]
async fn export_html_rpc_requires_owner_writable_permissions_and_html_extension() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let project = directory.path();
    let store = SessionStore::project(project);
    let session_id = store
        .create(SessionMetadata::new(json!({
            "name": "RPC export guard",
            "provider": "openai",
            "model": "chat-latest",
        })))
        .expect("create persisted session")
        .id;
    store
        .append(
            session_id,
            "message",
            json!({"type": "user", "payload": "export guard message"}),
        )
        .expect("append entry");

    let server = TestServer::start_in(project, project).await;
    let owner = server.peer(OWNER_TOKEN);
    let session = session_id.to_string();

    let view = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .expect("create view grant");
    let full = owner
        .create_session_grant(&session, RemoteGrantPermission::Full)
        .await
        .expect("create full grant");

    // 1. Both View and Full grants are forbidden from invoking export_html.
    for (label, token) in [("view", &view.bearer_token), ("full", &full.bearer_token)] {
        let peer = server.peer(token);
        let (mut writer, mut reader) = peer
            .connect_session(&session)
            .await
            .expect("connect grant socket")
            .into_parts();
        let target = project.join(format!("{label}.html"));
        let req_id = format!("{label}-export");
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::ExportHtml {
                id: Some(req_id.clone()),
                output_path: Some(target.to_string_lossy().into_owned()),
            }))
            .await
            .expect("send grant export_html");
        let reply = next_response_with_id(&mut reader, &req_id).await;
        assert!(!reply.success, "{label} grant must be forbidden: {reply:?}");
        assert!(
            reply
                .error
                .as_deref()
                .is_some_and(|err| err.contains("permission denied")),
            "{reply:?}"
        );
        assert!(!target.exists());
        // A checkpoint preview can disclose the host's local file contents.
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::Checkpoint {
                id: Some("preview".to_owned()),
                options: vanora_core::protocol::CheckpointOptions::Restore {
                    target_id: store
                        .load(session_id)
                        .unwrap()
                        .active_leaf
                        .unwrap()
                        .to_string(),
                    scope: vanora_core::protocol::CheckpointScope::Files,
                    confirmation: None,
                },
            }))
            .await
            .expect("send checkpoint preview");
        let reply = next_response_with_id(&mut reader, "preview").await;
        assert!(
            !reply.success
                && reply
                    .error
                    .as_deref()
                    .is_some_and(|err| err.contains("permission denied")),
            "{label}: {reply:?}"
        );
        writer.close().await.expect("close grant socket");
    }

    // 2. Owner succeeds with .html and case-insensitive .HTM paths, and default path.
    let (mut owner_writer, mut owner_reader) = owner
        .connect_session(&session)
        .await
        .expect("connect owner socket")
        .into_parts();
    for (id, file) in [("html-ok", "export.html"), ("htm-ok", "EXPORT.HTM")] {
        let target = project.join(file);
        owner_writer
            .send_record(RpcInputRecord::Command(RpcCommand::ExportHtml {
                id: Some(id.to_owned()),
                output_path: Some(target.to_string_lossy().into_owned()),
            }))
            .await
            .expect("send owner export_html");
        let reply = next_response_with_id(&mut owner_reader, id).await;
        assert!(reply.success, "owner {file} export must succeed: {reply:?}");
        assert!(target.exists(), "exported file {file} must exist");
    }

    // 3. Owner is rejected for non-.html/.htm output paths.
    for (id, bad_file) in [
        ("bad-txt", "overwrite.txt"),
        ("bad-sh", "overwrite.sh"),
        ("bad-slash", "dir.html/"),
    ] {
        let target = project.join(bad_file);
        owner_writer
            .send_record(RpcInputRecord::Command(RpcCommand::ExportHtml {
                id: Some(id.to_owned()),
                output_path: Some(target.to_string_lossy().into_owned()),
            }))
            .await
            .expect("send bad path export_html");
        let reply = next_response_with_id(&mut owner_reader, id).await;
        assert!(
            !reply.success,
            "non-HTML path {bad_file} must fail: {reply:?}"
        );
        assert!(
            reply
                .error
                .as_deref()
                .is_some_and(|err| err.contains(".html or .htm")),
            "{reply:?}"
        );
        assert!(!target.exists());
    }

    // 4. Owner is rejected when session permissions are ReadOnly (preset or custom sandbox_mode).
    owner_writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetPermissionPreset {
            id: Some("set-ro".to_owned()),
            preset: PermissionPreset::ReadOnly,
        }))
        .await
        .expect("set read-only preset");
    assert!(
        next_response_with_id(&mut owner_reader, "set-ro")
            .await
            .success
    );

    let ro_target = project.join("readonly.html");
    owner_writer
        .send_record(RpcInputRecord::Command(RpcCommand::ExportHtml {
            id: Some("ro-export".to_owned()),
            output_path: Some(ro_target.to_string_lossy().into_owned()),
        }))
        .await
        .expect("send export in read-only preset");
    let reply = next_response_with_id(&mut owner_reader, "ro-export").await;
    assert!(!reply.success, "ReadOnly preset must block export_html");
    assert!(
        reply
            .error
            .as_deref()
            .is_some_and(|err| err.contains("read-only")),
        "{reply:?}"
    );
    assert!(!ro_target.exists());

    // Custom permissions with ReadOnly sandbox mode also block export_html.
    owner_writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetPermissions {
            id: Some("set-custom-ro".to_owned()),
            preset: Some(PermissionPreset::AskForApproval),
            sandbox_mode: Some(SandboxMode::ReadOnly),
            approval_policy: None,
            auto_review: None,
            network_access: None,
        }))
        .await
        .expect("set custom read-only sandbox");
    let reply = next_response_with_id(&mut owner_reader, "set-custom-ro").await;
    assert!(reply.success);
    if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        let data = reply.data.expect("applied permission settings");
        assert_eq!(
            data["sandboxCapabilities"]["effective"]["mode"],
            "read-only"
        );
    }
    owner_writer
        .send_record(RpcInputRecord::Command(RpcCommand::ExportHtml {
            id: Some("custom-ro-export".to_owned()),
            output_path: Some(ro_target.to_string_lossy().into_owned()),
        }))
        .await
        .expect("send export in custom read-only sandbox");
    let reply = next_response_with_id(&mut owner_reader, "custom-ro-export").await;
    assert!(!reply.success, "ReadOnly sandbox must block export_html");
    assert!(!ro_target.exists());

    // 5. Newly created unsaved workers can still be exported as HTML and JSONL
    // before their first persisted message is written to disk.
    let unsaved = owner
        .create_session()
        .await
        .expect("create unsaved workspace session");
    let unsaved_id: SessionId = unsaved.parse().expect("valid session ID");
    assert!(
        !store
            .sessions_dir()
            .join(format!("{unsaved}.jsonl"))
            .exists(),
        "fresh workspace session should stay unsaved until its first entry"
    );
    let unsaved_html = download(&owner, &unsaved).await;
    assert!(unsaved_html.starts_with("<!doctype html>"));
    assert!(unsaved_html.ends_with("</html>\n"));
    let mut unsaved_jsonl = Vec::new();
    timeout(
        WAIT,
        owner.download_session_jsonl(&unsaved, &mut unsaved_jsonl),
    )
    .await
    .expect("unsaved JSONL download timeout")
    .expect("download unsaved session JSONL");
    let imported =
        SessionImport::read_jsonl(unsaved_jsonl.as_slice()).expect("parse unsaved session JSONL");
    assert_eq!(imported.session_id(), unsaved_id);

    owner_writer.close().await.expect("close owner socket");
    server.stop().await;
}

async fn next_response_with_id(reader: &mut RemoteSessionReader, expected_id: &str) -> RpcResponse {
    timeout(WAIT, async {
        loop {
            let record = reader
                .receive_record()
                .await
                .expect("read WS record")
                .expect("WS remained open");
            if let RpcOutputRecord::Response(reply) = record
                && reply.id.as_deref() == Some(expected_id)
            {
                return reply;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for response {expected_id}"))
}

async fn download(peer: &RemotePeer, session: &str) -> String {
    let mut html = Vec::new();
    timeout(WAIT, peer.download_session_html(session, &mut html))
        .await
        .expect("HTML download timeout")
        .expect("download session HTML");
    String::from_utf8(html).expect("UTF-8 HTML attachment")
}

async fn assert_download_error(
    peer: &RemotePeer,
    session: &str,
    status: u16,
    code: Option<RemoteServerHttpErrorCode>,
) {
    let mut html = Vec::new();
    let error = timeout(WAIT, peer.download_session_html(session, &mut html))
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
        Self::start_in(project, &project.join("missing-workspace")).await
    }

    async fn start_in(project: &Path, workspace: &Path) -> Self {
        let project = project.to_path_buf();
        let workspace = workspace.to_path_buf();
        let (ready, address) = oneshot::channel();
        let (shutdown, stopping) = oneshot::channel();
        // Dropping the dedicated runtime also releases the listener's database handles.
        let task = tokio::task::spawn_blocking(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build server runtime")
                .block_on(async move {
                    let mut config =
                        test_config(&workspace, "chat-latest", ThinkingSelection::Unspecified);
                    // The user's Vanora directory, which keeps the archive
                    // marks, lies outside the conversation's folder, which
                    // may be missing.
                    config.agent_user_dir = project.join(".vanora/agents");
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

    fn peer(&self, token: &str) -> RemotePeer {
        RemotePeer::new(&format!("http://{}", self.address), token).expect("remote peer")
    }

    /// Begin as many downloads as guests may have at a time, without reading them.
    async fn fill_guest_slots(&self, session: &str, token: &str) -> Vec<TcpStream> {
        let mut downloads = Vec::new();
        for _ in 0..4 {
            let (status, body) = timeout(WAIT, self.begin_download(session, token))
                .await
                .expect("guest download");
            assert_eq!(status, 200);
            downloads.push(body);
        }
        downloads
    }

    /// Ask for an export and read only the head of the response.
    async fn begin_download(&self, session: &str, token: &str) -> (u16, TcpStream) {
        let socket = TcpSocket::new_v4().expect("create a socket");
        // The system may otherwise let the buffer grow until it holds the whole
        // export, and a download that nobody reads would not stall.
        socket
            .set_recv_buffer_size(64 * 1024)
            .expect("limit the receive buffer");
        let mut stream = socket.connect(self.address).await.expect("connect HTTP");
        let request = format!(
            "GET /v2/sessions/{session}/export.html HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n",
            self.address
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("send GET request");
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.expect("read response head"));
        }
        let status = String::from_utf8_lossy(&head)
            .split_whitespace()
            .nth(1)
            .expect("HTTP status code")
            .parse()
            .expect("numeric HTTP status");
        (status, stream)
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
