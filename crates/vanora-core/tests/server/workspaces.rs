use std::{fs, net::Ipv4Addr, path::Path, time::Duration};

use serde_json::json;
use tokio::{net::TcpListener, time::timeout};
use vanora_core::protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord};
use vanora_core::remote::{RemoteGrantPermission, RemotePeer, RemoteServerHttpError};
use vanora_core::runtime::{SessionMetadata, SessionStore, ThinkingSelection};
use vanora_core::server::{SessionManager, serve_without_durable};

use crate::common::{saved_session, test_config};

const OWNER: &str = "loopback-only-workspace-integration-token";
const MODEL: &str = "gpt-fixture";

#[test]
fn host_selects_multiple_workspaces_and_restores_the_saved_directory() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let first = files.path().join("workspace one");
    let second = first.join("workspace two");
    fs::create_dir(&first).unwrap();
    let config = test_config(&first, MODEL, ThinkingSelection::Unspecified);
    let store = SessionStore::project(files.path());
    // Shutting down the first runtime also drops HTTP keep-alive connections
    // that still own the previous Core's database locks.
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let (second_saved, second_workspace) = runtime().block_on(async {
        let manager = SessionManager::new(store.clone(), config.clone());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(serve_without_durable(
            listener,
            manager.clone(),
            OWNER.to_owned(),
            files.path().join("grants.sqlite"),
        ));
        let peer = RemotePeer::new(&url, OWNER).unwrap();

        let first_workspace = peer.host_workspace(None).await.unwrap();
        assert_eq!(
            Path::new(&first_workspace.path),
            vanora_core::runtime::workspace_trust::resolve_workspace(&first).unwrap()
        );
        let second_workspace = peer
            .create_host_workspace(second.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(
            second_workspace.parent.as_deref(),
            Some(first_workspace.path.as_str())
        );
        assert!(peer.host_workspace(Some("relative/path")).await.is_err());
        assert!(
            peer.host_workspace(Some(&first_workspace.path))
                .await
                .unwrap()
                .directories
                .iter()
                .any(|directory| directory.path == second_workspace.path)
        );

        let first_saved = saved_session(&store, &first, MODEL);
        let second_saved = saved_session(&store, &second, MODEL);
        for (workspace, saved) in [
            (&first_workspace, first_saved),
            (&second_workspace, second_saved),
        ] {
            let found = peer.list_workspace_sessions(&workspace.path).await.unwrap();
            assert_eq!(
                found
                    .into_iter()
                    .map(|item| item.session_id)
                    .collect::<Vec<_>>(),
                [saved.to_string()]
            );

            let draft = peer
                .create_workspace_session(&workspace.path)
                .await
                .unwrap();
            assert_eq!(
                peer.session_workspace(&draft).await.unwrap().path,
                workspace.path
            );
            assert_eq!(
                peer.session_workspace(&saved.to_string())
                    .await
                    .unwrap()
                    .path,
                workspace.path
            );
        }

        let grant = peer
            .create_session_grant(&second_saved.to_string(), RemoteGrantPermission::Full)
            .await
            .unwrap();
        let guest = RemotePeer::new(&url, grant.bearer_token).unwrap();
        for error in [
            guest.host_workspace(None).await.unwrap_err(),
            guest
                .create_workspace_session(&first_workspace.path)
                .await
                .unwrap_err(),
            guest
                .session_workspace(&second_saved.to_string())
                .await
                .unwrap_err(),
        ] {
            assert_eq!(
                error
                    .downcast_ref::<RemoteServerHttpError>()
                    .unwrap()
                    .status(),
                401
            );
        }

        server.abort();
        let _ = server.await;
        manager.shutdown_workers().await.unwrap();
        (second_saved, second_workspace)
    });

    runtime().block_on(async {
        let reopened = SessionManager::new(store, config);
        let restored = reopened.resume_session(second_saved).await.unwrap();
        assert_eq!(restored.session_id(), second_saved);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(serve_without_durable(
            listener,
            reopened.clone(),
            OWNER.to_owned(),
            files.path().join("grants.sqlite"),
        ));
        let peer = RemotePeer::new(&url, OWNER).unwrap();
        assert_eq!(
            peer.session_workspace(&second_saved.to_string())
                .await
                .unwrap()
                .path,
            second_workspace.path
        );
        server.abort();
        let _ = server.await;
        reopened.shutdown_workers().await.unwrap();
    });
}

