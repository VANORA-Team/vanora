use crate::common;

use std::{collections::HashSet, fs, net::Ipv4Addr, path::Path, time::Duration};

use common::test_config;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};
use vanora_core::protocol::{
    GetForkMessagesResult, MAX_SESSION_IMPORT_BYTES, RpcCommand, RpcInputRecord, RpcOutputRecord,
    RpcThinkingLevel,
};
use vanora_core::remote::{
    RemoteForkPosition, RemoteForkedSession, RemoteGrantPermission, RemotePeer,
    RemoteServerHttpError, RemoteServerHttpErrorCode,
};
use vanora_core::runtime::{
    RunConfig, SessionId, SessionMetadata, SessionStore, ThinkingLevel, ThinkingSelection,
};
use vanora_core::server::{DurableManager, SessionManager, serve};

const OWNER_TOKEN: &str = "loopback-only-vanora-session-requests-token";
const CREATE_REQUEST: &str = "create-once";
const FORK_REQUEST: &str = "fork-once";
const MODEL: &str = "chat-latest";
const SELECTED_TEXT: &str = "Explain the selected draft.";
const WAIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn project_plugin_trust_uses_the_attached_workspace_and_rejects_stale_reviews() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let startup = directory.path();
    let workspace = startup.join("workspace");
    let plugin = workspace.join(".vanora/plugins/demo");
    fs::create_dir_all(&plugin).unwrap();
    fs::write(
        plugin.join("plugin.json"),
        r#"{"apiVersion":2,"id":"demo","name":"demo","version":"0.1.0","runtime":{"kind":"wasm","entry":"plugin.wasm"}}"#,
    )
    .unwrap();
    let code = plugin.join("plugin.wasm");
    let spec_v1 = vanora_core::wasm_host::ScriptedPluginSpec {
        activate: vanora_core::wasm_host::ScriptedAction::ok(r#"{"tools":[]}"#),
        ..Default::default()
    };
    let wasm_v1 = vanora_core::wasm_host::build_json_scripted_component(&spec_v1).unwrap();
    fs::write(&code, &wasm_v1).unwrap();
    let mut key = vec![
        0x30, 0x2e, 0x02, 0x01, 0, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
    ];
    key.extend([42; 32]);
    let sign = || {
        vanora_core::runtime::plugins::sign_plugin_package(
            &plugin,
            &[
                (
                    "plugin.json".to_owned(),
                    fs::read(plugin.join("plugin.json")).unwrap(),
                ),
                ("plugin.wasm".to_owned(), fs::read(&code).unwrap()),
            ],
            "test-publisher",
            &key,
        )
        .unwrap()
    };
    let public_key = sign();
    fs::write(
        workspace.join(".vanora/settings.json"),
        r#"{"trustedPlugins":{"demo":"project-supplied"}}"#,
    )
    .unwrap();
    let user_dir = startup.join("user");
    fs::create_dir(&user_dir).unwrap();
    let settings = user_dir.join("settings.json");
    let original = json!({
        "theme": "light",
        "trustedPlugins": {"other": "previously-approved"},
        "trustedPluginSigners": {"test-publisher": public_key}
    })
    .to_string();
    fs::write(&settings, &original).unwrap();
    let mut config = test_config(startup, MODEL, ThinkingSelection::Unspecified);
    config.agent_user_dir = user_dir.join("agents");
    let store = SessionStore::project(startup);
    let id = common::saved_session(&store, &workspace, MODEL).to_string();
    let server = TestServer::start(startup, config).await;
    let owner = server.peer(OWNER_TOKEN);
    let initial = owner.project_plugin_trust(&id).await.unwrap();
    assert_eq!(
        Path::new(&initial.workspace),
        workspace.canonicalize().unwrap()
    );
    assert_eq!(initial.plugins.len(), 1);
    assert_eq!(initial.plugins[0].0, "demo");
    assert!(initial.trusted.is_empty());

    let mut update = vanora_core::protocol::ProjectPluginTrustUpdate {
        workspace: initial.workspace.clone(),
        reviewed: initial.plugins.clone(),
        trusted: true,
    };
    update.reviewed[0].1 = "peer-supplied".to_owned();
    expect_http(
        owner.update_project_plugin_trust(&id, &update).await,
        409,
        Some(RemoteServerHttpErrorCode::ProjectPluginTrustChanged),
    );
    update.reviewed = initial.plugins;
    let modified = fs::metadata(&code).unwrap().modified().unwrap();
    let spec_v2 = vanora_core::wasm_host::ScriptedPluginSpec {
        activate: vanora_core::wasm_host::ScriptedAction::ok(r#"{"seams":[]}"#),
        ..Default::default()
    };
    let wasm_v2 = vanora_core::wasm_host::build_json_scripted_component(&spec_v2).unwrap();
    assert_eq!(wasm_v1.len(), wasm_v2.len());
    assert_ne!(wasm_v1, wasm_v2);
    fs::write(&code, &wasm_v2).unwrap();
    fs::File::options()
        .write(true)
        .open(&code)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    expect_http(
        owner.update_project_plugin_trust(&id, &update).await,
        409,
        Some(RemoteServerHttpErrorCode::ProjectPluginTrustChanged),
    );
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);

    let fresh = owner.project_plugin_trust(&id).await.unwrap();
    update.reviewed = fresh.plugins;
    assert_eq!(
        fresh.signatures["demo"],
        vanora_core::protocol::PluginSignatureStatus::Invalid
    );
    expect_http(
        owner.update_project_plugin_trust(&id, &update).await,
        422,
        None,
    );
    sign();
    let fresh = owner.project_plugin_trust(&id).await.unwrap();
    update.reviewed = fresh.plugins;
    update.workspace = startup.to_string_lossy().into_owned();
    expect_http(
        owner.update_project_plugin_trust(&id, &update).await,
        409,
        Some(RemoteServerHttpErrorCode::ProjectPluginTrustChanged),
    );
    update.workspace = fresh.workspace;
    let grant = owner
        .create_session_grant(&id, RemoteGrantPermission::Full)
        .await
        .unwrap();
    let guest = server.peer(&grant.bearer_token);
    expect_http(guest.project_plugin_trust(&id).await, 401, None);
    expect_http(
        guest.update_project_plugin_trust(&id, &update).await,
        401,
        None,
    );

    assert_eq!(
        owner
            .update_project_plugin_trust(&id, &update)
            .await
            .unwrap(),
        1
    );
    let saved = owner.project_plugin_trust(&id).await.unwrap();
    assert_eq!(saved.trusted.get("demo"), Some(&update.reviewed[0].1));
    update.trusted = false;
    assert_eq!(
        owner
            .update_project_plugin_trust(&id, &update)
            .await
            .unwrap(),
        1
    );
    let saved = vanora_core::runtime::read_settings_value_at(&settings).unwrap();
    assert_eq!(
        saved,
        serde_json::from_str::<serde_json::Value>(&original).unwrap()
    );
    server.stop().await;
}

