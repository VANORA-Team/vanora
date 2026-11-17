use std::{path::Path, time::Duration};

use vanora_core::{
    ProviderKind, RunConfig, SessionId, SessionStore, ThinkingLevel, ThinkingSelection,
};
use vanora_protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord, RpcThinkingLevel};
use vanora_server::{SessionHandle, SessionManager};

fn test_config(tool_dir: &Path, model: &str, thinking: ThinkingSelection) -> RunConfig {
    RunConfig {
        provider: "openai".parse::<ProviderKind>().expect("openai provider"),
        api: None,
        model: model.to_owned(),
        api_key: "test-key".to_owned(),
        api_key_override: Some("test-key".to_owned()),
        base_url_override: Some("http://127.0.0.1:1".to_owned()),
        base_url: Some("http://127.0.0.1:1".to_owned()),
        google_cloud_project: None,
        google_cloud_location: None,
        tool_dir: tool_dir.to_path_buf(),
        no_context_files: true,
        system_prompt: None,
        append_system_prompt: Vec::new(),
        agent_user_dir: tool_dir.join(".vanora/agents"),
        agent_project_dir: tool_dir.join(".vanora/agents"),
        request_options: Default::default(),
        thinking_selection: thinking,
        permission_mode: Default::default(),
        tool_execution_mode: Default::default(),
        mcp: Default::default(),
    }
}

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
    let session = manager.create_session().expect("create session");
    let id = session.session_id();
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
    let session = manager.create_session().expect("create session");
    let id = session.session_id();
    manager.shutdown_workers().await.expect("shutdown workers");
    drop(session);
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
    let session = manager.create_session().expect("create session");
    let id = session.session_id();
    session
        .set_session_name("retry-probe")
        .await
        .expect("set session name");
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
