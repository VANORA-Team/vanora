mod common;

#[cfg(unix)]
use std::collections::HashMap;
use std::{net::Ipv4Addr, time::Duration};

use common::test_config;
use serde_json::json;
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};
use vanora_client::{
    RemoteGrantPermission, RemoteServerClient, RemoteServerHttpError, RemoteServerHttpErrorCode,
    RemoteSessionConnectionStatus, RemoteSessionContinuity, RemoteSessionCoordinator,
    RemoteSessionReader, RemoteSessionUpdate,
};
use vanora_core::{SessionId, SessionMetadata, SessionStore, ThinkingSelection};
use vanora_protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse, SessionEventEnvelope,
};
use vanora_server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-websocket-test-token";
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

struct TestServer {
    url: String,
    sessions: SessionManager,
    task: JoinHandle<anyhow::Result<()>>,
    directory: tempfile::TempDir,
}

impl TestServer {
    async fn start() -> Self {
        let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
        let sessions = SessionManager::new(
            SessionStore::project(directory.path()),
            test_config(
                directory.path(),
                "chat-latest",
                ThinkingSelection::Unspecified,
            ),
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind server");
        let address = listener.local_addr().expect("local address");
        let durable = DurableManager::open(directory.path().join("durable.sqlite"))
            .expect("open Durable database");
        let task = tokio::spawn(serve(
            listener,
            sessions.clone(),
            durable,
            OWNER_TOKEN.to_owned(),
            directory.path().join("grants.sqlite"),
        ));
        Self {
            url: format!("http://{address}"),
            sessions,
            task,
            directory,
        }
    }

    fn client(&self, token: &str) -> RemoteServerClient {
        RemoteServerClient::new(&self.url, token).expect("build remote client")
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
        self.sessions
            .shutdown_workers()
            .await
            .expect("stop workers");
    }
}

async fn next_record(reader: &mut RemoteSessionReader) -> RpcOutputRecord {
    timeout(RESPONSE_TIMEOUT, reader.receive_record())
        .await
        .expect("timed out waiting for a WebSocket record")
        .expect("read WebSocket record")
        .expect("server closed WebSocket without a response")
}

async fn next_response(reader: &mut RemoteSessionReader) -> RpcResponse {
    loop {
        if let RpcOutputRecord::Response(reply) = next_record(reader).await {
            return reply;
        }
    }
}

async fn next_success(reader: &mut RemoteSessionReader) -> RpcResponse {
    let reply = next_response(reader).await;
    assert!(reply.success, "{} failed: {:?}", reply.command, reply.error);
    reply
}

async fn next_name_event(reader: &mut RemoteSessionReader, name: &str) -> SessionEventEnvelope {
    loop {
        if let RpcOutputRecord::SessionEvent(event) = next_record(reader).await
            && event.event["type"] == "session_info_changed"
        {
            assert_eq!(event.event["name"], name);
            return event;
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn websocket_can_read_and_abort_while_bash_and_its_duplicate_are_pending() {
    let server = TestServer::start().await;
    let client = server.client(OWNER_TOKEN);
    let session_id = client.create_session().await.expect("create session");
    let (mut writer, mut reader) = client
        .connect_session(&session_id)
        .await
        .expect("connect session")
        .into_parts();

    let bash = |id: &str| RpcCommand::Bash {
        id: Some(id.to_owned()),
        command: "printf 'started\\n'; exec sleep 60".to_owned(),
        exclude_from_context: false,
    };
    writer
        .send_request("bash-operation", bash("bash-first"))
        .await
        .expect("start bash");
    let started_cursor = loop {
        match next_record(&mut reader).await {
            RpcOutputRecord::SessionEvent(envelope)
                if envelope.event["type"] == "bash_execution_update"
                    && envelope.event["id"] == "bash-first" =>
            {
                break envelope.cursor;
            }
            RpcOutputRecord::Response(reply) => panic!("bash returned before streaming: {reply:?}"),
            _ => {}
        }
    };

    let before = timeout(RESPONSE_TIMEOUT, client.session_snapshot(&session_id))
        .await
        .expect("snapshot while Bash is running")
        .expect("read worker snapshot");
    assert!(before.cursor >= started_cursor);
    assert_eq!(before.state.message_count, 0);

    writer
        .send_request("bash-operation", bash("bash-retry"))
        .await
        .expect("send duplicate bash");
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some("state".to_owned()),
        }))
        .await
        .expect("request state");
    let state = next_success(&mut reader).await;
    assert_eq!(state.id.as_deref(), Some("state"));
    assert_eq!(state.data.expect("state data")["sessionId"], session_id);

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::AbortBash {
            id: Some("abort".to_owned()),
        }))
        .await
        .expect("abort through the same socket");
    let mut replies = HashMap::new();
    for _ in 0..3 {
        let reply = next_success(&mut reader).await;
        replies.insert(reply.id.clone().expect("correlation ID"), reply);
    }
    assert_eq!(replies["abort"].command, "abort_bash");
    let first_bash = replies["bash-first"].data.as_ref().expect("bash result");
    assert_eq!(first_bash["cancelled"], true);
    assert_eq!(replies["bash-retry"].data.as_ref(), Some(first_bash));

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
            id: Some("history".to_owned()),
        }))
        .await
        .expect("request transcript");
    let history = next_success(&mut reader)
        .await
        .data
        .expect("transcript data");
    assert_eq!(history["messages"].as_array().expect("messages").len(), 1);

    let after = client
        .session_snapshot(&session_id)
        .await
        .expect("snapshot after Bash");
    assert!(after.cursor > before.cursor);
    assert_eq!(after.state.message_count, 1);
    assert_eq!(
        after.entries.entries.last().expect("Bash result entry")["id"].as_str(),
        after.entries.leaf_id.as_deref()
    );

    writer.close().await.expect("close WebSocket");
    server.stop().await;
}