#[tokio::test]
async fn remote_workspace_trust_controls_project_templates_per_directory() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let startup = files.path().join("startup");
    let work = files.path().join("projects/work");
    fs::create_dir(&startup).unwrap();
    let prompts = work.join(".vanora/prompts");
    fs::create_dir_all(&prompts).unwrap();
    fs::write(prompts.join("project-only.md"), "A project-local prompt.").unwrap();
    let mut config = test_config(&startup, MODEL, ThinkingSelection::Unspecified);
    config.agent_user_dir = files.path().join("user/config/agents");
    config.workspace_trusted = false;
    let manager = SessionManager::new(SessionStore::project(&startup), config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(serve_without_durable(
        listener,
        manager.clone(),
        OWNER.to_owned(),
        files.path().join("grants.sqlite"),
    ));
    let peer = RemotePeer::new(&url, OWNER).unwrap();
    let work = peer
        .host_workspace(Some(work.to_str().unwrap()))
        .await
        .unwrap();
    assert_eq!(work.trusted, None);
    for decision in [None, Some(true), Some(false)] {
        if let Some(trusted) = decision {
            let updated = peer
                .set_host_workspace_trust(&work.path, trusted)
                .await
                .unwrap();
            assert_eq!(updated.trusted, decision);
        }
        let draft = peer.create_workspace_session(&work.path).await.unwrap();
        let (mut writer, mut reader) = peer.connect_session(&draft).await.unwrap().into_parts();
        writer
            .send_record(RpcInputRecord::Command(RpcCommand::GetCommands {
                id: Some("commands".to_owned()),
            }))
            .await
            .unwrap();
        let data = timeout(Duration::from_secs(10), async {
            loop {
                if let RpcOutputRecord::Response(response) =
                    reader.receive_record().await.unwrap().unwrap()
                    && response.id.as_deref() == Some("commands")
                {
                    assert!(response.success);
                    break response.data.unwrap();
                }
            }
        })
        .await
        .unwrap();
        let has_project_prompt = data["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command["name"] == "project-only");
        assert_eq!(has_project_prompt, decision == Some(true));
    }
    assert_eq!(peer.host_workspace(None).await.unwrap().trusted, None);
    server.abort();
    let _ = server.await;
    manager.shutdown_workers().await.unwrap();
}

#[tokio::test]
async fn a_saved_conversation_reopens_in_the_folder_the_terminal_names() {
    // `vanora --resume ID --tool-dir DIR` goes on with a conversation in DIR,
    // which is how one whose folder moved is resumed at all.
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let moved_from = files.path().join("before");
    let moved_to = files.path().join("after");
    fs::create_dir(&moved_from).unwrap();
    fs::create_dir(&moved_to).unwrap();
    let store = SessionStore::project(files.path());
    let id = saved_session(&store, &moved_from, MODEL).to_string();
    fs::remove_dir(&moved_from).unwrap();

    let mut config = test_config(files.path(), MODEL, ThinkingSelection::Unspecified);
    config.agent_user_dir = files.path().join("user/config/agents");
    let manager = SessionManager::new(store, config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(serve_without_durable(
        listener,
        manager.clone(),
        OWNER.to_owned(),
        files.path().join("grants.sqlite"),
    ));
    let peer = RemotePeer::new(&url, OWNER).unwrap();
    let folder = peer.host_workspace(moved_to.to_str()).await.unwrap().path;

    assert_eq!(peer.reopen_session_in(&id, &folder).await.unwrap(), id);
    assert_eq!(peer.session_workspace(&id).await.unwrap().path, folder);

    server.abort();
    let _ = server.await;
    manager.shutdown_workers().await.unwrap();
}

#[tokio::test]
async fn trusted_remote_workspace_recovers_legacy_history_on_open() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let startup = files.path().join("startup");
    let project = files.path().join("project");
    fs::create_dir_all(project.join(".vanora")).unwrap();
    fs::create_dir(&startup).unwrap();
    fs::write(
        project.join(".vanora/settings.json"),
        r#"{"sessionDir":".vanora/old-sessions"}"#,
    )
    .unwrap();
    let legacy = SessionStore::from_sessions_dir(project.join(".vanora/old-sessions"));
    let old = saved_session(&legacy, &project, MODEL);
    let untouched = saved_session(&legacy, &project, MODEL);
    let foreign = saved_session(&legacy, &startup, MODEL);
    let unscoped = legacy
        .create(SessionMetadata::new(
            json!({"provider": "openai", "model": MODEL}),
        ))
        .unwrap()
        .id;
    let original = fs::read(legacy.session_path(old)).unwrap();

    let current = SessionStore::project(&startup);
    let collision = saved_session(&current, &startup, MODEL);
    let history =
        || SessionMetadata::new(json!({"provider": "openai", "model": MODEL, "cwd": project}));
    legacy.create_with_id(collision, history(), None).unwrap();

    let mut config = test_config(&startup, MODEL, ThinkingSelection::Unspecified);
    config.agent_user_dir = files.path().join("user/config/agents");
    config.workspace_trusted = false;
    let manager = SessionManager::new(current.clone(), config);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(serve_without_durable(
        listener,
        manager.clone(),
        OWNER.to_owned(),
        files.path().join("grants.sqlite"),
    ));
    let peer = RemotePeer::new(&url, OWNER).unwrap();
    let startup = peer.host_workspace(None).await.unwrap();
    let workspace = peer.host_workspace(project.to_str()).await.unwrap();
    let live = peer.create_workspace_session(&startup.path).await.unwrap();
    legacy
        .create_with_id(live.parse().unwrap(), history(), None)
        .unwrap();

    let old_id = old.to_string();
    assert_eq!(workspace.trusted, None);
    assert!(
        peer.list_workspace_sessions(&workspace.path)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(peer.session_workspace(&old_id).await.is_err());
    assert!(peer.session_snapshot(&old_id).await.is_err());
    assert!(!current.session_path(old).exists());

    peer.set_host_workspace_trust(&workspace.path, true)
        .await
        .unwrap();
    let listed = peer.list_workspace_sessions(&workspace.path).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().any(|item| item.session_id == old_id));
    assert!(
        listed
            .iter()
            .any(|item| item.session_id == untouched.to_string())
    );
    assert_eq!(
        peer.session_workspace(&old_id).await.unwrap().path,
        workspace.path
    );
    assert!(peer.session_workspace(&foreign.to_string()).await.is_err());
    assert!(peer.session_workspace(&unscoped.to_string()).await.is_err());
    assert_eq!(
        peer.session_workspace(&collision.to_string())
            .await
            .unwrap()
            .path,
        startup.path
    );
    assert_eq!(
        peer.session_workspace(&live).await.unwrap().path,
        startup.path
    );
    assert!(!current.session_path(old).exists());

    let (first, retry) = tokio::join!(
        peer.session_snapshot(&old_id),
        peer.session_snapshot(&old_id)
    );
    first.unwrap();
    retry.unwrap();
    assert_eq!(current.load(old).unwrap(), legacy.load(old).unwrap());
    assert!(!current.session_path(untouched).exists());
    peer.rename_saved_session(&old_id, "Resumed on B")
        .await
        .unwrap();
    assert_eq!(
        current.load(old).unwrap().display_name(),
        Some("Resumed on B")
    );
    assert_eq!(fs::read(legacy.session_path(old)).unwrap(), original);

    peer.set_host_workspace_trust(&workspace.path, false)
        .await
        .unwrap();
    let listed = peer.list_workspace_sessions(&workspace.path).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id, old_id);
    assert_eq!(
        peer.session_workspace(&old_id).await.unwrap().trusted,
        Some(false)
    );
    peer.session_snapshot(&old_id).await.unwrap();
    assert!(peer.session_snapshot(&untouched.to_string()).await.is_err());

    peer.delete_saved_session(&old_id).await.unwrap();
    peer.set_host_workspace_trust(&workspace.path, true)
        .await
        .unwrap();
    let listed = peer.list_workspace_sessions(&workspace.path).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id, untouched.to_string());
    assert!(peer.session_snapshot(&old_id).await.is_err());
    assert_eq!(fs::read(legacy.session_path(old)).unwrap(), original);

    server.abort();
    let _ = server.await;
    manager.shutdown_workers().await.unwrap();
}