#[tokio::test]
async fn remote_session_import_preserves_history_and_serializes_the_destination_id() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let host = directory.path().join("host");
    let workspace = host.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("imported context.txt"), "").unwrap();
    let source = SessionStore::project(directory.path().join("peer"));
    let id = common::saved_session(&source, &workspace, MODEL);
    let expected = source.load(id).unwrap();
    let mut jsonl = Vec::new();
    source.export_jsonl(id, &mut jsonl).unwrap();

    let server = TestServer::start(
        &host,
        test_config(&host, MODEL, ThinkingSelection::Unspecified),
    )
    .await;
    let owner = server.peer(OWNER_TOKEN);
    let (first, second) = tokio::join!(
        owner.import_session_jsonl(jsonl.clone()),
        owner.import_session_jsonl(jsonl.clone()),
    );
    let (imported, conflict) = match (first, second) {
        (Ok(imported), conflict @ Err(_)) | (conflict @ Err(_), Ok(imported)) => {
            (imported, conflict)
        }
        other => panic!("expected one import and one conflict, got {other:?}"),
    };
    assert_eq!(imported, id.to_string());
    expect_http(
        conflict,
        409,
        Some(RemoteServerHttpErrorCode::SessionAlreadyExists),
    );
    let store = SessionStore::project(&host);
    assert_eq!(store.load(id).unwrap(), expected);
    let paths = owner
        .complete_workspace_paths(&imported, "imported")
        .await
        .unwrap();
    assert_eq!(paths.len(), 1);
    assert!(paths[0].path.ends_with("imported context.txt"));

    let full = owner
        .create_session_grant(&imported, RemoteGrantPermission::Full)
        .await
        .unwrap();
    let guest = server.peer(&full.bearer_token);
    expect_http(guest.import_session_jsonl(jsonl.clone()).await, 401, None);

    owner.archive_session(&imported).await.unwrap();
    expect_http(
        owner.import_session_jsonl(jsonl.clone()).await,
        409,
        Some(RemoteServerHttpErrorCode::SessionArchived),
    );
    owner.restore_session(&imported).await.unwrap();
    owner.delete_saved_session(&imported).await.unwrap();
    expect_http(
        owner.import_session_jsonl(jsonl).await,
        409,
        Some(RemoteServerHttpErrorCode::SessionRetired),
    );

    let legacy = common::saved_session(&store, &workspace, MODEL);
    let mut legacy_jsonl = Vec::new();
    store.export_jsonl(legacy, &mut legacy_jsonl).unwrap();
    owner
        .create_session_grant(&legacy.to_string(), RemoteGrantPermission::View)
        .await
        .unwrap();
    // Reproduce the file state left by Core versions without normal tombstones.
    store.delete_session(legacy).unwrap();
    expect_http(
        owner.import_session_jsonl(legacy_jsonl).await,
        409,
        Some(RemoteServerHttpErrorCode::SessionRetired),
    );
    assert_persisted_sessions(&store, []);
    server.stop().await;
}

