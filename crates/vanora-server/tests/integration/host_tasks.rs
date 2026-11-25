use std::{
    fs,
    net::Ipv4Addr,
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};
use vanora_client::{RemoteGrantPermission, RemoteServerClient, RemoteServerHttpError};
use vanora_core::{ProviderApi, SessionId, SessionStore, ThinkingSelection, host_task_files};
use vanora_protocol::{
    InteractionKind, InteractionResponse, PermissionDecision,
    host_task::{HostTaskRecord, HostTaskRequest, HostTaskStatus},
};
use vanora_server::{SessionManager, read_local_host_tasks, serve_without_durable};

use crate::{
    common::test_config,
    interaction::{Socket, model_sse, tool_call},
};

const OWNER: &str = "loopback-only-host-task-integration-token";
const MODEL: &str = "deepseek-chat";
const TASK: &str = "Write the confirmation result to result.txt.";
const RESULT: &str = "Delegated task complete.";
const INPUT: &str = "approved changed input";
const DEPENDENCY: &str = "already materialized dependency";
const WORKING_DIRECTORY: &str = "deps/library";
const WRITTEN: &str = "approved on A";
const SHELL_MARKER: &str = "confined task shell";
const COMPLETION_CALLS: usize = if cfg!(target_os = "linux") { 3 } else { 2 };
const WAIT: Duration = Duration::from_secs(20);

