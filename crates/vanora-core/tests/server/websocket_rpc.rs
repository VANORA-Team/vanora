use crate::common;

#[cfg(unix)]
use std::collections::HashMap;
use std::{
    fs::File,
    io::{BufWriter, Write},
    net::Ipv4Addr,
    time::Duration,
};

use axum::{Router, routing::post};
use common::test_config;
use serde_json::json;
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};
use vanora_core::protocol::{
    EVENT_SUBAGENT_RUNS, RpcCommand, RpcInputRecord, RpcOutputRecord, RpcResponse,
    SessionEventEnvelope,
};
use vanora_core::remote::{
    RemoteGrantPermission, RemotePeer, RemoteServerHttpError, RemoteServerHttpErrorCode,
    RemoteSessionConnectionStatus, RemoteSessionContinuity, RemoteSessionCoordinator,
    RemoteSessionReader, RemoteSessionUpdate,
};
use vanora_core::runtime::{
    EntryId, ProviderApi, RunConfig, SessionId, SessionMetadata, SessionStore, ThinkingSelection,
};
use vanora_core::server::{DurableManager, SessionManager, serve};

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
        Self::start_with_config(|directory| {
            test_config(directory, "chat-latest", ThinkingSelection::Unspecified)
        })
        .await
    }

    async fn start_with_config(config: impl FnOnce(&std::path::Path) -> RunConfig) -> Self {
        let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
        let sessions = SessionManager::new(
            SessionStore::project(directory.path()),
            config(directory.path()),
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

    fn peer(&self, token: &str) -> RemotePeer {
        RemotePeer::new(&self.url, token).expect("build remote peer")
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

#[tokio::test]
async fn sandbox_host_status_uses_the_attached_workspace_and_requires_host_credentials() {
    // The Core reads sandbox settings from the user's home folder, so the test runs in a
    // process of its own with an empty one rather than with the settings of whoever runs it.
    const ISOLATED: &str = "VANORA_TEST_SANDBOX_STATUS_ISOLATED";
    if std::env::var_os(ISOLATED).is_none() {
        let home = tempfile::tempdir().unwrap();
        let name = format!(
            "{}::sandbox_host_status_uses_the_attached_workspace_and_requires_host_credentials",
            module_path!()
                .split_once("::")
                .expect("module path names the crate")
                .1
        );
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(ISOLATED, "1")
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env_remove("VANORA_AGENT_DIR")
            .status()
            .unwrap();
        assert!(status.success(), "the isolated run failed: {status}");
        return;
    }
    let server = TestServer::start().await;
    let directory = server.directory.path();
    let workspace = directory.join("separate-sandbox-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let store = SessionStore::project(directory);
    let session_id = common::saved_session(&store, &workspace, "chat-latest").to_string();
    let owner = server.peer(OWNER_TOKEN);
    for permission in [RemoteGrantPermission::View, RemoteGrantPermission::Full] {
        let grant = owner
            .create_session_grant(&session_id, permission)
            .await
            .unwrap();
        let guest = server.peer(&grant.bearer_token);
        let error = guest
            .sandbox_host_status(&session_id)
            .await
            .expect_err("session grants may not inspect the Core host");
        assert_eq!(
            error
                .downcast_ref::<RemoteServerHttpError>()
                .unwrap()
                .status(),
            401
        );
    }

    let report = owner
        .sandbox_host_status(&session_id)
        .await
        .expect("owner can inspect the sandbox for this workspace");
    assert!(
        report.headline.starts_with("Sandbox "),
        "{}",
        report.headline
    );
    assert!(report.markdown.contains("`/permissions`"));
    let workspace_row = report
        .markdown
        .lines()
        .find(|line| line.starts_with("| Workspace |"))
        .unwrap();
    assert!(
        workspace_row.contains("separate-sandbox-workspace"),
        "{workspace_row}"
    );
    server.stop().await;
}

#[tokio::test]
async fn remote_scoped_models_preserve_order_and_scope_default_writes() {
    use vanora_core::protocol::{RpcModelScope, RpcScopedModel, RpcThinkingLevel};

    let server = TestServer::start().await;
    let owner = server.peer(OWNER_TOKEN);
    let session = owner.create_session().await.unwrap();
    let (mut writer, mut reader) = owner.connect_session(&session).await.unwrap().into_parts();
    let catalog = read_remote_scoped_models(&mut writer, &mut reader).await;
    assert!(catalog.models.is_empty());
    let mut choices = catalog
        .available
        .into_iter()
        .map(|model| {
            serde_json::from_value::<vanora_core::remote::RemoteModel>(model)
                .expect("public model info")
        })
        .filter(|model| model.provider == "openai");
    let first = choices.next().expect("first configured model");
    let second = choices
        .find(|model| model.id != first.id)
        .expect("second configured model");
    let scope = vec![
        RpcScopedModel {
            provider: second.provider,
            model_id: second.id,
            thinking_level: Some(RpcThinkingLevel::Low),
        },
        RpcScopedModel {
            provider: first.provider,
            model_id: first.id,
            thinking_level: Some(RpcThinkingLevel::Off),
        },
    ];

    let view = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .unwrap();
    let full = owner
        .create_session_grant(&session, RemoteGrantPermission::Full)
        .await
        .unwrap();
    let (mut viewer, mut view_reader) = server
        .peer(&view.bearer_token)
        .connect_session(&session)
        .await
        .unwrap()
        .into_parts();
    let (mut editor, mut editor_reader) = server
        .peer(&full.bearer_token)
        .connect_session(&session)
        .await
        .unwrap()
        .into_parts();
    let command = |save_default, models| {
        RpcInputRecord::Command(RpcCommand::SetScopedModels {
            id: None,
            models,
            save_default,
        })
    };
    viewer
        .send_record(command(false, scope.clone()))
        .await
        .unwrap();
    assert!(!next_response(&mut view_reader).await.success);
    editor
        .send_record(command(true, scope.clone()))
        .await
        .unwrap();
    assert!(!next_response(&mut editor_reader).await.success);
    editor
        .send_record(command(false, scope.clone()))
        .await
        .unwrap();
    next_success(&mut editor_reader).await;
    loop {
        if let RpcOutputRecord::SessionEvent(event) = next_record(&mut reader).await
            && event.event["type"] == vanora_core::protocol::EVENT_SCOPED_MODELS_CHANGED
        {
            assert_eq!(event.event["models"], json!(scope));
            break;
        }
    }
    let settings = server.directory.path().join(".vanora/settings.json");
    assert!(
        vanora_core::runtime::read_settings_value_at(&settings).unwrap()["enabledModels"].is_null()
    );
    writer.close().await.unwrap();
    let (mut writer, mut reader) = owner.connect_session(&session).await.unwrap().into_parts();
    assert_eq!(
        read_remote_scoped_models(&mut writer, &mut reader)
            .await
            .models,
        scope
    );

    writer
        .send_record(command(true, scope.clone()))
        .await
        .unwrap();
    next_success(&mut reader).await;
    assert_eq!(
        vanora_core::runtime::read_settings_value_at(&settings).unwrap()["enabledModels"],
        json!([
            format!("{}/{}:low", scope[0].provider, scope[0].model_id),
            format!("{}/{}:off", scope[1].provider, scope[1].model_id),
        ]),
    );
    let new_session = owner.create_session().await.unwrap();
    let (mut next_writer, mut next_reader) = owner
        .connect_session(&new_session)
        .await
        .unwrap()
        .into_parts();
    let next: RpcModelScope = read_remote_scoped_models(&mut next_writer, &mut next_reader).await;
    assert_eq!(next.models, scope);

    writer.send_record(command(true, Vec::new())).await.unwrap();
    next_success(&mut reader).await;
    assert!(
        read_remote_scoped_models(&mut writer, &mut reader)
            .await
            .models
            .is_empty()
    );
    assert!(
        vanora_core::runtime::read_settings_value_at(&settings).unwrap()["enabledModels"].is_null()
    );
    server.stop().await;
}

async fn read_remote_scoped_models(
    writer: &mut vanora_core::remote::RemoteSessionWriter,
    reader: &mut RemoteSessionReader,
) -> vanora_core::protocol::RpcModelScope {
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetScopedModels {
            id: None,
        }))
        .await
        .unwrap();
    serde_json::from_value(next_success(reader).await.data.unwrap()).expect("scoped model catalog")
}

#[tokio::test]
async fn remote_image_auto_resize_respects_session_and_host_setting_boundaries() {
    let server = TestServer::start().await;
    let settings_path = server.directory.path().join(".vanora/settings.json");
    std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    std::fs::write(
        &settings_path,
        r#"{"images":{"autoResize":false,"blockImages":true}}"#,
    )
    .unwrap();
    let owner = server.peer(OWNER_TOKEN);
    let session_id = owner.create_session().await.unwrap();
    assert_eq!(
        owner
            .session_snapshot(&session_id)
            .await
            .unwrap()
            .state
            .auto_resize_images,
        Some(false),
    );

    let full = owner
        .create_session_grant(&session_id, RemoteGrantPermission::Full)
        .await
        .unwrap();
    let view = owner
        .create_session_grant(&session_id, RemoteGrantPermission::View)
        .await
        .unwrap();
    let full = server.peer(&full.bearer_token);
    let view = server.peer(&view.bearer_token);
    let (mut owner_writer, mut owner_reader) = owner
        .connect_session(&session_id)
        .await
        .unwrap()
        .into_parts();
    let (mut full_writer, mut full_reader) = full
        .connect_session(&session_id)
        .await
        .unwrap()
        .into_parts();
    let (mut view_writer, mut view_reader) = view
        .connect_session(&session_id)
        .await
        .unwrap()
        .into_parts();
    let request = |save_default| {
        RpcInputRecord::Command(RpcCommand::SetImageAutoResize {
            id: Some("image-auto-resize".to_owned()),
            enabled: true,
            save_default,
        })
    };

    view_writer.send_record(request(false)).await.unwrap();
    assert!(!next_response(&mut view_reader).await.success);
    full_writer.send_record(request(true)).await.unwrap();
    assert!(!next_response(&mut full_reader).await.success);
    full_writer.send_record(request(false)).await.unwrap();
    assert!(next_response(&mut full_reader).await.success);
    loop {
        if let RpcOutputRecord::SessionEvent(event) = next_record(&mut owner_reader).await
            && event.event["type"] == vanora_core::protocol::EVENT_IMAGE_AUTO_RESIZE_CHANGED
        {
            let mut state = vanora_core::protocol::RpcSessionState::default();
            event.state_change().unwrap().unwrap().apply_to(&mut state);
            assert_eq!(state.auto_resize_images, Some(true));
            break;
        }
    }
    assert_eq!(
        owner
            .session_snapshot(&session_id)
            .await
            .unwrap()
            .state
            .auto_resize_images,
        Some(true),
    );
    assert_eq!(
        vanora_core::runtime::image_auto_resize_default_at(&settings_path).unwrap(),
        Some(false)
    );

    owner_writer.send_record(request(true)).await.unwrap();
    assert!(next_response(&mut owner_reader).await.success);
    assert_eq!(
        vanora_core::runtime::read_settings_value_at(&settings_path).unwrap()["images"],
        json!({"autoResize": true, "blockImages": true}),
    );
    view_writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState { id: None }))
        .await
        .unwrap();
    let state = next_success(&mut view_reader).await;
    assert_eq!(state.data.unwrap()["autoResizeImages"], true);
    let next_session = owner.create_session().await.unwrap();
    assert_eq!(
        owner
            .session_snapshot(&next_session)
            .await
            .unwrap()
            .state
            .auto_resize_images,
        Some(true),
    );
    server.stop().await;
}