#[tokio::test]
async fn remote_session_import_rejects_invalid_oversized_and_reserved_uploads() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let host = directory.path();
    let server = TestServer::start(
        host,
        test_config(host, MODEL, ThinkingSelection::Unspecified),
    )
    .await;
    let owner = server.peer(OWNER_TOKEN);
    expect_http(
        owner
            .import_session_jsonl(b"not a session file".to_vec())
            .await,
        400,
        Some(RemoteServerHttpErrorCode::SessionImportInvalid),
    );
    let host_address = server.url.strip_prefix("http://").unwrap();
    let stream = TcpStream::connect(host_address).await.unwrap();
    let (mut reader, mut writer) = stream.into_split();
    let length = MAX_SESSION_IMPORT_BYTES + 1;
    let headers = format!(
        "POST /v2/sessions/import HTTP/1.1\r\nHost: {host_address}\r\nAuthorization: Bearer {OWNER_TOKEN}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    );
    let mut response = Vec::new();
    timeout(WAIT, async {
        tokio::join!(
            async {
                writer.write_all(headers.as_bytes()).await.unwrap();
                // The server can close the upload as soon as it hits the limit.
                let _ = writer.write_all(&vec![0; length]).await;
            },
            reader.read_to_end(&mut response),
        )
        .1
        .unwrap();
    })
    .await
    .expect("oversized upload completes");
    assert!(response.starts_with(b"HTTP/1.1 413"));

    let reserved = owner
        .create_session_with_request_id(CREATE_REQUEST)
        .await
        .unwrap();
    let source = SessionStore::project(host.join("peer"));
    let id = reserved.parse().unwrap();
    source
        .create_with_id(id, SessionMetadata::default(), None)
        .unwrap();
    let mut jsonl = Vec::new();
    source.export_jsonl(id, &mut jsonl).unwrap();
    expect_http(
        owner.import_session_jsonl(jsonl).await,
        409,
        Some(RemoteServerHttpErrorCode::SessionAlreadyExists),
    );
    assert_persisted_sessions(&SessionStore::project(host), []);

    // Exports written before the cwd header should resume in the Core's default workspace.
    fs::write(host.join("legacy workspace.txt"), "").unwrap();
    let legacy = source
        .create(SessionMetadata::new(
            json!({"provider": "openai", "model": MODEL}),
        ))
        .unwrap()
        .id;
    source
        .append(
            legacy,
            "message",
            json!({"type": "user", "payload": "Older export"}),
        )
        .unwrap();
    let mut legacy_jsonl = Vec::new();
    source.export_jsonl(legacy, &mut legacy_jsonl).unwrap();
    let imported = owner.import_session_jsonl(legacy_jsonl).await.unwrap();
    assert_eq!(imported, legacy.to_string());
    let paths = owner
        .complete_workspace_paths(&imported, "legacy")
        .await
        .unwrap();
    assert_eq!(paths.len(), 1);
    assert!(paths[0].path.ends_with("legacy workspace.txt"));
    server.stop().await;
}