#[test]
fn delegated_execution_replays_approval_and_recovers_without_rerunning() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let source = files.path().join("source-A");
    let target = files.path().join("existing-B");
    let dependency = files.path().join("dependency-source");
    let non_git = files.path().join("initially-empty-B");
    let data = files.path().join("B-data");
    fs::create_dir(&data).unwrap();
    fs::create_dir(&non_git).unwrap();
    init(&dependency, "nested repository base commit");
    init(&source, "source commit");
    init(&target, "target commit");
    for root in [&source, &target] {
        git(
            root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                dependency.to_str().unwrap(),
                WORKING_DIRECTORY,
            ],
        );
        git(
            root,
            &["commit", "--quiet", "-m", "local-only project revision"],
        );
        write_task_files(root);
    }
    fs::write(target.join("input.txt"), "B staged file").unwrap();
    git(&target, &["add", "input.txt"]);
    fs::write(target.join("input.txt"), INPUT).unwrap();
    let original_b_head = git(&target, &["rev-parse", "HEAD"]);
    let original_submodule_head = git(&target.join(WORKING_DIRECTORY), &["rev-parse", "HEAD"]);
    let b_workspace = vanora_core::workspace_trust::resolve_workspace(&target).unwrap();
    let non_git_workspace = vanora_core::workspace_trust::resolve_workspace(&non_git).unwrap();
    let version = host_task_files::inspect(&source).unwrap();
    let request = HostTaskRequest {
        source_session_id: SessionId::new().to_string(),
        source_host: "source-A".to_owned(),
        workspace: b_workspace.to_str().unwrap().to_owned(),
        task: TASK.to_owned(),
        working_directory: WORKING_DIRECTORY.to_owned(),
        version: Some(version.clone()),
        trust_workspace: true,
        legacy_snapshot: None,
    };
    let non_git_request = HostTaskRequest {
        workspace: non_git_workspace.to_str().unwrap().to_owned(),
        ..request.clone()
    };
    let ids = [(); 4].map(|()| uuid::Uuid::new_v4().to_string());
    let calls = Arc::new(AtomicUsize::new(0));
    let sessions = SessionStore::from_data_dir(&data);

    let initial = run_on_core(
        &target,
        &data,
        sessions.clone(),
        calls.clone(),
        async |client, url| {
            assert_eq!(
                client
                    .host_task_destination_version(&request.workspace)
                    .await
                    .unwrap(),
                version
            );
            assert_ne!(
                client
                    .host_task_destination_version(&non_git_request.workspace)
                    .await
                    .unwrap(),
                version
            );
            client
                .host_task_submit(&ids[3], &non_git_request)
                .await
                .unwrap();
            let mismatched = wait_terminal(&client, &ids[3]).await;
            assert_eq!(mismatched.status, HostTaskStatus::Failed, "{mismatched:?}");
            assert!(mismatched.session_id.is_none());
            assert!(mismatched.started_at_ms.is_none());
            assert!(
                mismatched
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("approved version"),
                "{mismatched:?}"
            );
            assert!(!non_git.join("input.txt").exists());
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            // This fixture represents files already provisioned on B outside
            // delegation. Provisioning does not restart the rejected task.
            write_task_files(&non_git);
            fs::copy(source.join(".gitmodules"), non_git.join(".gitmodules")).unwrap();
            assert_eq!(
                client
                    .host_task_destination_version(&non_git_request.workspace)
                    .await
                    .unwrap(),
                version
            );
            assert_eq!(
                client
                    .host_task_submit(&ids[3], &non_git_request)
                    .await
                    .unwrap()
                    .status,
                HostTaskStatus::Failed
            );

            let id = &ids[0];
            let (first, duplicate) = tokio::join!(
                client.host_task_submit(id, &request),
                client.host_task_submit(id, &request),
            );
            let first = first.unwrap();
            assert_eq!(duplicate.unwrap().checkout, first.checkout);
            assert!(Path::new(&first.checkout).starts_with(&b_workspace));
            let mut changed = request.clone();
            changed.task.push_str(" Change the request.");
            assert_status(
                client.host_task_submit(id, &changed).await.unwrap_err(),
                409,
            );

            let guest_session = client.create_session().await.unwrap();
            let grant = client
                .create_session_grant(&guest_session, RemoteGrantPermission::Full)
                .await
                .unwrap();
            let guest = RemoteServerClient::new(&url, grant.bearer_token).unwrap();
            assert_status(guest.host_task_submit(id, &request).await.unwrap_err(), 401);
            assert_status(
                guest
                    .host_task_destination_version(&request.workspace)
                    .await
                    .unwrap_err(),
                401,
            );
            assert_status(guest.host_task(id).await.unwrap_err(), 401);

            let running = wait_started(&client, id).await;
            let checkout = Path::new(&running.checkout);
            let working_directory = Path::new(
                running
                    .working_directory
                    .as_deref()
                    .expect("task working directory"),
            );
            assert_eq!(working_directory, checkout.join(WORKING_DIRECTORY));
            assert_eq!(running.observed_version.as_ref(), Some(&version));
            assert_eq!(
                fs::read_to_string(checkout.join("input.txt")).unwrap(),
                INPUT
            );
            assert_eq!(
                fs::read_to_string(working_directory.join("input.txt")).unwrap(),
                DEPENDENCY
            );
            assert!(!working_directory.join(".git").exists());
            assert_eq!(fs::read_to_string(target.join("input.txt")).unwrap(), INPUT);
            assert_eq!(git(&target, &["rev-parse", "HEAD"]), original_b_head);
            assert_eq!(git(&target, &["show", ":input.txt"]), "B staged file");
            assert_eq!(
                git(&target.join(WORKING_DIRECTORY), &["rev-parse", "HEAD"]),
                original_submodule_head
            );
            if running
                .error
                .as_deref()
                .is_some_and(|error| error.contains("sandbox is unavailable"))
                && std::env::var_os("VANORA_SANDBOX_RUNNER").is_none()
            {
                eprintln!(
                    "verified Host task admission and checkout; execution needs the OS sandbox"
                );
                return None;
            }

            assert_eq!(running.status, HostTaskStatus::Running, "{running:?}");
            let session = session_id(&running);
            let mut socket = Socket::connect(&client, session).await;
            let approval = socket.interaction().await;
            assert!(matches!(approval.kind, InteractionKind::Permission { .. }));
            socket.disconnect().await;
            let mut socket = Socket::connect(&client, session).await;
            assert_eq!(socket.interaction().await, approval);
            let reply = socket
                .reply(
                    "approve-host-write",
                    approval.id,
                    InteractionResponse::Permission(PermissionDecision::AllowOnce),
                    None,
                )
                .await;
            assert!(reply.success, "{reply:?}");
            let finished = wait_terminal(&client, id).await;
            assert_eq!(finished.status, HostTaskStatus::Completed, "{finished:?}");
            assert_eq!(finished.result.as_deref(), Some(RESULT));
            assert_eq!(calls.load(Ordering::SeqCst), COMPLETION_CALLS);
            assert!(finished.changes_available);
            let changes = client.host_task_changes(id).await.unwrap();
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].path, format!("{WORKING_DIRECTORY}/result.txt"));
            assert!(changes[0].before.is_none());
            let after = changes[0].after.as_ref().unwrap();
            assert_eq!(after.sha256, host_task_files::digest(WRITTEN.as_bytes()));
            assert_eq!(after.bytes, WRITTEN.len() as u64);
            assert_eq!(
                changes[0].content_base64.as_deref(),
                Some("YXBwcm92ZWQgb24gQQ==")
            );
            assert_eq!(
                fs::read_to_string(working_directory.join("result.txt")).unwrap(),
                WRITTEN
            );
            assert!(!target.join(WORKING_DIRECTORY).join("result.txt").exists());
            assert_eq!(fs::read_to_string(target.join("input.txt")).unwrap(), INPUT);
            assert_eq!(git(&target, &["rev-parse", "HEAD"]), original_b_head);
            assert_eq!(git(&target, &["show", ":input.txt"]), "B staged file");
            let retry = client.host_task_submit(id, &request).await.unwrap();
            assert_eq!(retry.session_id, finished.session_id);
            assert_eq!(retry.status, HostTaskStatus::Completed);
            assert_eq!(calls.load(Ordering::SeqCst), COMPLETION_CALLS);
            drop(socket);

            let cancelled = open_pending(&client, &ids[1], &non_git_request).await;
            let work = Path::new(cancelled.working_directory.as_deref().unwrap());
            assert!(work.starts_with(&non_git_workspace));
            assert_eq!(cancelled.observed_version.as_ref(), Some(&version));
            assert!(!non_git.join(".git").exists());
            assert_eq!(
                fs::read_to_string(work.join("input.txt")).unwrap(),
                DEPENDENCY
            );
            client.cancel_host_task(&ids[1]).await.unwrap();
            let cancelled = wait_terminal(&client, &cancelled.id).await;
            assert_eq!(cancelled.status, HostTaskStatus::Cancelled, "{cancelled:?}");
            assert!(!cancelled.changes_available);
            let interrupted = open_pending(&client, &ids[2], &request).await;
            assert_eq!(calls.load(Ordering::SeqCst), COMPLETION_CALLS + 2);
            Some([finished, cancelled, interrupted, mismatched])
        },
    );
    let Some(initial) = initial else {
        return;
    };

    // B can query its records and history after A and the server disconnect.
    let offline = read_local_host_tasks(&data, Some(&ids[0]))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(offline.status, HostTaskStatus::Completed);
    assert_eq!(offline.request.source_session_id, request.source_session_id);
    assert_eq!(offline.request.source_host, request.source_host);
    assert_eq!(offline.workspace, request.workspace);
    assert_eq!(offline.working_directory, initial[0].working_directory);
    assert_eq!(offline.observed_version.as_ref(), Some(&version));
    assert_eq!(offline.result.as_deref(), Some(RESULT));
    let history = sessions
        .load(session_id(&offline).parse().unwrap())
        .unwrap();
    assert!(
        history
            .entries
            .iter()
            .any(|item| item.data.to_string().contains(RESULT))
    );

    run_on_core(
        &target,
        &data,
        sessions,
        calls.clone(),
        async |client, _| {
            for (index, expected) in [
                HostTaskStatus::Completed,
                HostTaskStatus::Cancelled,
                HostTaskStatus::Interrupted,
                HostTaskStatus::Failed,
            ]
            .into_iter()
            .enumerate()
            {
                let replayed = client
                    .host_task_submit(
                        &ids[index],
                        [&request, &non_git_request, &request, &non_git_request][index],
                    )
                    .await
                    .unwrap();
                assert_eq!(replayed.status, expected);
                assert_eq!(replayed.session_id, initial[index].session_id);
                assert_eq!(replayed.request.version.as_ref(), Some(&version));
                assert_eq!(replayed.observed_version, initial[index].observed_version);
            }
            assert_eq!(calls.load(Ordering::SeqCst), COMPLETION_CALLS + 2);
        },
    );
    let offline = read_local_host_tasks(&data, Some(&ids[2]))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(offline.status, HostTaskStatus::Interrupted);
}