#[tokio::test]
async fn remote_subagent_snapshots_are_opt_in_and_require_write_access() {
    let server = TestServer::start().await;
    let owner = server.peer(OWNER_TOKEN);
    let directory = server.directory.path();
    let store = SessionStore::project(directory);
    let session_id = common::saved_session(&store, directory, "chat-latest").to_string();
    let other_id = common::saved_session(&store, directory, "chat-latest").to_string();
    let persisted = directory.join(".vanora/subagents");
    std::fs::create_dir_all(&persisted).expect("create task store directory");
    let tasks = [
        ("own-run", Some(&session_id)),
        ("other-run", Some(&other_id)),
        ("unowned-run", None),
    ]
    .map(|(task_id, owner)| {
        json!({
            "taskId": task_id,
            "kind": "single",
            "status": "completed",
            "tasks": [],
            "parentSessionId": owner,
            "startedAtMs": 1,
            "endedAtMs": 2,
        })
    });
    std::fs::write(
        persisted.join("tasks.json"),
        serde_json::to_vec(&json!({"version": 1, "tasks": tasks})).expect("encode task store"),
    )
    .expect("seed persisted task history");
    let view = owner
        .create_session_grant(&session_id, RemoteGrantPermission::View)
        .await
        .expect("create view grant");
    let full = owner
        .create_session_grant(&session_id, RemoteGrantPermission::Full)
        .await
        .expect("create full grant");
    let (mut writer, mut reader) = owner
        .connect_session(&session_id)
        .await
        .expect("connect without opting in")
        .into_parts();
    let RpcOutputRecord::SessionEvent(ready) = next_record(&mut reader).await else {
        panic!("legacy connections should only receive the session event stream");
    };
    writer.close().await.expect("close owner socket");

    let (mut writer, mut reader) = server
        .peer(&view.bearer_token)
        .connect_session_with_subagents(&session_id, Some(ready.cursor))
        .await
        .expect("connect viewer")
        .into_parts();
    assert!(matches!(
        next_record(&mut reader).await,
        RpcOutputRecord::SessionEvent(_)
    ));
    writer.close().await.expect("close view socket");

    let full = server.peer(&full.bearer_token);
    for after in [None, Some(ready.cursor)] {
        let (mut writer, mut reader) = full
            .connect_session_with_subagents(&session_id, after)
            .await
            .expect("attach full grant to live subagent snapshots")
            .into_parts();
        let RpcOutputRecord::Event(snapshot) = next_record(&mut reader).await else {
            panic!("expected an initial subagent snapshot");
        };
        assert_eq!(snapshot["type"], EVENT_SUBAGENT_RUNS);
        assert_eq!(snapshot["sessionId"], session_id);
        let runs = snapshot["runs"].as_array().expect("subagent run list");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["taskId"], "own-run");
        writer.close().await.expect("close full grant socket");
    }
    server.stop().await;
}