#[tokio::test]
async fn the_owner_imports_an_export_past_the_upload_limit_from_its_file() {
    // A terminal on the Core's machine imported session files itself, of any
    // size; that Core reads the file the owner names instead of an upload.
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let host = directory.path();
    let server = TestServer::start(
        host,
        test_config(host, MODEL, ThinkingSelection::Unspecified),
    )
    .await;
    let source = SessionStore::project(host.join("elsewhere"));
    let large = source
        .create(SessionMetadata::new(
            json!({"provider": "openai", "model": MODEL, "cwd": host}),
        ))
        .unwrap()
        .id;
    source
        .append(
            large,
            "message",
            json!({"type": "user", "payload": "x".repeat(MAX_SESSION_IMPORT_BYTES)}),
        )
        .unwrap();
    let export = host.join("large-export.jsonl");
    source
        .export_jsonl(large, &mut fs::File::create(&export).unwrap())
        .unwrap();
    assert!(fs::metadata(&export).unwrap().len() > MAX_SESSION_IMPORT_BYTES as u64);

    let owner = server.peer(OWNER_TOKEN);
    let imported = owner.import_session_file(&export).await.unwrap();
    assert_eq!(imported, large.to_string());
    assert_persisted_sessions(&SessionStore::project(host), [large]);
    server.stop().await;
}

#[tokio::test]
async fn path_completion_uses_the_attached_workspace_for_writers_only() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let startup = directory.path();
    let workspace = startup.join("work");
    fs::create_dir(&workspace).expect("create session workspace");
    fs::write(workspace.join("topic notes.txt"), "").expect("write session file");
    fs::write(startup.join("topic unrelated.txt"), "").expect("write startup file");
    let store = SessionStore::project(startup);
    let id = common::saved_session(&store, &workspace, MODEL).to_string();
    let other_id = common::saved_session(&store, startup, MODEL).to_string();

    let server = TestServer::start(
        startup,
        test_config(startup, MODEL, ThinkingSelection::Unspecified),
    )
    .await;
    let owner = server.peer(OWNER_TOKEN);
    let expected = [vanora_core::protocol::WorkspacePathCompletion {
        path: "./topic notes.txt".to_owned(),
        is_directory: false,
    }];
    assert_eq!(
        owner
            .complete_workspace_paths(&id, "./topic n")
            .await
            .unwrap(),
        expected
    );
    assert!(
        owner
            .complete_workspace_paths(&id, "../topic")
            .await
            .unwrap()
            .is_empty()
    );

    let full = owner
        .create_session_grant(&id, RemoteGrantPermission::Full)
        .await
        .unwrap();
    let writer = server.peer(&full.bearer_token);
    assert_eq!(
        writer
            .complete_workspace_paths(&id, "./topic n")
            .await
            .unwrap(),
        expected
    );
    expect_http(
        writer.complete_workspace_paths(&other_id, "").await,
        403,
        None,
    );

    let view = owner
        .create_session_grant(&id, RemoteGrantPermission::View)
        .await
        .unwrap();
    let viewer = server.peer(&view.bearer_token);
    expect_http(viewer.complete_workspace_paths(&id, "").await, 403, None);
    server.stop().await;
}

