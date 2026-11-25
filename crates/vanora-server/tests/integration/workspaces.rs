use std::{fs, net::Ipv4Addr, path::Path, time::Duration};

use tokio::{net::TcpListener, time::timeout};
use vanora_client::{RemoteGrantPermission, RemoteServerClient, RemoteServerHttpError};
use vanora_core::{SessionStore, ThinkingSelection};
use vanora_protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord};
use vanora_server::{SessionManager, serve_without_durable};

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
        let client = RemoteServerClient::new(&url, OWNER).unwrap();

        let first_workspace = client.host_workspace(None).await.unwrap();
        assert_eq!(
            Path::new(&first_workspace.path),
            vanora_core::workspace_trust::resolve_workspace(&first).unwrap()
        );
        let second_workspace = client
            .create_host_workspace(second.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(
            second_workspace.parent.as_deref(),
            Some(first_workspace.path.as_str())
        );
        assert!(client.host_workspace(Some("relative/path")).await.is_err());
        assert!(
            client
                .host_workspace(Some(&first_workspace.path))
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
            let found = client
                .list_workspace_sessions(&workspace.path)
                .await
                .unwrap();
            assert_eq!(
                found
                    .into_iter()
                    .map(|item| item.session_id)
                    .collect::<Vec<_>>(),
                [saved.to_string()]
            );

            let draft = client
                .create_workspace_session(&workspace.path)
                .await
                .unwrap();
            assert_eq!(
                client.session_workspace(&draft).await.unwrap().path,
                workspace.path
            );
            assert_eq!(
                client
                    .session_workspace(&saved.to_string())
                    .await
                    .unwrap()
                    .path,
                workspace.path
            );
        }

        let grant = client
            .create_session_grant(&second_saved.to_string(), RemoteGrantPermission::Full)
            .await
            .unwrap();
        let guest = RemoteServerClient::new(&url, grant.bearer_token).unwrap();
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
        let client = RemoteServerClient::new(&url, OWNER).unwrap();
        assert_eq!(
            client
                .session_workspace(&second_saved.to_string())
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
    let client = RemoteServerClient::new(&url, OWNER).unwrap();
    let work = client
        .host_workspace(Some(work.to_str().unwrap()))
        .await
        .unwrap();
    assert_eq!(work.trusted, None);
    for decision in [None, Some(true), Some(false)] {
        if let Some(trusted) = decision {
            let updated = client
                .set_host_workspace_trust(&work.path, trusted)
                .await
                .unwrap();
            assert_eq!(updated.trusted, decision);
        }
        let draft = client.create_workspace_session(&work.path).await.unwrap();
        let (mut writer, mut reader) = client.connect_session(&draft).await.unwrap().into_parts();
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
    assert_eq!(client.host_workspace(None).await.unwrap().trusted, None);
    server.abort();
    let _ = server.await;
    manager.shutdown_workers().await.unwrap();
}