#[tokio::test]
async fn workspace_reload_reads_the_session_workspace_and_notifies_viewers() {
    use vanora_core::protocol::{
        EVENT_WORKSPACE_RESOURCES_RELOADED, ReloadWorkspaceResourcesResult,
    };

    let server = TestServer::start_with_config(|dir| {
        let mut config = test_config(dir, "chat-latest", ThinkingSelection::Unspecified);
        config.no_context_files = false;
        config
    })
    .await;
    let workspace = server.directory.path().join("other-workspace");
    let prompts = workspace.join(".vanora/prompts");
    std::fs::create_dir_all(&prompts).expect("workspace prompts directory");
    std::fs::write(prompts.join("old.md"), "Original workspace prompt").expect("initial template");
    std::fs::write(workspace.join("AGENTS.md"), "Original instructions").expect("initial context");
    let store = SessionStore::project(server.directory.path());
    let session_id = common::saved_session(&store, &workspace, "chat-latest").to_string();
    let peer = server.peer(OWNER_TOKEN);
    let reviewed = peer
        .host_workspace(Some(workspace.to_str().expect("workspace path")))
        .await
        .expect("review workspace");
    peer.set_host_workspace_trust(&reviewed.path, true)
        .await
        .expect("trust workspace before attaching");
    let grant = peer
        .create_session_grant(&session_id, RemoteGrantPermission::View)
        .await
        .expect("create viewer grant");
    let (mut owner_writer, mut owner_reader) = peer
        .connect_session(&session_id)
        .await
        .expect("connect owner")
        .into_parts();
    let (mut viewer_writer, mut viewer_reader) = server
        .peer(&grant.bearer_token)
        .connect_session(&session_id)
        .await
        .expect("connect viewer")
        .into_parts();

    owner_writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetCommands {
            id: None,
        }))
        .await
        .expect("request original catalog");
    assert_eq!(
        next_success(&mut owner_reader).await.data.unwrap()["commands"][0]["name"],
        "old"
    );

    std::fs::remove_file(prompts.join("old.md")).expect("remove old template");
    std::fs::write(prompts.join("fresh.md"), "Fresh workspace prompt").expect("new template");
    std::fs::write(workspace.join("AGENTS.md"), "Updated instructions").expect("updated context");
    let skill = workspace.join(".vanora/skills/fresh-skill");
    std::fs::create_dir_all(&skill).expect("skill directory");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: fresh-skill\ndescription: Fresh skill\n---\nUse this skill.\n",
    )
    .expect("write skill");

    let request = RpcInputRecord::Command(RpcCommand::ReloadWorkspaceResources {
        id: Some("reload".to_owned()),
    });
    viewer_writer
        .send_record(request.clone())
        .await
        .expect("attempt viewer reload");
    assert!(!next_response(&mut viewer_reader).await.success);

    owner_writer
        .send_record(request)
        .await
        .expect("request host reload");
    let response = next_success(&mut owner_reader).await;
    assert_eq!(response.id.as_deref(), Some("reload"));
    let result: ReloadWorkspaceResourcesResult =
        serde_json::from_value(response.data.expect("reload result"))
            .expect("decode reload result");
    assert!(result.context_changed);
    let commands = result.command_catalog["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 2);
    assert!(
        commands
            .iter()
            .any(|item| item["name"] == "fresh" && item["sourceInfo"]["path"] == "fresh.md")
    );
    assert!(
        commands
            .iter()
            .any(|item| item["name"] == "skill:fresh-skill")
    );

    loop {
        if let RpcOutputRecord::SessionEvent(event) = next_record(&mut viewer_reader).await
            && event.event["type"] == EVENT_WORKSPACE_RESOURCES_RELOADED
        {
            assert_eq!(event.session_id, session_id);
            break;
        }
    }
    viewer_writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetCommands {
            id: None,
        }))
        .await
        .expect("request refreshed catalog");
    assert_eq!(
        next_success(&mut viewer_reader).await.data.unwrap(),
        result.command_catalog
    );
    owner_writer.close().await.expect("close owner connection");
    viewer_writer
        .close()
        .await
        .expect("close viewer connection");
    server.stop().await;
}

#[tokio::test]
async fn writable_tree_updates_the_session_and_notifies_viewers() {
    use vanora_core::protocol::{EntryLabelResult, NavigateTreeOptions, NavigateTreeReply};

    let server = TestServer::start().await;
    let store = SessionStore::project(server.directory.path());
    let session = common::saved_session(&store, server.directory.path(), "chat-latest");
    let root = store
        .load(session)
        .expect("source")
        .active_leaf
        .expect("root");
    let target = store
        .append(session, "message", json!({
            "type": "user_at", "payload": { "text": "Return this to the editor", "timestamp": 123 },
        }))
        .expect("append target");
    let session_id = session.to_string();
    let owner = server.peer(OWNER_TOKEN);
    let view_grant = owner
        .create_session_grant(&session_id, RemoteGrantPermission::View)
        .await
        .expect("create view grant");
    let full_grant = owner
        .create_session_grant(&session_id, RemoteGrantPermission::Full)
        .await
        .expect("create full grant");
    let (mut view_writer, mut view_reader) = server
        .peer(&view_grant.bearer_token)
        .connect_session(&session_id)
        .await
        .expect("connect viewer")
        .into_parts();
    let (mut full_writer, mut full_reader) = server
        .peer(&full_grant.bearer_token)
        .connect_session(&session_id)
        .await
        .expect("connect participant")
        .into_parts();

    let label = RpcInputRecord::Command(RpcCommand::SetEntryLabel {
        id: Some("save-label".to_owned()),
        entry_id: root.to_string(),
        label: Some("checkpoint".to_owned()),
    });
    view_writer
        .send_record(label.clone())
        .await
        .expect("send viewer label change");
    assert!(!next_response(&mut view_reader).await.success);
    full_writer
        .send_record(label)
        .await
        .expect("edit label from the remote peer");
    let receipt: EntryLabelResult = serde_json::from_value(
        next_success(&mut full_reader)
            .await
            .data
            .expect("label receipt"),
    )
    .expect("valid label receipt");
    assert_eq!(receipt.entry_id, root.to_string());
    assert_eq!(receipt.label.as_deref(), Some("checkpoint"));
    assert!(receipt.label_timestamp.is_some());

    loop {
        if let RpcOutputRecord::SessionEvent(event) = next_record(&mut view_reader).await
            && event.event["type"] == vanora_core::protocol::EVENT_SESSION_ENTRY_LABEL_CHANGED
        {
            assert_eq!(event.event["entryLabel"]["label"], "checkpoint");
            break;
        }
    }

    let navigate = RpcInputRecord::Command(RpcCommand::NavigateTree {
        id: Some("move-leaf".to_owned()),
        entry_id: target.id.to_string(),
        options: NavigateTreeOptions::default(),
    });
    view_writer
        .send_record(navigate.clone())
        .await
        .expect("send viewer navigation");
    assert!(!next_response(&mut view_reader).await.success);
    full_writer
        .send_record(navigate)
        .await
        .expect("navigate as participant");
    let receipt: NavigateTreeReply = serde_json::from_value(
        next_success(&mut full_reader)
            .await
            .data
            .expect("tree receipt"),
    )
    .expect("valid tree receipt");
    assert!(receipt.changed);
    assert_eq!(
        receipt.editor_text.as_deref(),
        Some("Return this to the editor")
    );

    loop {
        if let RpcOutputRecord::SessionEvent(event) = next_record(&mut view_reader).await
            && event.event["type"] == vanora_core::protocol::EVENT_SESSION_HISTORY_CHANGED
        {
            assert_eq!(event.session_id, session_id);
            break;
        }
    }
    assert_eq!(
        store.load(session).expect("updated session").active_leaf,
        Some(root)
    );
    view_writer.close().await.expect("close viewer");
    full_writer.close().await.expect("close participant");
    server.stop().await;
}