#[tokio::test]
async fn replays_session_requests_across_connections_and_restart() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let store = SessionStore::project(directory.path());
    let config = test_config(
        directory.path(),
        MODEL,
        ThinkingSelection::Level(ThinkingLevel::Low),
    );
    let source = store
        .create(SessionMetadata::new(json!({
            "provider": "openai", "model": MODEL,
        })))
        .expect("create source")
        .id;
    let prefix = json!({"type": "user", "payload": "Keep this history."});
    let prefix_entry = store
        .append(source, "message", prefix.clone())
        .expect("append history prefix");
    let image = json!({
        "type": "image", "mimeType": "image/png",
        "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO++++8AAAAASUVORK5CYII="
    });
    let selected_entry = store
        .append(
            source,
            "message",
            json!({
                "type": "user_with_images",
                "payload": { "text": SELECTED_TEXT, "images": [image.clone()] }
            }),
        )
        .expect("append prompt to select");
    let source_id = source.to_string();
    let entry_id = selected_entry.id.to_string();

    let server = TestServer::start(directory.path(), config.clone()).await;
    let owner = server.peer(OWNER_TOKEN);
    let grant = owner
        .create_session_grant(&source_id, RemoteGrantPermission::Full)
        .await
        .expect("grant access to source");
    let guest = server.peer(&grant.bearer_token);
    expect_http(
        guest
            .fork_session_with_request_id(&source_id, Some(&entry_id), None, CREATE_REQUEST)
            .await,
        401,
        None,
    );

    let second_owner = server.peer(OWNER_TOKEN);
    let (created, retried_create) = timeout(WAIT, async {
        tokio::join!(
            owner.create_session_with_request_id(CREATE_REQUEST),
            second_owner.create_session_with_request_id(CREATE_REQUEST),
        )
    })
    .await
    .expect("concurrent create requests finish");
    let created = created.expect("create session with stable request ID");
    assert_eq!(retried_create.expect("replay concurrent create"), created);
    expect_conflict(
        owner
            .fork_session_with_request_id(&source_id, Some(&entry_id), None, CREATE_REQUEST)
            .await,
    );

    let (forked, retried_fork) = timeout(WAIT, async {
        tokio::join!(
            owner.fork_session_with_request_id(&source_id, Some(&entry_id), None, FORK_REQUEST),
            second_owner.fork_session_with_request_id(
                &source_id,
                Some(&entry_id),
                Some(RemoteForkPosition::Before),
                FORK_REQUEST,
            ),
        )
    })
    .await
    .expect("concurrent fork requests finish");
    let forked = forked.expect("fork session with stable request ID");
    let retried_fork = retried_fork.expect("replay concurrent fork with equivalent position");
    assert_eq!(forked.source_session_id, source_id);
    assert_eq!(forked.selected_text.as_deref(), Some(SELECTED_TEXT));
    assert_eq!(forked.selected_images, [image]);
    assert_same_fork(&retried_fork, &forked);
    expect_conflict(
        owner
            .fork_session_with_request_id(
                &source_id,
                Some(&entry_id),
                Some(RemoteForkPosition::At),
                FORK_REQUEST,
            )
            .await,
    );

    let fork_id = forked.session_id.parse().expect("forked session ID");
    assert_persisted_sessions(&store, [source, fork_id]);
    let fork = store.load(fork_id).expect("read persisted fork");
    assert_eq!(fork.metadata.0["parentSession"], source_id);
    assert_eq!(
        fork.metadata.0["forkedFromEntry"],
        prefix_entry.id.to_string()
    );
    let messages: Vec<_> = fork
        .entries
        .iter()
        .filter(|entry| entry.kind == "message")
        .map(|entry| &entry.data)
        .collect();
    assert_eq!(messages, [&prefix]);
    for id in [&created, &forked.session_id] {
        let snapshot = owner
            .session_snapshot(id)
            .await
            .expect("read initialized session");
        assert_eq!(snapshot.state.thinking_level, Some(RpcThinkingLevel::Low));
    }

    let fork_path = store.sessions_dir().join(format!("{fork_id}.jsonl"));
    let saved_fork = fs::read(&fork_path).expect("read fork bytes before restart");
    owner
        .archive_session(&source_id)
        .await
        .expect("archive source");
    server.stop().await;

    let server = TestServer::start(directory.path(), config).await;
    let owner = server.peer(OWNER_TOKEN);
    assert_eq!(
        owner
            .create_session_with_request_id(CREATE_REQUEST)
            .await
            .expect("replay create after restart"),
        created
    );
    let replayed_fork = owner
        .fork_session_with_request_id(&source_id, Some(&entry_id), None, FORK_REQUEST)
        .await
        .expect("replay fork after restart with archived source");
    assert_same_fork(&replayed_fork, &forked);
    expect_conflict(owner.create_session_with_request_id(FORK_REQUEST).await);
    expect_http(
        owner
            .fork_session_with_request_id(
                &source_id,
                Some(&entry_id),
                None,
                "new-fork-of-archived-source",
            )
            .await,
        409,
        Some(RemoteServerHttpErrorCode::SessionArchived),
    );
    assert_persisted_sessions(&store, [source, fork_id]);
    assert_eq!(
        fs::read(fork_path).expect("read fork bytes after replay"),
        saved_fork
    );
    server.stop().await;
}