#[tokio::test]
async fn shared_session_grants_enforce_access_and_replay_updates() {
    let server = TestServer::start().await;
    let owner = server.client(OWNER_TOKEN);
    let session = owner.create_session().await.expect("create shared session");
    let private = owner
        .create_session()
        .await
        .expect("create private session");
    let view = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .expect("issue view grant");
    let full = owner
        .create_session_grant(&session, RemoteGrantPermission::Full)
        .await
        .expect("issue full grant");
    let viewer = server.client(&view.bearer_token);
    let participant = server.client(&full.bearer_token);

    assert_eq!(
        viewer
            .list_sessions()
            .await
            .expect("list visible sessions")
            .as_slice(),
        std::slice::from_ref(&session)
    );
    let Err(error) = viewer.connect_session(&private).await else {
        panic!("view grant opened an unrelated session");
    };
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .expect("HTTP error")
            .status(),
        403
    );
    let error = viewer
        .session_snapshot(&private)
        .await
        .expect_err("deny snapshot from another session");
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .expect("HTTP error")
            .status(),
        403
    );
    let Err(error) = owner.connect_session(&SessionId::new().to_string()).await else {
        panic!("owner opened a missing session");
    };
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .expect("HTTP error")
            .code(),
        Some(RemoteServerHttpErrorCode::SessionNotFound)
    );

    let (mut owner_writer, mut owner_reader) = owner
        .connect_session(&session)
        .await
        .expect("connect owner")
        .into_parts();
    let (mut view_writer, mut view_reader) = viewer
        .connect_session(&session)
        .await
        .expect("connect viewer")
        .into_parts();
    let (mut full_writer, mut full_reader) = participant
        .connect_session(&session)
        .await
        .expect("connect participant")
        .into_parts();

    let rename = |name: &str| {
        RpcInputRecord::Command(RpcCommand::SetSessionName {
            id: Some(name.to_owned()),
            name: name.to_owned(),
        })
    };
    view_writer
        .send_record(rename("forbidden-name"))
        .await
        .expect("send viewer command");
    let denied = next_response(&mut view_reader).await;
    assert_eq!(denied.id.as_deref(), Some("forbidden-name"));
    assert!(!denied.success);

    full_writer
        .send_record(rename("shared-name"))
        .await
        .expect("send participant command");
    next_success(&mut full_reader).await;
    let live_owner = next_name_event(&mut owner_reader, "shared-name").await;
    let live_viewer = next_name_event(&mut view_reader, "shared-name").await;
    assert_eq!(live_owner.cursor, live_viewer.cursor);
    assert!(!live_viewer.replayed);
    let snapshot = viewer
        .session_snapshot(&session)
        .await
        .expect("view grant can read snapshot");
    assert_eq!(snapshot.state.session_name.as_deref(), Some("shared-name"));
    assert_eq!(snapshot.cursor, live_viewer.cursor);
    view_writer.close().await.expect("disconnect viewer");

    full_writer
        .send_record(rename("while-viewer-offline"))
        .await
        .expect("rename while offline");
    next_success(&mut full_reader).await;
    let live = next_name_event(&mut owner_reader, "while-viewer-offline").await;
    let (mut reconnected_writer, mut reconnected_reader) = viewer
        .connect_session_after(&session, Some(snapshot.cursor))
        .await
        .expect("reconnect viewer")
        .into_parts();
    let replayed = next_name_event(&mut reconnected_reader, "while-viewer-offline").await;
    assert_eq!(live.cursor, replayed.cursor);
    assert!(replayed.replayed);

    owner
        .revoke_session_grant(&full.grant.grant_id)
        .await
        .expect("revoke grant");
    timeout(RESPONSE_TIMEOUT, async {
        while full_reader
            .receive_record()
            .await
            .expect("read closing socket")
            .is_some()
        {}
    })
    .await
    .expect("revoked connection did not close");
    let Err(error) = participant.connect_session(&session).await else {
        panic!("revoked credential reconnected");
    };
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .expect("HTTP error")
            .status(),
        401
    );
    let error = participant
        .session_snapshot(&session)
        .await
        .expect_err("deny snapshot after revocation");
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .expect("HTTP error")
            .status(),
        401
    );

    reconnected_writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some("state".to_owned()),
        }))
        .await
        .expect("query with remaining view grant");
    let state = next_success(&mut reconnected_reader)
        .await
        .data
        .expect("state data");
    assert_eq!(state["sessionName"], "while-viewer-offline");

    reconnected_writer
        .close()
        .await
        .expect("close viewer socket");
    owner_writer.close().await.expect("close owner socket");
    server.stop().await;
}

