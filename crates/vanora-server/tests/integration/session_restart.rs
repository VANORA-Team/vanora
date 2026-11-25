use crate::common;

use std::time::Duration;

use common::test_config;
use vanora_core::{SessionId, SessionMetadata, SessionStore, ThinkingLevel, ThinkingSelection};
use vanora_protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord, RpcThinkingLevel};
use vanora_server::{SessionHandle, SessionManager};

async fn get_state(session: &SessionHandle) -> serde_json::Value {
    let response = session
        .request(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some("state".to_owned()),
        }))
        .await
        .expect("get_state request");
    match response {
        Some(RpcOutputRecord::Response(response)) => {
            assert!(response.success, "get_state failed: {:?}", response.error);
            response.data.expect("get_state data")
        }
        other => panic!("unexpected get_state response: {other:?}"),
    }
}

async fn set_thinking(session: &SessionHandle, level: RpcThinkingLevel) {
    let response = session
        .request(RpcInputRecord::Command(RpcCommand::SetThinkingLevel {
            id: Some("thinking".to_owned()),
            level,
        }))
        .await
        .expect("set_thinking_level request");
    match response {
        Some(RpcOutputRecord::Response(response)) => {
            assert!(
                response.success,
                "set_thinking_level failed: {:?}",
                response.error
            );
        }
        other => panic!("unexpected set_thinking_level response: {other:?}"),
    }
}

fn session_path(store: &SessionStore, id: SessionId) -> std::path::PathBuf {
    store.sessions_dir().join(format!("{id}.jsonl"))
}

#[tokio::test]
async fn restart_restores_persisted_branch_state() {
    let directory = tempfile::tempdir().expect("temp directory");
    let store = SessionStore::project(directory.path());
    let manager = SessionManager::new(
        store.clone(),
        test_config(
            directory.path(),
            "chat-latest",
            ThinkingSelection::Unspecified,
        ),
    );
    let id = common::saved_session(&store, directory.path(), "chat-latest");
    let session = manager
        .resume_session(id)
        .await
        .expect("open saved session");
    session
        .set_session_name("restart-probe")
        .await
        .expect("set session name");
    set_thinking(&session, RpcThinkingLevel::Low).await;
    let low_leaf = store
        .load(id)
        .expect("load session")
        .active_leaf
        .expect("low thinking leaf");
    set_thinking(&session, RpcThinkingLevel::High).await;
    manager.shutdown_workers().await.expect("shutdown workers");
    drop(session);
    store.fork(id, low_leaf).expect("restore active leaf");
    drop(manager);

    let path = session_path(&store, id);
    let before = std::fs::read(&path).expect("read session before restart");

    let store = SessionStore::project(directory.path());
    let manager = SessionManager::new(
        store.clone(),
        test_config(
            directory.path(),
            "gpt-4o-mini",
            ThinkingSelection::Level(ThinkingLevel::High),
        ),
    );
    let resumed = manager.resume_session(id).await.expect("resume session");
    let state = get_state(&resumed).await;
    assert_eq!(state["sessionName"], "restart-probe");
    assert_eq!(state["thinkingLevel"], "low");
    assert_eq!(state["model"]["id"], "chat-latest");
    let after = std::fs::read(&path).expect("read session after restart");
    assert_eq!(
        before, after,
        "reopening an idle session must not append entries"
    );
    manager.shutdown_workers().await.expect("shutdown workers");
}