#[tokio::test]
async fn remote_branch_picker_reads_active_choices_and_opens_the_new_session() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let store = SessionStore::project(directory.path());
    let source = store
        .create(SessionMetadata::new(json!({
            "provider": "openai", "model": MODEL, "cwd": directory.path(),
        })))
        .expect("create source")
        .id;
    let root = store
        .append(
            source,
            "message",
            json!({"type": "user", "payload": "First"}),
        )
        .expect("save root prompt");
    store
        .append(
            source,
            "message",
            json!({"type": "user", "payload": "Inactive"}),
        )
        .expect("save inactive prompt");
    store.fork(source, root.id).expect("switch to root");
    let image = json!({
        "type": "image", "mimeType": "image/png",
        "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO++++8AAAAASUVORK5CYII="
    });
    let selected = store
        .append(
            source,
            "message",
            json!({
                "type": "user_with_images", "payload": { "text": SELECTED_TEXT, "images": [image] }
            }),
        )
        .expect("save selected prompt");

    let config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    let server = TestServer::start(directory.path(), config).await;
    let owner = server.peer(OWNER_TOKEN);
    let source_id = source.to_string();
    let connection = owner
        .connect_session(&source_id)
        .await
        .expect("connect to source");
    let (mut writer, mut reader) = connection.into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetForkMessages {
            id: Some("fork-choices".to_owned()),
            active_branch_only: true,
            include_images: Some(false),
        }))
        .await
        .expect("request fork choices");
    let choices: GetForkMessagesResult = timeout(WAIT, async {
        while let Some(record) = reader.receive_record().await.expect("receive RPC record") {
            if let RpcOutputRecord::Response(response) = record
                && response.id.as_deref() == Some("fork-choices")
            {
                assert!(response.success, "{:?}", response.error);
                return serde_json::from_value(response.data.expect("fork choices"))
                    .expect("decode fork choices");
            }
        }
        panic!("connection closed before receiving fork choices");
    })
    .await
    .expect("receive fork choices before timeout");
    assert_eq!(choices.messages.len(), 2);
    assert_eq!(choices.messages[0].entry_id, root.id.to_string());
    assert_eq!(choices.messages[1].entry_id, selected.id.to_string());
    assert!(choices.messages[1].images.is_empty());

    let fork = owner
        .fork_session(&source_id, Some(&selected.id.to_string()), None)
        .await
        .expect("fork before selected prompt");
    assert_eq!(fork.selected_text.as_deref(), Some(SELECTED_TEXT));
    assert_eq!(fork.selected_images, [image]);
    let clone = owner
        .fork_session(&source_id, None, None)
        .await
        .expect("clone active branch");
    assert!(clone.selected_text.is_none());
    for branch in [fork, clone] {
        let attached = owner
            .connect_session(&branch.session_id)
            .await
            .expect("open branch tab");
        assert_eq!(attached.session_id(), branch.session_id);
        assert_ne!(branch.session_id, source_id);
    }

    let root_fork = owner
        .fork_session(&source_id, Some(&root.id.to_string()), None)
        .await
        .expect("fork before the first user message");
    let attached = owner
        .connect_session(&root_fork.session_id)
        .await
        .expect("open empty fork");
    assert_eq!(attached.session_id(), root_fork.session_id);
    drop((writer, reader, attached));
    server.stop().await;
}