fn run_on_core<R>(
    target: &Path,
    data: &Path,
    sessions: SessionStore,
    calls: Arc<AtomicUsize>,
    test: impl AsyncFnOnce(RemoteServerClient, String) -> R,
) -> R {
    // Each run owns its connections and locks, as separate B processes do.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let model_url = format!("http://{}/v1", listener.local_addr().unwrap());
            let model = Router::new()
                .route("/v1/chat/completions", post(model_reply))
                .with_state((calls, target.join("input.txt")));
            tokio::spawn(async move { axum::serve(listener, model).await.unwrap() });
            let mut config = test_config(target, MODEL, ThinkingSelection::Unspecified);
            config.provider = "deepseek".parse().unwrap();
            config.api = Some(ProviderApi::OpenAiCompletions);
            config.base_url = Some(model_url.clone());
            config.base_url_override = Some(model_url);
            config.agent_user_dir = data.join("agents");
            let manager = SessionManager::new(sessions, config);
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(serve_without_durable(
                listener,
                manager,
                OWNER.to_owned(),
                data.join("grants.sqlite"),
            ));
            test(RemoteServerClient::new(&url, OWNER).unwrap(), url).await
        })
}

fn init(root: &Path, base: &str) {
    fs::create_dir(root).unwrap();
    git(root, &["init", "--quiet"]);
    fs::write(root.join("input.txt"), base).unwrap();
    git(root, &["add", "input.txt"]);
    git(root, &["commit", "--quiet", "-m", base]);
}