#[tokio::test]
async fn remote_team_reads_the_host_registry_and_keeps_grants_session_scoped() {
    let server = TestServer::start().await;
    let store = SessionStore::project(server.directory.path());
    let owner = server.peer(OWNER_TOKEN);
    let first = common::saved_session(&store, server.directory.path(), "chat-latest").to_string();
    let second = common::saved_session(&store, server.directory.path(), "chat-latest").to_string();
    let team_reply = |data: Option<serde_json::Value>| -> vanora_core::runtime::TeamSnapshot {
        serde_json::from_value(data.expect("the team")).expect("a team snapshot")
    };
    // A session in no team sees no team, and reading it joins nothing.
    let (mut first_writer, mut first_reader) =
        owner.connect_session(&first).await.unwrap().into_parts();
    first_writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetTeam { id: None }))
        .await
        .unwrap();
    let solo = team_reply(next_success(&mut first_reader).await.data);
    assert!(solo.team.is_none() && solo.sessions.is_empty());

    // Both join the workspace's team; each lists the other, never itself.
    first_writer
        .send_record(RpcInputRecord::Command(RpcCommand::JoinTeam {
            id: None,
            team: None,
        }))
        .await
        .unwrap();
    let joined = team_reply(next_success(&mut first_reader).await.data);
    assert!(joined.team.is_some());
    assert_eq!(joined.member.as_deref(), Some(first.as_str()));
    let (mut writer, mut reader) = owner.connect_session(&second).await.unwrap().into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::JoinTeam {
            id: None,
            team: None,
        }))
        .await
        .unwrap();
    let team = team_reply(next_success(&mut reader).await.data);
    assert_eq!(team.team, joined.team, "the same workspace's team");
    assert!(team.sessions.iter().any(|session| session.id == first));
    assert!(team.sessions.iter().all(|session| session.id != second));

    // One member reads what another did, from the conversation it saved.
    let read_first = |known| {
        RpcInputRecord::Command(RpcCommand::GetTeamSession {
            id: None,
            session: first.clone(),
            known,
        })
    };
    writer.send_record(read_first(None)).await.unwrap();
    let history: vanora_core::runtime::TeamSessionHistory =
        serde_json::from_value(next_success(&mut reader).await.data.unwrap()).unwrap();
    assert_eq!(history.session_id, first);
    assert!(!history.unchanged);
    writer
        .send_record(read_first(Some(history.revision)))
        .await
        .unwrap();
    let again: vanora_core::runtime::TeamSessionHistory =
        serde_json::from_value(next_success(&mut reader).await.data.unwrap()).unwrap();
    assert!(again.unchanged && again.entries.is_empty());

    // Leaving takes the session out of the team the other one reads.
    first_writer
        .send_record(RpcInputRecord::Command(RpcCommand::LeaveTeam { id: None }))
        .await
        .unwrap();
    assert!(
        team_reply(next_success(&mut first_reader).await.data)
            .team
            .is_none()
    );
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetTeam { id: None }))
        .await
        .unwrap();
    let left = team_reply(next_success(&mut reader).await.data);
    assert!(left.sessions.iter().all(|session| session.id != first));
    writer.close().await.unwrap();
    first_writer.close().await.unwrap();

    let grant = owner
        .create_session_grant(&second, RemoteGrantPermission::Full)
        .await
        .unwrap();
    let peer = server.peer(&grant.bearer_token);
    let (mut writer, mut reader) = peer.connect_session(&second).await.unwrap().into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetTeam { id: None }))
        .await
        .unwrap();
    assert!(!next_response(&mut reader).await.success);
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::JoinTeam {
            id: None,
            team: None,
        }))
        .await
        .unwrap();
    assert!(
        !next_response(&mut reader).await.success,
        "a grant cannot put the host's session in a team"
    );
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetTeamSession {
            id: None,
            session: first.clone(),
            known: None,
        }))
        .await
        .unwrap();
    assert!(!next_response(&mut reader).await.success);
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetWorkflows {
            id: None,
        }))
        .await
        .unwrap();
    assert_eq!(next_success(&mut reader).await.data, Some(json!([])));
    writer.close().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn remote_session_picker_mutations_work_without_reopening_closed_sessions() {
    let server = TestServer::start().await;
    let store = SessionStore::project(server.directory.path());
    let owner = server.peer(OWNER_TOKEN);
    let session = common::saved_session(&store, server.directory.path(), "chat-latest");
    let id = session.to_string();

    owner
        .rename_saved_session(&id, "Before reopening")
        .await
        .expect("rename closed session");
    assert_eq!(
        store
            .session_summary(session)
            .unwrap()
            .display_name
            .as_deref(),
        Some("Before reopening")
    );
    let grant = owner
        .create_session_grant(&id, RemoteGrantPermission::Full)
        .await
        .unwrap();
    let participant = server.peer(&grant.bearer_token);
    for result in [
        participant.rename_saved_session(&id, "Forbidden").await,
        participant.delete_saved_session(&id).await,
    ] {
        let error = result.expect_err("session-scoped grant lacks host authority");
        assert_eq!(
            error
                .downcast_ref::<RemoteServerHttpError>()
                .unwrap()
                .status(),
            401
        );
    }

    let attached = server
        .sessions
        .resume_session(session)
        .await
        .expect("attach peer");
    owner
        .rename_saved_session(&id, "While open")
        .await
        .expect("rename the live worker");
    assert_eq!(
        attached
            .snapshot()
            .await
            .unwrap()
            .state
            .session_name
            .as_deref(),
        Some("While open")
    );
    let error = owner
        .delete_saved_session(&id)
        .await
        .expect_err("open session cannot be deleted");
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .unwrap()
            .code(),
        Some(RemoteServerHttpErrorCode::SessionInUse)
    );

    drop(attached);
    owner
        .delete_saved_session(&id)
        .await
        .expect("delete immediately after the peer detaches");
    assert!(store.load(session).is_err());
    assert!(!owner.list_sessions().await.unwrap().contains(&id));
    server.stop().await;
}