#[tokio::test]
async fn a_create_retry_cannot_reopen_a_deleted_saved_session() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let store = SessionStore::project(directory.path());
    let config = test_config(directory.path(), MODEL, ThinkingSelection::Unspecified);
    let server = TestServer::start(directory.path(), config.clone()).await;
    let owner = server.peer(OWNER_TOKEN);
    let created = owner
        .create_session_with_request_id(CREATE_REQUEST)
        .await
        .expect("reserve session");
    let id = created.parse().expect("valid session ID");
    server.stop().await;

    store
        .create_with_id(
            id,
            SessionMetadata::new(json!({"provider": "openai", "model": MODEL})),
            None,
        )
        .expect("save the reserved session");
    let server = TestServer::start(directory.path(), config).await;
    let owner = server.peer(OWNER_TOKEN);
    owner
        .delete_saved_session(&created)
        .await
        .expect("delete the saved session");
    expect_http(
        owner.create_session_with_request_id(CREATE_REQUEST).await,
        404,
        Some(RemoteServerHttpErrorCode::SessionNotFound),
    );
    assert!(!store.session_path(id).exists());
    server.stop().await;
}

#[tokio::test]
async fn retry_finishes_a_reserved_session_after_restart() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let store = SessionStore::project(directory.path());
    let selection = ThinkingSelection::Level(ThinkingLevel::Low);
    let missing_tool_dir = directory.path().join("missing-tool-dir");
    let server = TestServer::start(
        directory.path(),
        test_config(&missing_tool_dir, MODEL, selection),
    )
    .await;
    let owner = server.peer(OWNER_TOKEN);
    expect_http(
        owner.create_session_with_request_id(CREATE_REQUEST).await,
        500,
        None,
    );
    assert_persisted_sessions(&store, []);
    server.stop().await;

    // Check the state between reservation and session-file creation.
    let reserved = {
        let database = Connection::open_with_flags(
            directory.path().join(".vanora/state.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open persisted request store");
        let key: [u8; 32] = Sha256::digest(CREATE_REQUEST.as_bytes()).into();
        database
            .query_row(
                "SELECT session_id FROM session_requests WHERE request_key = ?1",
                params![key.as_slice()],
                |row| row.get::<_, String>(0),
            )
            .expect("read destination reserved by the failed request")
    };

    let server = TestServer::start(
        directory.path(),
        test_config(directory.path(), MODEL, selection),
    )
    .await;
    let owner = server.peer(OWNER_TOKEN);
    let created = owner
        .create_session_with_request_id(CREATE_REQUEST)
        .await
        .expect("finish creating the reserved session");
    assert_eq!(created, reserved);
    assert_persisted_sessions(&store, []);
    let snapshot = owner
        .session_snapshot(&reserved)
        .await
        .expect("read initialized session");
    assert_eq!(snapshot.state.thinking_level, Some(RpcThinkingLevel::Low));
    server.stop().await;
}