fn write_task_files(root: &Path) {
    fs::write(root.join("input.txt"), INPUT).unwrap();
    let work = root.join(WORKING_DIRECTORY);
    fs::create_dir_all(work.join(".vanora")).unwrap();
    fs::write(work.join("input.txt"), DEPENDENCY).unwrap();
    fs::write(
        work.join(".vanora/permissions.json"),
        r#"{"ask":["Write(result.txt)"]}"#,
    )
    .unwrap();
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.email=host-task@example.test",
            "-c",
            "user.name=Host Task Fixture",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "Git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn assert_status(error: anyhow::Error, status: u16) {
    assert_eq!(
        error
            .downcast_ref::<RemoteServerHttpError>()
            .unwrap()
            .status(),
        status,
        "{error:#}"
    );
}

fn session_id(record: &HostTaskRecord) -> &str {
    record
        .session_id
        .as_deref()
        .unwrap_or_else(|| panic!("task session is missing: {record:?}"))
}

async fn open_pending(
    client: &RemoteServerClient,
    id: &str,
    request: &HostTaskRequest,
) -> HostTaskRecord {
    client.host_task_submit(id, request).await.unwrap();
    let record = wait_started(client, id).await;
    assert_eq!(record.status, HostTaskStatus::Running, "{record:?}");
    let mut socket = Socket::connect(client, session_id(&record)).await;
    assert!(matches!(
        socket.interaction().await.kind,
        InteractionKind::Permission { .. }
    ));
    socket.disconnect().await;
    record
}

async fn wait_started(client: &RemoteServerClient, id: &str) -> HostTaskRecord {
    poll_task(client, id, |status| {
        status == HostTaskStatus::Running || status.is_terminal()
    })
    .await
}

async fn wait_terminal(client: &RemoteServerClient, id: &str) -> HostTaskRecord {
    poll_task(client, id, HostTaskStatus::is_terminal).await
}