#[tokio::test]
async fn silent_websocket_closes_and_session_events_remain_replayable() {
    let server = TestServer::start().await;
    let peer = server.peer(OWNER_TOKEN);
    let session_id = peer.create_session().await.expect("create session");
    let (_idle_writer, mut idle_reader) = peer
        .connect_session(&session_id)
        .await
        .expect("connect idle peer")
        .into_parts();
    let RpcOutputRecord::SessionEvent(ready) = next_record(&mut idle_reader).await else {
        panic!("expected the stream ready event");
    };
    assert_eq!(ready.event["type"], "server_event_stream_ready");

    // Leave both halves attached without polling reads, so the peer sends no Pong.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    let closed = timeout(RESPONSE_TIMEOUT, idle_reader.receive_record())
        .await
        .expect("silent connection must close");
    assert!(!matches!(closed, Ok(Some(_))), "idle socket stayed open");

    let (mut writer, mut reader) = peer
        .connect_session(&session_id)
        .await
        .expect("attach another peer to the same session")
        .into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetSessionName {
            id: Some("rename".to_owned()),
            name: "after-idle-timeout".to_owned(),
        }))
        .await
        .expect("rename after the idle socket closed");
    let live = next_name_event(&mut reader, "after-idle-timeout").await;
    assert_eq!(live.cursor, ready.cursor + 1);

    let (mut resumed_writer, mut resumed_reader) = peer
        .connect_session_after(&session_id, Some(ready.cursor))
        .await
        .expect("resume from the idle socket's cursor")
        .into_parts();
    let replay = next_name_event(&mut resumed_reader, "after-idle-timeout").await;
    assert!(replay.replayed);
    assert_eq!(replay.cursor, live.cursor);

    resumed_writer.close().await.expect("close resumed peer");
    writer.close().await.expect("close second peer");
    server.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn websocket_can_read_and_abort_while_bash_and_its_duplicate_are_pending() {
    let server = TestServer::start().await;
    let peer = server.peer(OWNER_TOKEN);
    let session_id = peer.create_session().await.expect("create session");
    let (mut writer, mut reader) = peer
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

    let before = timeout(RESPONSE_TIMEOUT, peer.session_snapshot(&session_id))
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
        .send_record(RpcInputRecord::Command(RpcCommand::GetWorkflows {
            id: Some("workflows".to_owned()),
        }))
        .await
        .expect("request workflows while Bash is running");
    let workflows = next_success(&mut reader).await;
    assert_eq!(workflows.id.as_deref(), Some("workflows"));
    assert_eq!(workflows.data, Some(json!([])));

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
            limit: None,
        }))
        .await
        .expect("request transcript");
    let history = next_success(&mut reader)
        .await
        .data
        .expect("transcript data");
    assert_eq!(history["messages"].as_array().expect("messages").len(), 1);

    let after = peer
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
async fn a_missing_or_unreadable_granted_session_is_omitted_from_listings() {
    let server = TestServer::start().await;
    let owner = server.peer(OWNER_TOKEN);
    let store = SessionStore::project(server.directory.path());
    let id = common::saved_session(&store, server.directory.path(), "chat-latest");
    let session = id.to_string();
    let grant = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .expect("issue view grant");
    let viewer = server.peer(&grant.bearer_token);
    assert_eq!(
        viewer.list_sessions().await.unwrap(),
        std::slice::from_ref(&session)
    );

    std::fs::write(store.session_path(id), b"invalid session\n").unwrap();
    assert!(viewer.list_sessions().await.unwrap().is_empty());
    store.delete_session(id).unwrap();
    assert!(viewer.list_sessions().await.unwrap().is_empty());
    server.stop().await;
}

#[tokio::test]
async fn provider_auth_rejects_session_grants_and_cancels_unanswered_prompts() {
    use vanora_core::protocol::provider_auth::{LoginAuthType, LoginPrompt, ProviderAuthEvent};

    let server = TestServer::start().await;
    let owner = server.peer(OWNER_TOKEN);
    let session = owner.create_session().await.expect("create session");
    for permission in [RemoteGrantPermission::View, RemoteGrantPermission::Full] {
        let grant = owner
            .create_session_grant(&session, permission)
            .await
            .expect("issue session grant");
        let peer = server.peer(&grant.bearer_token);
        let error = peer
            .provider_login_catalog()
            .await
            .expect_err("session grants cannot manage provider credentials");
        assert_eq!(
            error
                .downcast_ref::<RemoteServerHttpError>()
                .expect("HTTP error")
                .status(),
            401
        );
    }

    let mut pending = owner
        .login_provider("openai", LoginAuthType::ApiKey)
        .await
        .expect("start API key flow");
    let event = timeout(RESPONSE_TIMEOUT, pending.receive_event())
        .await
        .expect("prompt timeout")
        .expect("prompt event");
    assert!(matches!(
        event,
        ProviderAuthEvent::Prompt {
            prompt: LoginPrompt::Secret { .. },
            ..
        }
    ));
    drop(pending);

    // A disconnected peer never gets to store a credential, and it releases
    // the host's login slot for another peer.
    let (mut login, prompt) = timeout(RESPONSE_TIMEOUT, async {
        loop {
            let mut login = owner
                .login_provider("openai-codex", LoginAuthType::OAuth)
                .await
                .expect("start OAuth flow");
            match login.receive_event().await.expect("OAuth event") {
                ProviderAuthEvent::Prompt {
                    id,
                    prompt: LoginPrompt::Select { .. },
                } => break (login, id),
                ProviderAuthEvent::Failed { error } => {
                    assert!(error.contains("operation is running"));
                    tokio::task::yield_now().await;
                }
                event => panic!("unexpected auth response: {event:?}"),
            }
        }
    })
    .await
    .expect("cancelled connection released login slot");

    let input = "dummy-private-value";
    login
        .answer(prompt + 1, input.to_owned())
        .await
        .expect("send stale answer");
    login
        .answer(prompt, input.to_owned())
        .await
        .expect("send invalid choice");
    let event = timeout(RESPONSE_TIMEOUT, login.receive_event())
        .await
        .expect("failure timeout")
        .expect("failure event");
    let ProviderAuthEvent::Failed { error } = event else {
        panic!("an invalid method must fail");
    };
    assert_eq!(
        error,
        "Provider sign-in failed on the Core host. Try again or run /login on the host."
    );
    assert!(!error.contains(input));

    // A peer that goes silent without closing its connection, like a laptop
    // that falls asleep, releases the login slot too. Nothing reads `silent`,
    // so it answers no ping.
    let start = async || {
        let mut login = owner
            .login_provider("openai", LoginAuthType::ApiKey)
            .await
            .expect("start API key flow");
        let event = timeout(RESPONSE_TIMEOUT, login.receive_event())
            .await
            .expect("prompt timeout")
            .expect("prompt event");
        assert!(
            matches!(event, ProviderAuthEvent::Prompt { .. }),
            "{event:?}"
        );
        login
    };
    let silent = start().await;
    tokio::time::pause();
    tokio::time::sleep(Duration::from_secs(31)).await;
    tokio::time::resume();
    start().await;
    drop(silent);
    server.stop().await;
}