#[tokio::test]
async fn unsaved_live_session_can_be_deleted_without_resurrection() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let store = SessionStore::project(directory.path());
    let server = TestServer::start(
        directory.path(),
        test_config(directory.path(), MODEL, ThinkingSelection::Unspecified),
    )
    .await;
    let owner = server.peer(OWNER_TOKEN);
    let created = owner
        .create_session_with_request_id("unsaved-delete-request")
        .await
        .expect("create unsaved lazy session");
    let id: SessionId = created.parse().expect("valid session id");
    assert!(
        !store.session_path(id).exists(),
        "new session should stay unsaved until its first message"
    );

    let grant = owner
        .create_session_grant(&created, RemoteGrantPermission::View)
        .await
        .expect("grant access to unsaved live session");
    let guest = server.peer(&grant.bearer_token);
    assert!(
        guest
            .list_session_summaries()
            .await
            .expect("list granted sessions")
            .is_empty(),
        "unsaved drafts stay out of history listings until persisted"
    );
    guest
        .session_snapshot(&created)
        .await
        .expect("unsaved shared draft can be opened by ID");

    owner
        .delete_saved_session(&created)
        .await
        .expect("delete unsaved live session");
    expect_http(
        owner
            .create_session_with_request_id("unsaved-delete-request")
            .await,
        404,
        Some(RemoteServerHttpErrorCode::SessionNotFound),
    );
    expect_http(
        owner.session_snapshot(&created).await,
        404,
        Some(RemoteServerHttpErrorCode::SessionNotFound),
    );
    server.stop().await;
}

fn assert_same_fork(actual: &RemoteForkedSession, expected: &RemoteForkedSession) {
    assert_eq!(actual.source_session_id, expected.source_session_id);
    assert_eq!(actual.session_id, expected.session_id);
    assert_eq!(actual.selected_text, expected.selected_text);
    assert_eq!(actual.selected_images, expected.selected_images);
}

fn assert_persisted_sessions<const N: usize>(store: &SessionStore, expected: [SessionId; N]) {
    let summaries = store.list_sessions().expect("list persisted sessions");
    let actual = summaries
        .into_iter()
        .map(|summary| summary.id)
        .collect::<HashSet<_>>();
    assert_eq!(actual, HashSet::from(expected));
}

fn expect_conflict<T>(result: anyhow::Result<T>) {
    expect_http(
        result,
        409,
        Some(RemoteServerHttpErrorCode::RequestIdConflict),
    );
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
        // Dropping the dedicated runtime closes the listener and its database handles.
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
                        .expect("open Durable database");
                    ready.send(url).expect("report server address");
                    tokio::select! {
                        result = serve(
                            listener,
                            sessions.clone(),
                            durable,
                            OWNER_TOKEN.to_owned(),
                            directory.join(".vanora/state.sqlite"),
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

    fn peer(&self, token: &str) -> RemotePeer {
        RemotePeer::new(&self.url, token).expect("build remote peer")
    }

    async fn stop(self) {
        self.shutdown.send(()).expect("stop server");
        timeout(WAIT, self.task)
            .await
            .expect("server shutdown timeout")
            .expect("join server runtime");
    }
}
