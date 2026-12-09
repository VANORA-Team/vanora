use crate::common;

use std::{net::Ipv4Addr, path::Path, time::Duration};

use common::test_config;
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};
use vanora::client::{
    RemoteGrantPermission, RemoteServerClient, RemoteServerHttpError, RemoteServerHttpErrorCode,
    RemoteSessionConnectionStatus, RemoteSessionContinuity, RemoteSessionCoordinator,
    RemoteSessionUpdate,
};
use vanora::protocol::{
    MAX_SESSION_HISTORY_PAGE_ENTRIES, RpcCommand, RpcInputRecord, RpcOutputRecord,
};
use vanora::runtime::{EntryId, SessionId, SessionMetadata, SessionStore, ThinkingSelection};
use vanora::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-session-history-test-token";
const WAIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn remote_history_search_and_preview_are_scoped_to_the_current_host_workspace() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let attached = directory.path().join("attached");
    std::fs::create_dir(&attached).unwrap();
    let store = SessionStore::project(directory.path());
    let create = |name: &str, cwd: &Path| {
        store
            .create(SessionMetadata::new(json!({
                "provider": "openai", "model": "chat-latest", "name": name, "cwd": cwd
            })))
            .unwrap()
            .id
    };
    let scope = create("Current host tab", &attached);
    let matching = create("Visible result", &attached);
    let root = append_message(&store, matching, "earlier turn");
    let entry = append_message(&store, matching, "visible needle [x]");
    let outside = create("Different workspace", directory.path());
    let outside_entry = append_message(&store, outside, "outside needle [x]");
    let archived = create("Archived result", &attached);
    let archived_entry = append_message(&store, archived, "archived needle [x]");
    let deleted = create("Deleted result", &attached);
    let deleted_entry = append_message(&store, deleted, "deleted needle [x]");
    store.delete_session(deleted).unwrap();

    let server = TestServer::start(directory.path()).await;
    let owner = server.client(OWNER_TOKEN);
    let scope = scope.to_string();
    owner
        .archive_session(&archived.to_string())
        .await
        .expect("archive a matching session");

    let hits = owner
        .search_session_history::<SessionId, EntryId>(&scope, "NEEDLE [X]", Some(1))
        .await
        .expect("search using the attached session's workspace");
    assert_eq!(hits.len(), 1);
    assert_eq!((hits[0].session_id, hits[0].entry_id), (matching, entry));
    let draft = owner
        .create_session()
        .await
        .expect("start a new draft on the host");
    let hits = owner
        .search_session_history::<SessionId, EntryId>(&draft, "needle [x]", None)
        .await
        .expect("search using the live draft's workspace");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, outside);

    store.fork(matching, root).unwrap();
    let new_leaf = append_message(&store, matching, "new branch");
    let context = owner
        .read_session_search_match::<SessionId, EntryId>(
            &scope,
            &matching.to_string(),
            &entry.to_string(),
        )
        .await
        .expect("read the previously matched branch");
    assert_eq!(context.entries[context.selected].text, "visible needle [x]");
    assert_eq!(store.load(matching).unwrap().active_leaf, Some(new_leaf));

    for (target, entry, status, code) in [
        (
            outside,
            outside_entry,
            404,
            RemoteServerHttpErrorCode::SessionEntryNotFound,
        ),
        (
            archived,
            archived_entry,
            409,
            RemoteServerHttpErrorCode::SessionArchived,
        ),
        (
            deleted,
            deleted_entry,
            404,
            RemoteServerHttpErrorCode::SessionNotFound,
        ),
    ] {
        assert_http_error(
            owner
                .read_session_search_match::<SessionId, EntryId>(
                    &scope,
                    &target.to_string(),
                    &entry.to_string(),
                )
                .await
                .unwrap_err(),
            status,
            Some(code),
        );
    }

    for permission in [RemoteGrantPermission::View, RemoteGrantPermission::Full] {
        let grant = owner
            .create_session_grant(&scope, permission)
            .await
            .unwrap();
        let guest = server.client(&grant.bearer_token);
        assert_http_error(
            guest
                .search_session_history::<SessionId, EntryId>(&scope, "needle", None)
                .await
                .unwrap_err(),
            401,
            None,
        );
        assert_http_error(
            guest
                .read_session_search_match::<SessionId, EntryId>(
                    &scope,
                    &matching.to_string(),
                    &entry.to_string(),
                )
                .await
                .unwrap_err(),
            401,
            None,
        );
    }
    server.stop().await;
}