#[tokio::test]
async fn resync_restores_a_deep_active_branch_from_one_snapshot() {
    let server = TestServer::start().await;
    let store = SessionStore::project(server.directory.path());
    let session = store
        .create(SessionMetadata::new(json!({
            "provider": "openai", "model": "chat-latest",
        })))
        .expect("seed a stored session");
    let mut anchor = None;
    for index in 0..80 {
        let entry = store
            .append(
                session.id,
                "message",
                json!({"type":"user", "payload":format!("message {index}")}),
            )
            .expect("extend deep branch");
        anchor = Some(entry.id);
    }
    let anchor = anchor.expect("last ancestor");
    store
        .append(
            session.id,
            "message",
            json!({"type":"user", "payload":"inactive branch"}),
        )
        .expect("add sibling branch");
    store.fork(session.id, anchor).expect("select parent again");
    let leaf = store
        .append(
            session.id,
            "message",
            json!({"type":"user", "payload":"active branch"}),
        )
        .expect("select active branch tip");
    let session_id = session.id.to_string();
    let leaf_id = leaf.id.to_string();

    let client = server.client(OWNER_TOKEN);
    let wire = client
        .session_snapshot(&session_id)
        .await
        .expect("read flat snapshot");
    assert_eq!(wire.entries.entries.len(), 82);
    assert_eq!(wire.entries.leaf_id.as_deref(), Some(leaf_id.as_str()));
    assert_eq!(wire.state.message_count, 81);

    let mut coordinator = RemoteSessionCoordinator::spawn(client, &session_id, Some(u64::MAX))
        .expect("resume from an expired cursor");
    timeout(RESPONSE_TIMEOUT, async {
        let mut resyncing = false;
        let mut recovered = false;
        while let Some(update) = coordinator.next_update().await {
            match update {
                RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Resyncing {
                    ..
                }) => {
                    resyncing = true;
                }
                RemoteSessionUpdate::Snapshot(snapshot) => {
                    assert!(resyncing);
                    assert_eq!(snapshot.cursor, Some(wire.cursor));
                    assert_eq!(snapshot.tree.leaf_id.as_deref(), Some(leaf_id.as_str()));
                    assert_eq!(snapshot.messages.messages.len(), 81);
                    assert_eq!(snapshot.messages.messages[80]["payload"], "active branch");
                    recovered = true;
                }
                RemoteSessionUpdate::Record(RpcOutputRecord::SessionEvent(_)) => {
                    assert!(recovered, "events arrived before the recovery snapshot");
                }
                RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Ready {
                    cursor,
                    continuity,
                }) => {
                    assert!(
                        recovered,
                        "connection became ready before the recovery snapshot"
                    );
                    assert_eq!(cursor, Some(wire.cursor));
                    assert_eq!(continuity, RemoteSessionContinuity::Recovered);
                    return;
                }
                RemoteSessionUpdate::SnapshotFailed { error } => panic!("snapshot failed: {error}"),
                _ => {}
            }
        }
        panic!("coordinator closed before restoring the snapshot");
    })
    .await
    .expect("recover session on the same branch");
    coordinator.close().await.expect("close coordinator");
    server.stop().await;
}