#[tokio::test]
async fn restored_and_forked_sessions_use_their_own_workspace_commands() {
    let root = tempfile::tempdir().expect("temporary directory");
    let startup = root.path().join("startup");
    let workspace = root.path().join("workspace");
    for (directory, name) in [(&startup, "startup-only"), (&workspace, "workspace-only")] {
        let prompts = directory.join(".vanora/prompts");
        std::fs::create_dir_all(&prompts).expect("create workspace prompts");
        std::fs::write(prompts.join(format!("{name}.md")), "Workspace prompt")
            .expect("write workspace prompt");
    }

    let store = SessionStore::project(&startup);
    let mut config = test_config(&startup, "chat-latest", ThinkingSelection::Unspecified);
    config.agent_user_dir = root.path().join("user/agents");
    let trust = vanora_core::workspace_trust::WorkspaceTrustStore::new(root.path().join("user"));
    trust.set(&startup, true).expect("trust startup directory");
    trust.set(&workspace, true).expect("trust scoped workspace");
    let manager = SessionManager::new(store.clone(), config);
    let startup_id = common::saved_session(&store, &startup, "chat-latest");
    let id = common::saved_session(&store, &workspace, "chat-latest");
    let startup_session = manager
        .resume_session(startup_id)
        .await
        .expect("startup session");
    let resumed = manager
        .resume_session(id)
        .await
        .expect("restore workspace session");
    let (forked, _, _) = manager
        .fork_session(id, None, None)
        .await
        .expect("fork workspace session");

    for (session, present, absent) in [
        (&startup_session, "startup-only", "workspace-only"),
        (&resumed, "workspace-only", "startup-only"),
        (&forked, "workspace-only", "startup-only"),
    ] {
        let response = session
            .request(RpcInputRecord::Command(RpcCommand::GetCommands {
                id: None,
            }))
            .await
            .expect("get_commands request");
        let Some(RpcOutputRecord::Response(response)) = response else {
            panic!("expected get_commands response");
        };
        assert!(
            response.success,
            "get_commands failed: {:?}",
            response.error
        );
        let data = response.data.expect("command metadata");
        let commands = data["commands"].as_array().expect("commands");
        assert!(commands.iter().any(|command| command["name"] == present));
        assert!(!commands.iter().any(|command| command["name"] == absent));
    }
    manager.shutdown_workers().await.expect("shutdown workers");
}

#[tokio::test]
async fn fork_before_a_timestamped_user_message_prefills_the_prompt() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = SessionStore::project(directory.path());
    let manager = SessionManager::new(
        store.clone(),
        test_config(
            directory.path(),
            "chat-latest",
            ThinkingSelection::Unspecified,
        ),
    );
    let id = common::saved_session(&store, directory.path(), "chat-latest");
    let selected = store
        .append(
            id,
            "message",
            serde_json::json!({
                "type": "user_at",
                "payload": { "text": "edit this prompt", "timestamp": 123 }
            }),
        )
        .expect("append timestamped prompt");
    let (forked, text, images) = manager
        .fork_session(id, Some(selected.id), None)
        .await
        .expect("fork before the timestamped prompt");

    assert_eq!(text.as_deref(), Some("edit this prompt"));
    assert!(images.is_empty());
    let fork = store.load(forked.session_id()).expect("load fork");
    let history = fork.active_branch().expect("read fork history");
    let messages: Vec<_> = history
        .iter()
        .filter(|entry| entry.kind == "message")
        .map(|entry| &entry.data["payload"])
        .collect();
    assert_eq!(messages, [&serde_json::json!("Saved test history")]);
    manager.shutdown_workers().await.expect("shutdown workers");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_attaches_share_one_worker() {
    let directory = tempfile::tempdir().expect("temp directory");
    let store = SessionStore::project(directory.path());
    let manager = SessionManager::new(
        store.clone(),
        test_config(
            directory.path(),
            "chat-latest",
            ThinkingSelection::Unspecified,
        ),
    );
    let id = common::saved_session(&store, directory.path(), "chat-latest");
    manager.shutdown_workers().await.expect("shutdown workers");
    drop(manager);

    let store = SessionStore::project(directory.path());
    let manager = SessionManager::new(
        store,
        test_config(
            directory.path(),
            "chat-latest",
            ThinkingSelection::Unspecified,
        ),
    );
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let manager = manager.clone();
        tasks.push(tokio::spawn(
            async move { manager.resume_session(id).await },
        ));
    }
    let mut sessions = Vec::new();
    for task in tasks {
        sessions.push(task.await.expect("join attach").expect("attach session"));
    }
    assert!(sessions.iter().all(|session| session.session_id() == id));

    let mut subscription = sessions[0].subscribe();
    sessions[1]
        .set_session_name("shared-worker")
        .await
        .expect("set session name");
    let event = tokio::time::timeout(Duration::from_secs(5), subscription.recv())
        .await
        .expect("session event timeout")
        .expect("session event");
    match event {
        RpcOutputRecord::Event(event) => {
            assert_eq!(event["type"], "session_info_changed");
            assert_eq!(event["name"], "shared-worker");
        }
        other => panic!("unexpected session event: {other:?}"),
    }
    manager.shutdown_workers().await.expect("shutdown workers");
}