#[tokio::test]
async fn recent_history_follows_the_selected_branch_and_keeps_older_anchors_after_restart() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let store = SessionStore::project(directory.path());
    let session = create_session(&store, "Pagination fixture");
    let session_id = session.to_string();
    let root = append_message(&store, session, "root");
    let shared = append_message(&store, session, "common history");
    let ancestor = append_message(&store, session, "first message on the selected branch");
    let selected = append_message(&store, session, "selected branch");
    let leaf = append_message(&store, session, "selected tip");
    store
        .fork(session, shared)
        .expect("switch to shared ancestor");
    let sibling = append_message(&store, session, "inactive sibling");
    store
        .continue_branch(session, leaf)
        .expect("select older leaf");
    let empty_id = create_session(&store, "Empty session").to_string();

    let server = TestServer::start(directory.path()).await;
    let owner = server.client(OWNER_TOKEN);
    let full = owner
        .create_session_grant(&session_id, RemoteGrantPermission::Full)
        .await
        .expect("create full grant");
    let view = owner
        .create_session_grant(&session_id, RemoteGrantPermission::View)
        .await
        .expect("create view grant");
    let viewer = server.client(&view.bearer_token);
    let participant = server.client(&full.bearer_token);

    let empty = owner
        .session_snapshot_recent(&empty_id, 2)
        .await
        .expect("read an empty active branch");
    assert_eq!(empty.state.message_count, 0);
    assert!(empty.entries.entries.is_empty());
    assert!(empty.entries.leaf_id.is_none());
    assert!(
        empty
            .recent_history
            .expect("recent marker")
            .older_before
            .is_none()
    );

    let page = viewer
        .session_snapshot_recent(&session_id, 2)
        .await
        .expect("read selected branch tail with a view grant");
    assert_eq!(
        page.state.session_name.as_deref(),
        Some("Pagination fixture")
    );
    assert_eq!(page.state.message_count, 5);
    assert_eq!(page.entries.leaf_id, Some(leaf.to_string()));
    assert_page_entries(&page.entries.entries, &[selected, leaf]);
    assert_eq!(page.entries.entries[0]["parent_id"], ancestor.to_string());
    let before = page
        .recent_history
        .as_ref()
        .expect("recent marker")
        .older_before
        .as_deref()
        .expect("cursor before selected branch tail");
    assert_eq!(before, selected.to_string());

    for client in [&viewer, &participant] {
        let matching = client
            .session_snapshot_recent(&session_id, 2)
            .await
            .expect("read history with a matching grant");
        assert_eq!(matching.entries, page.entries);
        let older = client
            .session_history_before(&session_id, before, 1)
            .await
            .expect("fetch the next older page");
        assert_eq!(older.before, before);
        assert_eq!(older.older_before, Some(ancestor.to_string()));
        assert_page_entries(&older.entries, &[ancestor]);
        assert_http_error(
            client
                .session_snapshot_recent(&empty_id, 2)
                .await
                .unwrap_err(),
            403,
            None,
        );
        assert_http_error(
            client
                .session_history_before(&empty_id, before, 2)
                .await
                .unwrap_err(),
            403,
            None,
        );
    }

    let from_root = owner
        .session_history_before(&session_id, &shared.to_string(), 2)
        .await
        .expect("reach the root");
    assert_page_entries(&from_root.entries, &[root]);
    assert!(from_root.older_before.is_none());
    assert!(
        owner
            .session_history_before(&session_id, &root.to_string(), 2)
            .await
            .expect("fetch before the root")
            .entries
            .is_empty()
    );
    assert_http_error(
        viewer
            .session_history_before(&session_id, &EntryId::new().to_string(), 2)
            .await
            .unwrap_err(),
        404,
        Some(RemoteServerHttpErrorCode::SessionEntryNotFound),
    );
    let complete = owner
        .session_snapshot(&session_id)
        .await
        .expect("read full snapshot");
    assert!(complete.recent_history.is_none());
    assert_page_entries(
        &complete.entries.entries,
        &[root, shared, ancestor, selected, leaf, sibling],
    );

    server.stop().await;
    store
        .continue_branch(session, sibling)
        .expect("select sibling branch");
    let new_leaf = append_message(&store, session, "appended after first connection");
    let server = TestServer::start(directory.path()).await;
    let owner = server.client(OWNER_TOKEN);
    let viewer = server.client(&view.bearer_token);
    let after_restart = viewer
        .session_history_before(&session_id, before, 2)
        .await
        .expect("recover old ancestry after restart and branch switch");
    assert_page_entries(&after_restart.entries, &[shared, ancestor]);
    assert_eq!(after_restart.older_before, Some(shared.to_string()));
    let new_page = viewer
        .session_snapshot_recent(&session_id, 1)
        .await
        .expect("read new tail");
    assert_page_entries(&new_page.entries.entries, &[new_leaf]);
    assert_eq!(new_page.state.message_count, 4);

    assert_recovery_and_live_event(viewer.clone(), &owner, &session_id, &new_page).await;
    owner
        .revoke_session_grant(&view.grant.grant_id)
        .await
        .expect("revoke view grant");
    assert_http_error(
        viewer
            .session_snapshot_recent(&session_id, 1)
            .await
            .unwrap_err(),
        401,
        None,
    );
    assert_http_error(
        viewer
            .session_history_before(&session_id, before, 2)
            .await
            .unwrap_err(),
        401,
        None,
    );
    server.stop().await;
}