#[tokio::test]
async fn shared_session_grants_enforce_access_and_replay_updates() {
    let server = TestServer::start().await;
    let owner = server.peer(OWNER_TOKEN);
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
    let viewer = server.peer(&view.bearer_token);
    let participant = server.peer(&full.bearer_token);

    assert!(
        viewer
            .list_sessions()
            .await
            .expect("list visible sessions")
            .is_empty(),
        "an explicitly shared draft can be opened by ID without appearing in history",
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

    // The read-only view allowance matches the documented set and the HTTP
    // model catalog access rule; model catalog reads require owner or full.
    for command in [
        RpcCommand::GetAvailableModels {
            id: Some("forbidden-models".to_owned()),
        },
        RpcCommand::GetAvailableThinkingLevels {
            id: Some("forbidden-levels".to_owned()),
        },
    ] {
        let expected_id = command.id().expect("command ID").to_owned();
        view_writer
            .send_record(RpcInputRecord::Command(command))
            .await
            .expect("send viewer model catalog command");
        let denied = next_response(&mut view_reader).await;
        assert_eq!(denied.id.as_deref(), Some(expected_id.as_str()));
        assert!(!denied.success);
        assert!(
            denied
                .error
                .as_deref()
                .is_some_and(|error| error.contains("permission denied")),
            "{denied:?}"
        );
    }

    full_writer
        .send_record(rename("shared-name"))
        .await
        .expect("send participant command");
    next_success(&mut full_reader).await;
    for command in [
        RpcCommand::SetPermissionPreset {
            id: Some("host-preset".to_owned()),
            preset: vanora_core::protocol::PermissionPreset::FullAccess,
        },
        RpcCommand::SetPermissions {
            id: Some("host-permissions".to_owned()),
            preset: None,
            sandbox_mode: Some(vanora_core::protocol::SandboxMode::DangerFullAccess),
            approval_policy: None,
            auto_review: None,
            network_access: Some(true),
        },
    ] {
        let expected_id = command.id().unwrap().to_owned();
        full_writer
            .send_record(RpcInputRecord::Command(command))
            .await
            .expect("send participant permission change");
        let denied = next_response(&mut full_reader).await;
        assert_eq!(denied.id.as_deref(), Some(expected_id.as_str()));
        assert!(!denied.success);
        assert!(
            denied
                .error
                .as_deref()
                .is_some_and(|error| error.contains("permission denied")),
            "{denied:?}"
        );
    }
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

    let peer = server.peer(OWNER_TOKEN);
    let wire = peer
        .session_snapshot(&session_id)
        .await
        .expect("read flat snapshot");
    assert_eq!(wire.entries.entries.len(), 82);
    assert_eq!(wire.entries.leaf_id.as_deref(), Some(leaf_id.as_str()));
    assert_eq!(wire.state.message_count, 81);

    let mut coordinator = RemoteSessionCoordinator::spawn(peer, &session_id, Some(u64::MAX))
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

#[tokio::test]
async fn deep_history_supports_flat_reads_and_replay_after_a_tree_query() {
    const ENTRY_COUNT: usize = 4_000;
    const SESSION_NAME: &str = "Renamed deep session";

    let server = TestServer::start().await;
    let store = SessionStore::project(server.directory.path());
    let session = store
        .create(SessionMetadata::new(json!({
            "provider": "openai", "model": "chat-latest",
        })))
        .expect("create session header");
    let session_id = session.id.to_string();
    // Write the versioned fixture in one pass. Each entry's parent has already
    // been written, matching append order on disk.
    let path = store.sessions_dir().join(format!("{session_id}.jsonl"));
    let mut fixture = BufWriter::new(File::create(path).expect("open session fixture"));
    let mut write_record = |record| {
        serde_json::to_writer(&mut fixture, &record).expect("write record");
        writeln!(fixture).expect("terminate record");
    };
    write_record(json!({
        "type": "header", "version": 1, "id": session.id,
        "created_at_ms": session.created_at_ms, "metadata": session.metadata,
    }));
    let mut entry_ids = Vec::with_capacity(ENTRY_COUNT);
    let mut parent_id = None;
    for index in 0..ENTRY_COUNT {
        let id = EntryId::new();
        write_record(json!({
            "type": "entry", "version": 1,
            "entry": {
                "id": id, "parent_id": parent_id, "created_at_ms": session.created_at_ms,
                "kind": "message", "data": {"type": "user", "payload": format!("message {index}")},
            },
        }));
        entry_ids.push(id.to_string());
        parent_id = Some(id);
    }
    write_record(json!({"type": "active_leaf", "version": 1, "entry_id": parent_id}));
    fixture.flush().expect("finish session fixture");
    drop(fixture);

    let leaf_id = entry_ids.last().expect("fixture leaf");
    let peer = server.peer(OWNER_TOKEN);
    let snapshot = peer
        .session_snapshot(&session_id)
        .await
        .expect("load full HTTP snapshot");
    assert_eq!(snapshot.entries.entries.len(), ENTRY_COUNT);
    assert_eq!(snapshot.entries.leaf_id.as_ref(), Some(leaf_id));
    assert_eq!(snapshot.state.message_count, ENTRY_COUNT);
    for (entry, id) in snapshot.entries.entries.iter().zip(&entry_ids) {
        assert_eq!(entry["id"], id.as_str());
    }

    let (mut writer, mut reader) = peer
        .connect_session(&session_id)
        .await
        .expect("attach to deep session")
        .into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some("state".to_owned()),
        }))
        .await
        .expect("query state");
    let state = next_success(&mut reader).await;
    assert_eq!(state.id.as_deref(), Some("state"));
    let data = state.data.expect("session state");
    assert_eq!(data["sessionId"], session_id);
    assert_eq!(data["messageCount"], ENTRY_COUNT);

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetEntries {
            id: Some("tail".to_owned()),
            since: Some(entry_ids[ENTRY_COUNT - 3].clone()),
        }))
        .await
        .expect("request flat history tail");
    let tail = next_success(&mut reader).await;
    assert_eq!(tail.id.as_deref(), Some("tail"));
    assert_eq!(
        tail.data.expect("flat entry suffix"),
        json!({"entries": &snapshot.entries.entries[ENTRY_COUNT - 2..], "leafId": leaf_id})
    );

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetTree {
            id: Some("tree".to_owned()),
        }))
        .await
        .expect("request deep tree");
    let tree = next_response(&mut reader).await;
    assert_eq!(tree.id.as_deref(), Some("tree"));
    assert!(!tree.success);
    let error = tree
        .error
        .expect("deep tree read must describe its failure");
    assert!(error.contains("get_entries"), "{error}");

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetSessionName {
            id: Some("rename".to_owned()),
            name: SESSION_NAME.to_owned(),
        }))
        .await
        .expect("rename over the same connection");
    let rename = next_success(&mut reader).await;
    assert_eq!(rename.id.as_deref(), Some("rename"));
    writer.close().await.expect("close session socket");

    let (mut writer, mut reader) = peer
        .connect_session_after(&session_id, Some(snapshot.cursor))
        .await
        .expect("reconnect from snapshot cursor")
        .into_parts();
    let replay = next_name_event(&mut reader, SESSION_NAME).await;
    assert_eq!(replay.session_id, session_id);
    assert!(replay.replayed);
    assert!(replay.cursor > snapshot.cursor);

    writer.close().await.expect("close reconnected socket");
    server.stop().await;
}