async fn poll_task(
    client: &RemoteServerClient,
    id: &str,
    finish: impl Fn(HostTaskStatus) -> bool,
) -> HostTaskRecord {
    timeout(WAIT, async {
        loop {
            let record = client.host_task(id).await.unwrap();
            if finish(record.status) {
                return record;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out awaiting Host task state")
}

async fn model_reply(
    State((calls, original_input)): State<(Arc<AtomicUsize>, std::path::PathBuf)>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let step = calls.fetch_add(1, Ordering::SeqCst);
    let messages = request["messages"].as_array().unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == TASK)
    );
    if let Some(shell) = messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "call_shell")
    {
        assert!(
            shell["content"].to_string().contains(SHELL_MARKER),
            "{shell:?}"
        );
        return model_sse(
            step,
            json!({ "role": "assistant", "content": RESULT }),
            "stop",
        );
    }
    if messages
        .iter()
        .any(|message| message["role"] == "tool" && message["tool_call_id"] == "call_write")
    {
        if !cfg!(target_os = "linux") {
            return model_sse(
                step,
                json!({ "role": "assistant", "content": RESULT }),
                "stop",
            );
        }
        let outside = original_input.to_str().unwrap().replace('\'', "'\\''");
        let command = format!(
            "test -f result.txt && ! (printf escaped > '{outside}') && printf '{SHELL_MARKER}'"
        );
        model_sse(
            step,
            tool_call("call_shell", "bash", json!({ "command": command })),
            "tool_calls",
        )
    } else {
        model_sse(
            step,
            tool_call(
                "call_write",
                "write",
                json!({ "path": "result.txt", "content": WRITTEN }),
            ),
            "tool_calls",
        )
    }
}

#[test]
fn source_version_is_metadata_scoped_to_the_session_workspace() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let source = files.path().join("source");
    let startup = files.path().join("startup");
    let data = files.path().join("C-data");
    fs::create_dir(&data).unwrap();
    fs::create_dir(&source).unwrap();
    fs::create_dir(&startup).unwrap();
    let input = "reviewed source contents";
    fs::write(source.join("input.txt"), input).unwrap();
    let work = vanora_core::workspace_trust::resolve_workspace(&source).unwrap();
    let work = work.to_str().unwrap();
    let sessions = SessionStore::from_data_dir(&data);

    run_on_core(
        &startup,
        &data,
        sessions.clone(),
        Arc::new(AtomicUsize::new(0)),
        async |client, url| {
            let origin = client.create_workspace_session(work).await.unwrap();
            let other = client.create_session().await.unwrap();
            let source_id: SessionId = origin.parse().unwrap();
            assert!(!sessions.session_path(source_id).exists());
            let reviewed = client.host_task_source_version(&origin).await.unwrap();
            assert_eq!(reviewed, host_task_files::inspect(&source).unwrap());
            assert_eq!(reviewed.files, 1);
            assert_eq!(reviewed.bytes, input.len() as u64);
            assert_eq!(
                client.host_task_destination_version(work).await.unwrap(),
                reviewed
            );
            assert!(!sessions.session_path(source_id).exists());

            let startup_version = client.host_task_source_version(&other).await.unwrap();
            assert_eq!(startup_version, host_task_files::inspect(&startup).unwrap());
            assert_ne!(startup_version, reviewed);
            let grant = client
                .create_session_grant(&origin, RemoteGrantPermission::Full)
                .await
                .unwrap();
            let guest = RemoteServerClient::new(&url, grant.bearer_token).unwrap();
            assert_status(
                guest.host_task_source_version(&origin).await.unwrap_err(),
                401,
            );

            // A later inspection reports the changed bytes. The earlier
            // evidence can still be used to require its exact version at B.
            fs::write(source.join("input.txt"), "later unapproved contents").unwrap();
            assert_ne!(
                client.host_task_source_version(&origin).await.unwrap(),
                reviewed
            );
            client.retain_host_task_origin(&origin).await.unwrap();
            assert!(sessions.session_path(source_id).exists());
            assert_eq!(
                sessions.load(source_id).unwrap().cwd(),
                Some(Path::new(work).canonicalize().unwrap().as_path()),
            );
        },
    );
}