#[tokio::test]
async fn recent_history_pages_losslessly_by_encoded_entry_size() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let store = SessionStore::project(directory.path());
    let session = create_session(&store, "Byte limit fixture");
    let session_id = session.to_string();
    // JSON escaping makes each of the first two entries about 720 KB on the wire.
    let escaped = "\\\"".repeat(180_000);
    let oversized = "x".repeat(1_100_000);
    let root = append_message(&store, session, &escaped);
    let older = append_message(&store, session, &escaped);
    let large = append_message(&store, session, &oversized);
    let leaf = append_message(&store, session, "small newest message");
    let server = TestServer::start(directory.path()).await;
    let owner = server.client(OWNER_TOKEN);

    let recent = owner
        .session_snapshot_recent(&session_id, 50)
        .await
        .expect("read bounded tail");
    assert_page_entries(&recent.entries.entries, &[leaf]);
    assert_eq!(recent.state.message_count, 4);
    let mut before = recent.recent_history.expect("recent marker").older_before;
    assert_eq!(before, Some(leaf.to_string()));
    for (anchor, entry, payload, more) in [
        (leaf, large, oversized.as_str(), true),
        (large, older, escaped.as_str(), true),
        (older, root, escaped.as_str(), false),
    ] {
        let anchor = anchor.to_string();
        assert_eq!(before.as_deref(), Some(anchor.as_str()));
        let page = owner
            .session_history_before(&session_id, before.as_deref().expect("older cursor"), 50)
            .await
            .expect("read the next byte-limited page");
        assert_page_entries(&page.entries, &[entry]);
        assert!(
            page.entries[0]["data"]["payload"].as_str() == Some(payload),
            "entry payload changed"
        );
        assert_eq!(page.older_before.is_some(), more);
        before = page.older_before;
    }
    server.stop().await;
}

async fn assert_recovery_and_live_event(
    viewer: RemoteServerClient,
    owner: &RemoteServerClient,
    session_id: &str,
    page: &vanora::protocol::SessionSnapshotResponse,
) {
    let mut coordinator =
        RemoteSessionCoordinator::spawn_recent(viewer, session_id, Some(u64::MAX), 1)
            .expect("start recent coordinator with stale cursor");
    timeout(WAIT, async {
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
                    assert_eq!(snapshot.cursor, Some(page.cursor));
                    assert_eq!(snapshot.recent_history, page.recent_history);
                    assert_eq!(snapshot.flat_entries.as_ref(), Some(&page.entries));
                    assert_eq!(snapshot.state.message_count, page.state.message_count);
                    assert_eq!(
                        snapshot.messages.messages,
                        vec![page.entries.entries[0]["data"].clone()]
                    );
                    assert!(snapshot.tree.tree.is_empty());
                    assert_eq!(snapshot.tree.leaf_id, page.entries.leaf_id);
                    recovered = true;
                }
                RemoteSessionUpdate::Record(RpcOutputRecord::SessionEvent(_)) => {
                    assert!(recovered, "event arrived before recent history recovery");
                }
                RemoteSessionUpdate::Connection(RemoteSessionConnectionStatus::Ready {
                    cursor,
                    continuity,
                }) => {
                    assert!(
                        recovered,
                        "stream became ready before recent history recovery"
                    );
                    assert_eq!(cursor, Some(page.cursor));
                    assert_eq!(continuity, RemoteSessionContinuity::Recovered);
                    return;
                }
                RemoteSessionUpdate::SnapshotFailed { error } => panic!("snapshot failed: {error}"),
                _ => {}
            }
        }
        panic!("coordinator closed before recovering recent history");
    })
    .await
    .expect("recover recent history from cursor gap");

    let (mut writer, _reader) = owner
        .connect_session(session_id)
        .await
        .expect("connect owner")
        .into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetSessionName {
            id: Some("rename-from-owner".to_owned()),
            name: "Renamed after recovery".to_owned(),
        }))
        .await
        .expect("request session rename");
    timeout(WAIT, async {
        while let Some(update) = coordinator.next_update().await {
            if let RemoteSessionUpdate::Record(RpcOutputRecord::SessionEvent(event)) = update
                && event.event["type"] == "session_info_changed"
            {
                assert_eq!(event.session_id, session_id);
                assert!(event.cursor > page.cursor);
                assert!(!event.replayed);
                assert_eq!(event.event["name"], "Renamed after recovery");
                return;
            }
        }
        panic!("coordinator closed before receiving the live rename");
    })
    .await
    .expect("receive event after recent history recovery");
    writer.close().await.expect("close owner connection");
    coordinator.close().await.expect("close coordinator");
}