#[tokio::test]
async fn set_goal_applies_persists_and_broadcasts_the_goal_state() {
    // Hold each provider response until the test has sent the live controls.
    let model_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind model stub");
    let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let model_routes = Router::new().route("/v1/chat/completions", post({
        let started = started.clone();
        let release = release.clone();
        move || {
            let started = started.clone();
            let release = release.clone();
            async move {
                started.notify_one();
                release.notified().await;
                let chunk = json!({"id":"goal","object":"chat.completion.chunk","model":"deepseek-chat",
                    "choices":[{"index":0,"delta":{"content":"Checking."},"finish_reason":"stop"}]});
                ([("content-type", "text/event-stream")], format!("data: {chunk}\n\ndata: [DONE]\n\n"))
            }
        }
    }));
    let model = tokio::spawn(async move { axum::serve(model_listener, model_routes).await });
    let server = TestServer::start_with_config(|directory| {
        let mut config = test_config(directory, "deepseek-chat", ThinkingSelection::Unspecified);
        config.provider = "deepseek".parse().expect("DeepSeek provider");
        config.api = Some(ProviderApi::OpenAiCompletions);
        config.base_url = Some(model_url.clone());
        config.base_url_override = Some(model_url);
        config
    })
    .await;
    let peer = server.peer(OWNER_TOKEN);
    let session_id = peer.create_session().await.expect("create session");
    let (mut writer, mut reader) = peer
        .connect_session(&session_id)
        .await
        .expect("connect session")
        .into_parts();
    let RpcOutputRecord::SessionEvent(_ready) = next_record(&mut reader).await else {
        panic!("expected the stream ready event");
    };

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetGoal {
            id: Some("goal-set".to_owned()),
            input: json!({"action": "set", "objective": "Verify the release artifacts"}),
        }))
        .await
        .expect("set the goal");
    let (response, broadcast) = goal_response_and_event(&mut reader, "goal-set", "active").await;
    assert_eq!(response.command, "set_goal");
    let data = response.data.expect("set_goal data");
    assert_eq!(
        data["goal"]["goal"]["title"],
        "Verify the release artifacts"
    );
    assert!(
        data["message"]
            .as_str()
            .unwrap()
            .contains("Verify the release artifacts")
    );
    assert_eq!(
        broadcast.event["goal"]["goal"]["title"],
        "Verify the release artifacts"
    );

    timeout(RESPONSE_TIMEOUT, started.notified())
        .await
        .expect("goal reached provider");
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetGoal {
            id: Some("goal-pause".to_owned()),
            input: json!({"action": "pause"}),
        }))
        .await
        .expect("pause during the model request");
    let (paused, event) = goal_response_and_event(&mut reader, "goal-pause", "paused").await;
    assert_eq!(paused.data.unwrap()["goal"], event.event["goal"]);

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some("state".to_owned()),
        }))
        .await
        .expect("read state");
    let state = next_success(&mut reader).await;
    let state = state.data.expect("state data");
    assert_eq!(
        state["goal"]["goal"]["title"],
        "Verify the release artifacts"
    );
    assert_eq!(state["goal"]["goal"]["status"], "paused");
    assert_eq!(state["isBusy"], true);

    release.notify_one();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetGoal {
            id: Some("goal-resume".to_owned()),
            input: json!({"action": "resume"}),
        }))
        .await
        .expect("resume paused goal");
    goal_response_and_event(&mut reader, "goal-resume", "active").await;
    timeout(RESPONSE_TIMEOUT, started.notified())
        .await
        .expect("resumed goal reached provider");

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::Abort {
            id: Some("abort-goal".to_owned()),
        }))
        .await
        .expect("abort the automatic goal turn");
    let aborted = next_success(&mut reader).await;
    assert_eq!(aborted.id.as_deref(), Some("abort-goal"));

    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetGoal {
            id: Some("goal-clear".to_owned()),
            input: json!({"action": "clear"}),
        }))
        .await
        .expect("clear the goal");
    let cleared = loop {
        if let RpcOutputRecord::Response(reply) = next_record(&mut reader).await
            && reply.id.as_deref() == Some("goal-clear")
        {
            break reply;
        }
    };
    assert!(cleared.success, "{:?}", cleared.error);
    assert_eq!(
        cleared.data.expect("cleared data")["goal"]["goal"],
        serde_json::Value::Null
    );

    writer.close().await.expect("close peer");
    server.stop().await;
    model.abort();
    let _ = model.await;
}

async fn goal_response_and_event(
    reader: &mut RemoteSessionReader,
    id: &str,
    status: &str,
) -> (RpcResponse, SessionEventEnvelope) {
    let mut response = None;
    let mut event = None;
    while response.is_none() || event.is_none() {
        match next_record(reader).await {
            RpcOutputRecord::Response(reply) if reply.id.as_deref() == Some(id) => {
                assert!(reply.success, "{:?}", reply.error);
                response = Some(reply);
            }
            RpcOutputRecord::SessionEvent(change)
                if change.event["type"] == "goal_todo_state_changed"
                    && change.event["goal"]["goal"]["status"] == status =>
            {
                event = Some(change);
            }
            _ => {}
        }
    }
    (response.unwrap(), event.unwrap())
}