#[tokio::test]
async fn failed_restore_leaves_session_retryable() {
    let directory = tempfile::tempdir().expect("temp directory");
    let store = SessionStore::project(directory.path());
    let manager = SessionManager::new(
        store.clone(),
        test_config(
            directory.path(),
            "chat-latest",
            ThinkingSelection::Unspecified,
        ),
    );
    // Older sessions have no recorded working directory, so resume falls
    // back to the manager's (here missing) tool directory.
    let session = store
        .create(SessionMetadata::new(serde_json::json!({
            "name": "retry-probe"
        })))
        .expect("create session");
    let id = session.id;
    let path = session_path(&store, id);
    let before = std::fs::read(&path).expect("read session before failure");
    manager.shutdown_workers().await.expect("shutdown workers");
    drop(session);
    drop(manager);

    let missing_tool_dir = directory.path().join("missing-tool-dir");
    let store = SessionStore::project(directory.path());
    let failing = SessionManager::new(
        store,
        test_config(
            &missing_tool_dir,
            "chat-latest",
            ThinkingSelection::Unspecified,
        ),
    );
    let error = match failing.resume_session(id).await {
        Ok(_) => panic!("restore should fail"),
        Err(error) => error,
    };
    assert!(
        format!("{error:#}").contains("tool directory"),
        "unexpected restore error: {error:#}"
    );
    let after = std::fs::read(&path).expect("read session after failure");
    assert_eq!(
        before, after,
        "a failed restore must not modify the session"
    );
    drop(failing);

    let store = SessionStore::project(directory.path());
    let manager = SessionManager::new(
        store,
        test_config(
            directory.path(),
            "chat-latest",
            ThinkingSelection::Unspecified,
        ),
    );
    let resumed = manager.resume_session(id).await.expect("retry resume");
    let state = get_state(&resumed).await;
    assert_eq!(state["sessionName"], "retry-probe");
    manager.shutdown_workers().await.expect("shutdown workers");
}

#[tokio::test]
async fn unreadable_session_does_not_hide_other_sessions() {
    let directory = tempfile::tempdir().expect("temp directory");
    let store = SessionStore::project(directory.path());
    let manager = SessionManager::new(
        store.clone(),
        test_config(
            directory.path(),
            "chat-latest",
            ThinkingSelection::Unspecified,
        ),
    );
    let valid_id = common::saved_session(&store, directory.path(), "chat-latest");
    manager.shutdown_workers().await.expect("shutdown workers");
    drop(manager);

    let corrupt_id = SessionId::new();
    std::fs::write(
        session_path(&store, corrupt_id),
        b"{not a session record}\n",
    )
    .expect("write corrupt session");

    let store = SessionStore::project(directory.path());
    let manager = SessionManager::new(
        store,
        test_config(
            directory.path(),
            "chat-latest",
            ThinkingSelection::Unspecified,
        ),
    );
    let summaries = manager.session_summaries().expect("list session summaries");
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].session_id, valid_id.to_string());

    let ids = manager.session_ids().expect("list session ids");
    assert!(ids.contains(&valid_id));
    assert!(ids.contains(&corrupt_id));

    let resumed = manager
        .resume_session(valid_id)
        .await
        .expect("resume valid session");
    assert_eq!(resumed.session_id(), valid_id);
    assert!(manager.resume_session(corrupt_id).await.is_err());
    manager.shutdown_workers().await.expect("shutdown workers");
}