#[tokio::test]
async fn websocket_undo_request_is_idempotent_and_redo_restores_the_original_leaf() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let store = SessionStore::project(directory.path());
    let session = create_session(&store, "Undo fixture");
    let first = append_message(&store, session, "first");
    let last = append_message(&store, session, "second");
    let server = TestServer::start(directory.path()).await;
    let owner = server.client(OWNER_TOKEN);
    let (mut writer, mut reader) = owner
        .connect_session(&session.to_string())
        .await
        .unwrap()
        .into_parts();
    let undo = |id: &str| RpcCommand::Undo {
        id: Some(id.to_owned()),
        options: vanora::protocol::UndoOptions {
            conversation_only: true,
            ..Default::default()
        },
    };
    for id in ["undo-one", "retry-the-same-undo"] {
        writer
            .send_request("undo-operation", undo(id))
            .await
            .unwrap();
        let reply = timeout(WAIT, async {
            loop {
                let record = reader
                    .receive_record()
                    .await
                    .unwrap()
                    .expect("open WebSocket");
                if let RpcOutputRecord::Response(reply) = record
                    && reply.id.as_deref() == Some(id)
                {
                    break reply;
                }
            }
        })
        .await
        .unwrap();
        assert!(reply.success, "{reply:?}");
        assert_eq!(reply.data.unwrap()["prompt"]["text"], "second");
        assert_eq!(store.load(session).unwrap().active_leaf, Some(first));
    }
    writer
        .send_request(
            "redo-operation",
            RpcCommand::Redo {
                id: Some("redo".to_owned()),
                options: Default::default(),
            },
        )
        .await
        .unwrap();
    let reply = timeout(WAIT, async {
        loop {
            let record = reader
                .receive_record()
                .await
                .unwrap()
                .expect("open WebSocket");
            if let RpcOutputRecord::Response(reply) = record
                && reply.id.as_deref() == Some("redo")
            {
                break reply;
            }
        }
    })
    .await
    .unwrap();
    assert!(reply.success, "{reply:?}");
    assert_eq!(reply.data.unwrap()["status"], "applied");
    assert_eq!(store.load(session).unwrap().active_leaf, Some(last));
    writer.close().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn older_history_pages_reload_after_an_append_invalidates_the_parsed_cache() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let store = SessionStore::project(directory.path());
    let session = create_session(&store, "Cache invalidation");
    let session_id = session.to_string();
    append_message(&store, session, "first");
    let second = append_message(&store, session, "second");
    let third = append_message(&store, session, "third");

    let server = TestServer::start(directory.path()).await;
    let owner = server.client(OWNER_TOKEN);

    // Warm the parsed snapshot cache for this session.
    let page = owner
        .session_history_before(&session_id, &third.to_string(), 1)
        .await
        .expect("read a page before the cache is warm");
    assert_page_entries(&page.entries, &[second]);

    // A new entry changes the file stamp, so the next page must parse again.
    let fourth = append_message(&store, session, "fourth");
    let page = owner
        .session_history_before(&session_id, &fourth.to_string(), 1)
        .await
        .expect("read a page after an external append");
    assert_page_entries(&page.entries, &[third]);

    server.stop().await;
}

