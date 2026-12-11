use std::{future::pending, sync::Arc, time::Duration};

use axum::{Json, Router, extract::State, http::StatusCode, response::Response, routing::post};
use serde_json::{Value, json};
use tokio::{sync::Semaphore, time::timeout};
use uuid::Uuid;
use vanora::{
    protocol::{
        host_task::HostTaskStatus,
        shared_circle::{SharedCircleCredential, SharedCircleTask, SharedWorkspace},
    },
    runtime::{
        SessionStore,
        permissions::{ApprovalPolicy, PermissionAxes, SandboxMode},
        workspace_trust::resolve_workspace,
    },
};

use super::{OWNER, run_on_core, wait_terminal};

#[test]
fn shared_circle_revocation_stops_only_the_removed_members_work() {
    let files = tempfile::tempdir().unwrap();
    let project = files.path().join("public-project");
    let data = files.path().join("core-data");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&data).unwrap();
    let project = resolve_workspace(&project).unwrap();
    let started = Arc::new(Semaphore::new(0));
    let model = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                async |State(started): State<Arc<Semaphore>>, Json(request): Json<Value>| {
                    let tools = request["tools"].as_array().unwrap();
                    assert!(tools.iter().any(|tool| tool["function"]["name"] == "read"));
                    assert!(tools.iter().all(|tool| !matches!(
                        tool["function"]["name"].as_str(),
                        Some("bash" | "write_stdin")
                    )));
                    started.add_permits(1);
                    pending::<Response>().await
                },
            ),
        )
        .with_state(started.clone());

    run_on_core(
        &project,
        &data,
        SessionStore::from_data_dir(&data),
        PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never),
        model,
        async |owner, url| {
            let http = reqwest::Client::new();
            let circle = Uuid::new_v4();
            let workspace = Uuid::new_v4();
            let alice = Uuid::new_v4();
            let bob = Uuid::new_v4();
            let alice_task = Uuid::new_v4();
            let bob_task = Uuid::new_v4();
            let circle_url = format!("{url}/v2/shared-circles/{circle}");
            let publish = async |revision, members: &[Uuid], token: &str| {
                http.put(format!("{circle_url}/publication"))
                    .bearer_auth(token)
                    .json(&json!({
                        "revision": revision,
                        "memberAccountIds": members,
                        "workspaces": [{
                            "id": workspace,
                            "name": "Public project",
                            "path": project,
                        }],
                    }))
                    .send()
                    .await
                    .unwrap()
                    .status()
            };
            let credential = async |account| {
                http.post(format!("{circle_url}/credentials"))
                    .bearer_auth(OWNER)
                    .json(&json!({"accountId": account}))
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json::<SharedCircleCredential>()
                    .await
                    .unwrap()
                    .bearer_token
            };
            let submit = async |workspace, task, token: &str| {
                http.put(format!("{circle_url}/workspaces/{workspace}/tasks/{task}"))
                    .bearer_auth(token)
                    .json(&json!({"prompt": "Inspect the shared project."}))
                    .send()
                    .await
                    .unwrap()
            };

            assert_eq!(
                publish(1, &[alice, bob], OWNER).await,
                StatusCode::NO_CONTENT
            );
            let alice_token = credential(alice).await;
            let bob_token = credential(bob).await;
            assert_eq!(
                publish(2, &[alice], &alice_token).await,
                StatusCode::UNAUTHORIZED
            );
            let workspaces = http
                .get(format!("{circle_url}/workspaces"))
                .bearer_auth(&alice_token)
                .send()
                .await
                .unwrap()
                .json::<Vec<SharedWorkspace>>()
                .await
                .unwrap();
            assert_eq!(workspaces.len(), 1);
            assert_eq!(workspaces[0].id, workspace);
            assert_eq!(
                submit(Uuid::new_v4(), alice_task, &alice_token)
                    .await
                    .status(),
                StatusCode::NOT_FOUND
            );
            for (task, token) in [(alice_task, &alice_token), (bob_task, &bob_token)] {
                submit(workspace, task, token)
                    .await
                    .error_for_status()
                    .unwrap();
            }
            timeout(Duration::from_secs(20), started.acquire_many(2))
                .await
                .expect("both model requests should start")
                .unwrap()
                .forget();
            let private_task = http
                .get(format!("{circle_url}/tasks/{alice_task}"))
                .bearer_auth(&bob_token)
                .send()
                .await
                .unwrap();
            assert_eq!(private_task.status(), StatusCode::NOT_FOUND);
            let tasks = http
                .get(format!("{circle_url}/tasks"))
                .bearer_auth(&bob_token)
                .send()
                .await
                .unwrap()
                .json::<Vec<SharedCircleTask>>()
                .await
                .unwrap();
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].id, bob_task);

            assert_eq!(publish(2, &[bob], OWNER).await, StatusCode::NO_CONTENT);
            assert_eq!(
                submit(workspace, Uuid::new_v4(), &alice_token)
                    .await
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                wait_terminal(&owner, &alice_task.to_string()).await.status,
                HostTaskStatus::Cancelled
            );
            assert_eq!(
                owner
                    .observe_host_task(&bob_task.to_string())
                    .await
                    .unwrap()
                    .record
                    .status,
                HostTaskStatus::Running
            );
            assert_eq!(publish(3, &[], OWNER).await, StatusCode::NO_CONTENT);
            assert_eq!(
                wait_terminal(&owner, &bob_task.to_string()).await.status,
                HostTaskStatus::Cancelled
            );
        },
    );
}