#[tokio::test]
async fn remote_goal_editor_reads_large_text_and_image_paths_from_the_session_host() {
    let server = TestServer::start().await;
    let peer = server.peer(OWNER_TOKEN);
    let session_id = peer.create_session().await.unwrap();
    let (mut writer, mut reader) = peer
        .connect_session(&session_id)
        .await
        .unwrap()
        .into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetPlan {
            id: Some("plan".to_owned()),
            input: json!({"action":"on"}),
        }))
        .await
        .unwrap();
    next_success(&mut reader).await;
    let text = "完成验证\n".repeat(1200);
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetGoal {
            id: Some("goal".to_owned()),
            input: json!({"action":"set","objective":text,
            "images":[{"type":"image","mimeType":"image/gif","data":"R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=="}]}),
        }))
        .await
        .unwrap();
    let saved = next_success(&mut reader).await.data.unwrap();
    let goal = &saved["goal"]["goal"];
    assert!(goal["objective_file"].is_string());
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetGoal {
            id: Some("open-editor".to_owned()),
            input: json!({"action":"read_objective","expected_goal_id":goal["id"]}),
        }))
        .await
        .unwrap();
    let loaded = next_success(&mut reader).await.data.unwrap();
    let body = loaded["objectiveText"].as_str().unwrap();
    assert!(body.starts_with(text.trim_end()));
    assert!(body.contains("Referenced image files:"));
    assert!(body.ends_with("/image-1.gif"));
    writer.close().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn view_grant_request_ids_do_not_starve_shared_idempotency_ledger() {
    let server = TestServer::start().await;
    let owner = server.peer(OWNER_TOKEN);
    let session = owner.create_session().await.expect("create session");
    let view = owner
        .create_session_grant(&session, RemoteGrantPermission::View)
        .await
        .expect("create view grant");
    let viewer = server.peer(&view.bearer_token);
    let (mut view_writer, mut view_reader) = viewer
        .connect_session(&session)
        .await
        .expect("connect view peer")
        .into_parts();

    // Send more than the 1,024-entry shared ledger capacity of read-only RPCs
    // with unique requestIds from the View grant.
    const PROBES: usize = 1_030;
    for batch_start in (0..PROBES).step_by(32) {
        let batch_end = (batch_start + 32).min(PROBES);
        for index in batch_start..batch_end {
            let id = format!("view-probe-{index}");
            view_writer
                .send_request(
                    &format!("view-req-{index}"),
                    RpcCommand::GetState { id: Some(id) },
                )
                .await
                .expect("send view get_state");
        }
        for _ in batch_start..batch_end {
            let reply = next_response(&mut view_reader).await;
            assert!(reply.success, "view read must succeed: {reply:?}");
        }
    }
    view_writer.close().await.expect("close viewer");

    // The owner's mutating RPC with a requestId must still succeed instead of
    // being starved by the View grant's read-only queries.
    let (mut owner_writer, mut owner_reader) = owner
        .connect_session(&session)
        .await
        .expect("connect owner")
        .into_parts();
    owner_writer
        .send_request(
            "owner-rename-after-view-flood",
            RpcCommand::SetSessionName {
                id: Some("owner-rename".to_owned()),
                name: "still-works".to_owned(),
            },
        )
        .await
        .expect("send owner request");
    let owner_reply = next_response(&mut owner_reader).await;
    assert!(
        owner_reply.success,
        "owner mutating request must not be starved by view-only requests: {owner_reply:?}"
    );
    owner_writer.close().await.expect("close owner");
    server.stop().await;
}

#[tokio::test]
async fn http_snapshot_and_get_state_report_permissions_and_initial_model_speed() {
    use vanora_core::runtime::{ModelSpeed, permissions::PermissionPreset};

    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let mut config = test_config(directory.path(), "gpt-5.5", ThinkingSelection::Unspecified);
    config.provider = "openai-codex".parse().expect("openai-codex provider");
    config.api = Some(ProviderApi::OpenAiCodexResponses);
    config.permission_preset = Some(PermissionPreset::ApproveForMe);
    config.request_options.model_speed = Some(ModelSpeed::Fast);
    let sessions = SessionManager::new(SessionStore::project(directory.path()), config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind server");
    let url = format!("http://{}", listener.local_addr().unwrap());
    let durable = DurableManager::open(directory.path().join("durable.sqlite"))
        .expect("open Durable database");
    let server_task = tokio::spawn(serve(
        listener,
        sessions.clone(),
        durable,
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));

    let owner = RemotePeer::new(&url, OWNER_TOKEN).expect("owner peer");
    let session = owner.create_session().await.expect("create session");

    // Immediately after creation (before any live model switch event), HTTP
    // snapshot must report actual permission_preset, permission, and fast speed.
    let snapshot = owner
        .session_snapshot(&session)
        .await
        .expect("read initial HTTP snapshot");
    let (expected_preset, expected_mode) =
        if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
            (
                vanora_core::protocol::PermissionPreset::ApproveForMe,
                vanora_core::protocol::SandboxMode::WorkspaceWrite,
            )
        } else {
            // An explicit approve-for-me request keeps auto-review under the read-only fallback.
            (
                vanora_core::protocol::PermissionPreset::Custom,
                vanora_core::protocol::SandboxMode::ReadOnly,
            )
        };
    assert_eq!(snapshot.state.permission_preset, Some(expected_preset));
    let permission = snapshot
        .state
        .permission
        .expect("initial snapshot must populate permission axes");
    assert_eq!(permission.sandbox_mode, expected_mode);
    assert!(permission.auto_review);
    if expected_mode == vanora_core::protocol::SandboxMode::WorkspaceWrite {
        let capabilities = snapshot
            .state
            .sandbox_capabilities
            .expect("restricted session capabilities");
        assert_eq!(capabilities["effective"]["mode"], "workspace-write");
    }
    assert_eq!(
        snapshot
            .state
            .model
            .as_ref()
            .and_then(|model| model.get("modelSpeed"))
            .and_then(serde_json::Value::as_str),
        Some("fast"),
        "initial HTTP snapshot must report initial modelSpeed: {:?}",
        snapshot.state.model
    );

    // Updating permissions must immediately sync into HTTP snapshots as well.
    let (mut writer, mut reader) = owner
        .connect_session(&session)
        .await
        .expect("connect owner")
        .into_parts();
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::SetPermissionPreset {
            id: Some("set-ro".to_owned()),
            preset: vanora_core::protocol::PermissionPreset::ReadOnly,
        }))
        .await
        .expect("switch to ReadOnly");
    assert!(next_success(&mut reader).await.success);

    let updated = owner
        .session_snapshot(&session)
        .await
        .expect("read updated HTTP snapshot");
    assert_eq!(
        updated.state.permission_preset,
        Some(vanora_core::protocol::PermissionPreset::ReadOnly)
    );
    assert_eq!(
        updated
            .state
            .permission
            .expect("updated permission")
            .sandbox_mode,
        vanora_core::protocol::SandboxMode::ReadOnly
    );
    if expected_mode == vanora_core::protocol::SandboxMode::WorkspaceWrite {
        let capabilities = updated
            .state
            .sandbox_capabilities
            .expect("updated capabilities");
        assert_eq!(capabilities["effective"]["mode"], "read-only");
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::GetState {
                id: Some("state-after-permission-change".to_owned()),
            }))
            .await
            .expect("read live state");
        let state = next_success(&mut reader).await.data.expect("session state");
        assert_eq!(state["sandboxCapabilities"], capabilities);
    }

    writer.close().await.expect("close owner");
    server_task.abort();
    let _ = server_task.await;
    sessions.shutdown_workers().await.expect("stop workers");
}