#[tokio::test]
async fn get_messages_returns_the_recent_history_page_with_an_older_anchor() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let store = SessionStore::project(directory.path());
    let session = create_session(&store, "Bounded messages");
    let session_id = session.to_string();
    let total = MAX_SESSION_HISTORY_PAGE_ENTRIES + 20;
    let page_start = total - MAX_SESSION_HISTORY_PAGE_ENTRIES;
    let ids = (0..total)
        .map(|index| append_message(&store, session, &format!("message {index}")))
        .collect::<Vec<_>>();

    let server = TestServer::start(directory.path()).await;
    let owner = server.client(OWNER_TOKEN);
    let (mut writer, mut reader) = owner
        .connect_session(&session_id)
        .await
        .expect("connect to the session")
        .into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
            id: Some("history".to_owned()),
            limit: Some(MAX_SESSION_HISTORY_PAGE_ENTRIES),
        }))
        .await
        .expect("request get_messages");
    let response = loop {
        match timeout(WAIT, reader.receive_record())
            .await
            .expect("get_messages timeout")
            .expect("read a websocket record")
            .expect("the server closed the websocket")
        {
            RpcOutputRecord::Response(response) if response.id.as_deref() == Some("history") => {
                break response;
            }
            _ => {}
        }
    };
    assert!(response.success, "{response:?}");
    let data = response.data.expect("get_messages data");
    let messages = data["messages"].as_array().expect("message array");
    assert_eq!(messages.len(), MAX_SESSION_HISTORY_PAGE_ENTRIES);
    assert_eq!(
        messages.first().expect("first message")["payload"],
        format!("message {page_start}")
    );
    assert_eq!(
        messages.last().expect("last message")["payload"],
        format!("message {}", total - 1)
    );
    let older_before = data["olderBefore"].as_str().expect("older anchor");
    assert_eq!(older_before, ids[page_start].to_string());

    let older = owner
        .session_history_before(&session_id, older_before, MAX_SESSION_HISTORY_PAGE_ENTRIES)
        .await
        .expect("fetch the page before the anchor");
    assert_eq!(older.older_before, None);
    assert_page_entries(&older.entries, &ids[..page_start]);

    // Absent `limit` keeps the pre-patch full-branch response for older clients.
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetMessages {
            id: Some("full".to_owned()),
            limit: None,
        }))
        .await
        .expect("request the full branch");
    let response = loop {
        match timeout(WAIT, reader.receive_record())
            .await
            .expect("full get_messages timeout")
            .expect("read a websocket record")
            .expect("the server closed the websocket")
        {
            RpcOutputRecord::Response(response) if response.id.as_deref() == Some("full") => {
                break response;
            }
            _ => {}
        }
    };
    assert!(response.success, "{response:?}");
    let data = response.data.expect("full get_messages data");
    assert_eq!(
        data["messages"].as_array().expect("full messages").len(),
        total
    );
    assert!(data.get("olderBefore").is_none());

    server.stop().await;
}

fn create_session(store: &SessionStore, name: &str) -> SessionId {
    store
        .create(SessionMetadata::new(
            json!({"provider": "openai", "model": "chat-latest", "name": name}),
        ))
        .expect("create fixture session")
        .id
}

fn append_message(store: &SessionStore, session: SessionId, payload: &str) -> EntryId {
    store
        .append(
            session,
            "message",
            json!({"type": "user", "payload": payload}),
        )
        .expect("append fixture message")
        .id
}

fn assert_page_entries(entries: &[Value], expected: &[EntryId]) {
    let ids: Vec<_> = entries
        .iter()
        .map(|entry| entry["id"].as_str().expect("entry ID"))
        .collect();
    let expected: Vec<_> = expected.iter().map(ToString::to_string).collect();
    assert_eq!(ids, expected);
}

fn assert_http_error(error: anyhow::Error, status: u16, code: Option<RemoteServerHttpErrorCode>) {
    let http = error
        .downcast_ref::<RemoteServerHttpError>()
        .unwrap_or_else(|| panic!("expected HTTP error, got {error:#}"));
    assert_eq!(http.status(), status);
    assert_eq!(http.code(), code);
}

struct TestServer {
    url: String,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl TestServer {
    async fn start(project: &Path) -> Self {
        let project = project.to_path_buf();
        let (ready, address) = oneshot::channel();
        let (shutdown, stopping) = oneshot::channel();
        // Dropping this runtime releases the listener and grants database between starts.
        let task = tokio::task::spawn_blocking(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build server runtime")
                .block_on(async move {
                    let config = test_config(&project, "chat-latest", ThinkingSelection::Unspecified);
                    let sessions = SessionManager::new(SessionStore::project(&project), config);
                    let durable = DurableManager::open(project.join("durable.sqlite")).expect("open Durable database");
                    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.expect("bind server");
                    let url = format!("http://{}", listener.local_addr().expect("server address"));
                    ready.send(url).expect("report server address");
                    tokio::select! {
                        result = serve(listener, sessions.clone(), durable, OWNER_TOKEN.to_owned(), project.join("grants.sqlite")) => panic!("test server stopped early: {result:?}"),
                        _ = stopping => {},
                    }
                    sessions.shutdown_workers().await.expect("stop session workers");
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
