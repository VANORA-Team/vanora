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
use vanora_core::{
    ProviderApi, SessionId, SessionStore, ThinkingSelection, host_task_files,
    permissions::{ApprovalPolicy, PermissionAxes, SandboxMode},
};
use vanora_protocol::{
    AskQuestion, ComputerUseControlRequest, EVENT_COMPUTER_USE_PREVIEW, GranularApprovalPolicy,
    InteractionKind, InteractionRequestMessage, InteractionResponse, PermissionDecision,
    PermissionSettings, RpcCommand, RpcInputRecord, RpcOutputRecord,
    host_task::{
        HostTaskCodePresence, HostTaskExecution, HostTaskRecord, HostTaskRequest, HostTaskStatus,
    },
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
const NATIVE_TASK: &str = "Run a native shell command in the task's nested directory.";
const NATIVE_COMMAND: &str = "echo delegated-shell > shell.txt; echo delegated-shell-finished";
const ESCALATION_TASK: &str = "Ask the requester to approve two explicit sandbox exceptions.";
const ESCALATION_OUTPUT: &str = "escalated-shell-finished";
const ESCALATION_CASES: [(&str, PermissionDecision); 2] = [
    ("denied.txt", PermissionDecision::Deny),
    ("approved.txt", PermissionDecision::AllowOnce),
];
const READ_ONLY_TASK: &str = "Check whether B permits a file write.";
const ASK_TASK: &str = "Ask the requester three questions.";
const QUESTIONS: [(&str, &str, Option<bool>); 3] = [
    ("Which profile should the task use?", "development", None),
    ("Which target should the task use?", "x86_64", Some(false)),
    ("Which output should the task use?", "binary", Some(true)),
];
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
        execution: None,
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
    let axes = PermissionAxes::new(
        SandboxMode::WorkspaceWrite,
        ApprovalPolicy::Granular(GranularApprovalPolicy {
            rules: true,
            ..Default::default()
        }),
    );
    // The lifecycle can finish through built-in file tools on any test host.
    // Opt into the operating-system boundary check with a Linux runner.
    let exercise_sandbox =
        cfg!(target_os = "linux") && std::env::var_os("VANORA_SANDBOX_RUNNER").is_some();
    let completion_calls = if exercise_sandbox { 3 } else { 2 };
    let model = Router::new()
        .route("/v1/chat/completions", post(model_reply))
        .with_state((calls.clone(), target.join("input.txt"), exercise_sandbox));

    let initial = run_on_core(
        &target,
        &data,
        sessions.clone(),
        axes,
        model.clone(),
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
            assert_eq!(calls.load(Ordering::SeqCst), completion_calls);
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
            assert_eq!(calls.load(Ordering::SeqCst), completion_calls);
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
            assert_eq!(calls.load(Ordering::SeqCst), completion_calls + 2);
            [finished, cancelled, interrupted, mismatched]
        },
    );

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

    run_on_core(&target, &data, sessions, axes, model, async |client, _| {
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
        assert_eq!(calls.load(Ordering::SeqCst), completion_calls + 2);
    });
    let offline = read_local_host_tasks(&data, Some(&ids[2]))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(offline.status, HostTaskStatus::Interrupted);
}

#[test]
fn delegated_native_command_uses_b_policy_and_gets_approval_from_a() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let target = files.path().join("existing-B");
    let data = files.path().join("B-data");
    fs::create_dir_all(target.join(WORKING_DIRECTORY)).unwrap();
    fs::write(target.join(WORKING_DIRECTORY).join("input.txt"), INPUT).unwrap();
    fs::create_dir(&data).unwrap();
    let request = policy_task_request(&target, NATIVE_TASK);
    let id = uuid::Uuid::new_v4().to_string();
    let axes = PermissionAxes::new(SandboxMode::DangerFullAccess, ApprovalPolicy::UnlessTrusted);
    let model = Router::new().route("/v1/chat/completions", post(native_model_reply));

    run_on_core(
        &target,
        &data,
        SessionStore::from_data_dir(&data),
        axes,
        model,
        async |client, _| {
            client.host_task_submit(&id, &request).await.unwrap();
            let running = wait_started(&client, &id).await;
            assert_eq!(running.status, HostTaskStatus::Running, "{running:?}");
            let session = session_id(&running);
            let mut socket = Socket::connect(&client, session).await;
            let required = socket.interaction().await;
            let InteractionKind::Permission {
                tool_name,
                input,
                reason,
                ..
            } = required.kind
            else {
                panic!("expected native command approval: {required:?}");
            };
            assert_eq!(tool_name, "bash");
            assert_eq!(input["command"], NATIVE_COMMAND);
            assert!(reason.as_deref().unwrap_or_default().contains("untrusted"));
            let checkout = Path::new(&running.checkout);
            let working_directory = checkout.join(WORKING_DIRECTORY);
            assert_eq!(
                running.working_directory.as_deref().map(Path::new),
                Some(working_directory.as_path())
            );
            assert!(!working_directory.join("shell.txt").exists());
            let reply = socket
                .reply(
                    "approve-native-command",
                    required.id,
                    InteractionResponse::Permission(PermissionDecision::AllowOnce),
                    None,
                )
                .await;
            assert!(reply.success, "{reply:?}");
            let finished = wait_terminal(&client, &id).await;
            assert_eq!(finished.status, HostTaskStatus::Completed, "{finished:?}");
            assert_eq!(finished.result.as_deref(), Some(RESULT));
            let changes = client.host_task_changes(&id).await.unwrap();
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].path, format!("{WORKING_DIRECTORY}/shell.txt"));
            let output = fs::read(working_directory.join("shell.txt")).unwrap();
            assert_eq!(
                changes[0].after.as_ref().unwrap().sha256,
                host_task_files::digest(&output)
            );
            assert!(!target.join(WORKING_DIRECTORY).join("shell.txt").exists());
            assert_eq!(
                fs::read_to_string(target.join(WORKING_DIRECTORY).join("input.txt")).unwrap(),
                INPUT
            );
            assert_eq!(
                reported_permissions(&client, session).await,
                permission_settings(axes)
            );
        },
    );
}

#[test]
fn delegated_sandbox_escalation_waits_for_requester_decisions() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let target = files.path().join("existing-B");
    let data = files.path().join("B-data");
    fs::create_dir_all(target.join(WORKING_DIRECTORY)).unwrap();
    fs::create_dir(&data).unwrap();
    let request = policy_task_request(&target, ESCALATION_TASK);
    let id = uuid::Uuid::new_v4().to_string();
    let axes = PermissionAxes::new(
        SandboxMode::WorkspaceWrite,
        ApprovalPolicy::Granular(GranularApprovalPolicy {
            sandbox_approval: true,
            ..Default::default()
        }),
    );
    let sandbox_ready = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let Ok(admin) = vanora_core::sandbox_admin::SandboxAdmin::from_environment() else {
                return false;
            };
            admin.status(&target).await.is_ready()
        });
    let model = Router::new()
        .route("/v1/chat/completions", post(escalation_model_reply))
        .with_state(sandbox_ready);

    run_on_core(
        &target,
        &data,
        SessionStore::from_data_dir(&data),
        axes,
        model,
        async |client, _| {
            client.host_task_submit(&id, &request).await.unwrap();
            let running = wait_started(&client, &id).await;
            let working_directory = Path::new(&running.checkout).join(WORKING_DIRECTORY);
            if cfg!(any(windows, target_os = "macos")) {
                let finished = wait_terminal(&client, &id).await;
                assert_eq!(finished.status, HostTaskStatus::Completed, "{finished:?}");
                assert_eq!(finished.result.as_deref(), Some(RESULT));
                assert!(finished.changes_available);
                for (path, _) in ESCALATION_CASES {
                    assert!(working_directory.join(path).is_file());
                    assert!(!target.join(WORKING_DIRECTORY).join(path).exists());
                }
                return;
            }
            if !sandbox_ready {
                let finished = wait_terminal(&client, &id).await;
                assert_eq!(finished.status, HostTaskStatus::Completed, "{finished:?}");
                assert_eq!(finished.result.as_deref(), Some(RESULT));
                assert!(!finished.changes_available);
                for (path, _) in ESCALATION_CASES {
                    assert!(!working_directory.join(path).exists());
                }
                return;
            }
            let mut observed = wait_pending_task_interaction(&client, &id).await;
            let mut socket = Socket::connect(&client, session_id(&running)).await;
            for (index, (path, decision)) in ESCALATION_CASES.into_iter().enumerate() {
                if index != 0 {
                    observed = wait_pending_task_interaction(&client, &id).await;
                }
                let pending = socket.interaction().await;
                assert_eq!(pending, observed);
                let InteractionKind::Permission {
                    tool_name,
                    input,
                    reason,
                    ..
                } = pending.kind
                else {
                    panic!("expected sandbox escalation: {pending:?}");
                };
                assert_eq!(tool_name, "bash");
                assert_eq!(input, escalation_input(path));
                assert_eq!(reason.as_deref(), Some("outside the session's confinement"));
                assert!(!working_directory.join(path).exists());
                let reply = socket
                    .reply(
                        &format!("decide-escalation-{index}"),
                        pending.id,
                        InteractionResponse::Permission(decision),
                        None,
                    )
                    .await;
                assert!(reply.success, "{reply:?}");
            }

            let finished = wait_terminal(&client, &id).await;
            assert_eq!(finished.status, HostTaskStatus::Completed, "{finished:?}");
            assert_eq!(finished.result.as_deref(), Some(RESULT));
            let changes = client.host_task_changes(&id).await.unwrap();
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].path, format!("{WORKING_DIRECTORY}/approved.txt"));
            assert!(!working_directory.join("denied.txt").exists());
            assert!(working_directory.join("approved.txt").is_file());
            assert!(!target.join(WORKING_DIRECTORY).join("approved.txt").exists());
            assert_eq!(
                reported_permissions(&client, session_id(&finished)).await,
                permission_settings(axes)
            );
        },
    );
}

#[test]
fn delegated_task_respects_b_read_only_policy() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let target = files.path().join("existing-B");
    let data = files.path().join("B-data");
    fs::create_dir_all(target.join(WORKING_DIRECTORY)).unwrap();
    fs::create_dir(&data).unwrap();
    let request = policy_task_request(&target, READ_ONLY_TASK);
    let id = uuid::Uuid::new_v4().to_string();
    let axes = PermissionAxes {
        sandbox_mode: SandboxMode::ReadOnly,
        approval: ApprovalPolicy::Never,
        auto_review: true,
    };
    let model = Router::new().route("/v1/chat/completions", post(read_only_model_reply));

    run_on_core(
        &target,
        &data,
        SessionStore::from_data_dir(&data),
        axes,
        model,
        async |client, _| {
            client.host_task_submit(&id, &request).await.unwrap();
            let finished = wait_terminal(&client, &id).await;
            assert_eq!(finished.status, HostTaskStatus::Completed, "{finished:?}");
            assert_eq!(finished.result.as_deref(), Some(RESULT));
            assert!(!finished.changes_available);
            assert!(
                !Path::new(&finished.checkout)
                    .join(WORKING_DIRECTORY)
                    .join("denied.txt")
                    .exists()
            );
            assert!(!target.join(WORKING_DIRECTORY).join("denied.txt").exists());
            assert_eq!(
                reported_permissions(&client, session_id(&finished)).await,
                permission_settings(axes)
            );
        },
    );
}

#[test]
fn delegated_ask_waits_for_requester_and_replays_after_disconnect() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let target = files.path().join("existing-B");
    let data = files.path().join("B-data");
    fs::create_dir_all(target.join(WORKING_DIRECTORY)).unwrap();
    fs::create_dir(&data).unwrap();
    let request = policy_task_request(&target, ASK_TASK);
    let id = uuid::Uuid::new_v4().to_string();
    let model = Router::new().route("/v1/chat/completions", post(ask_model_reply));

    run_on_core(
        &target,
        &data,
        SessionStore::from_data_dir(&data),
        PermissionAxes::new(SandboxMode::ReadOnly, ApprovalPolicy::Never),
        model,
        async |client, _| {
            client.host_task_submit(&id, &request).await.unwrap();
            let running = wait_started(&client, &id).await;
            assert_eq!(running.status, HostTaskStatus::Running, "{running:?}");
            let session = session_id(&running);
            let pending = wait_pending_task_interaction(&client, &id).await;

            let mut desktop = Socket::connect_computer_use(&client, session, true).await;
            let preview = desktop
                .receive("the Host task desktop preview", |record| match record {
                    RpcOutputRecord::Event(event)
                        if event["type"] == EVENT_COMPUTER_USE_PREVIEW =>
                    {
                        Some(event)
                    }
                    _ => None,
                })
                .await;
            assert_eq!(preview["sessionId"], session);
            assert_eq!(preview["preview"], Value::Null);
            let status = desktop
                .desktop_control(ComputerUseControlRequest::Status {
                    id: "task-desktop-status".to_owned(),
                })
                .await;
            assert!(status.success, "{status:?}");
            assert_eq!(
                status.data,
                Some(json!({"session": null, "restrictedBySharing": false})),
            );
            let stop = desktop
                .desktop_control(ComputerUseControlRequest::Stop {
                    id: "task-desktop-stop".to_owned(),
                })
                .await;
            assert!(stop.success, "{stop:?}");
            assert_eq!(stop.data, Some(json!({"stopped": false})));
            desktop
                .send(RpcInputRecord::Command(RpcCommand::Prompt {
                    id: Some("protected-task-prompt".to_owned()),
                    message: "A WebSocket must not be able to prompt this task".to_owned(),
                    images: Vec::new(),
                    streaming_behavior: None,
                    intent: None,
                }))
                .await;
            let prompt = desktop
                .receive(
                    "the prohibited Host task prompt reply",
                    |record| match record {
                        RpcOutputRecord::Response(response)
                            if response.id.as_deref() == Some("protected-task-prompt") =>
                        {
                            Some(response)
                        }
                        _ => None,
                    },
                )
                .await;
            assert!(!prompt.success, "{prompt:?}");
            assert!(prompt.error.unwrap().contains("belongs to a Host task"));
            desktop.disconnect().await;

            let mut socket = Socket::connect(&client, session).await;
            assert_eq!(socket.interaction().await, pending);
            let plain = socket
                .desktop_control(ComputerUseControlRequest::Status {
                    id: "task-plain-desktop-status".to_owned(),
                })
                .await;
            assert!(!plain.success, "{plain:?}");
            assert!(plain.error.unwrap().contains("opted-in owner"));
            socket.disconnect().await;
            let observed = client.observe_host_task(&id).await.unwrap();
            assert_eq!(observed.record.status, HostTaskStatus::Running);
            assert_eq!(
                observed.interactions.as_slice(),
                std::slice::from_ref(&pending)
            );
            let mut socket = Socket::connect(&client, session).await;
            let replayed = socket.interaction().await;
            assert_eq!(replayed, pending);

            for (index, (prompt, answer, _)) in QUESTIONS.into_iter().enumerate() {
                let question = if index == 0 {
                    replayed.clone()
                } else {
                    socket.interaction().await
                };
                assert!(!question.deferred);
                assert_eq!(
                    question.kind,
                    InteractionKind::ask(vec![AskQuestion::with_choices(
                        prompt,
                        &[answer.to_owned()]
                    )])
                );
                let reply = socket
                    .reply(
                        &format!("answer-question-{index}"),
                        question.id,
                        InteractionResponse::Answer(answer.to_owned()),
                        None,
                    )
                    .await;
                assert!(reply.success, "{reply:?}");
            }
            let finished = wait_terminal(&client, &id).await;
            assert_eq!(finished.status, HostTaskStatus::Completed, "{finished:?}");
            assert_eq!(finished.result.as_deref(), Some(RESULT));
            let mut review = Socket::connect_computer_use(&client, session, true).await;
            let status = review
                .desktop_control(ComputerUseControlRequest::Status {
                    id: "task-review-desktop-status".to_owned(),
                })
                .await;
            assert!(!status.success, "{status:?}");
            assert!(status.error.unwrap().contains("opted-in owner"));
            review.disconnect().await;
            assert!(
                client
                    .observe_host_task(&id)
                    .await
                    .unwrap()
                    .interactions
                    .is_empty()
            );
        },
    );
}

#[test]
fn directory_task_runs_in_place_without_copy_or_review() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let target = files.path().join("selected directory");
    let startup = files.path().join("startup");
    let data = files.path().join("core-data");
    fs::create_dir_all(target.join(".vanora")).unwrap();
    fs::create_dir(&startup).unwrap();
    fs::create_dir(&data).unwrap();
    fs::write(target.join("input.txt"), INPUT).unwrap();
    fs::write(
        target.join(".vanora/permissions.json"),
        r#"{"deny":["Write(result.txt)"]}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        // A legacy walk rejects links. An in-place task does not inspect or
        // copy this tree just because it was selected for execution.
        std::os::unix::fs::symlink(&startup, target.join("untouched-link")).unwrap();
        assert!(host_task_files::inspect(&target).is_err());
    }
    let directory = canonical_directory_text(&target);
    let request = execution_request(
        HostTaskExecution::Directory {
            path: directory.clone(),
        },
        TASK,
    );
    assert!(!request.trust_workspace);
    let id = uuid::Uuid::new_v4().to_string();
    let calls = Arc::new(AtomicUsize::new(0));
    let model = Router::new()
        .route("/v1/chat/completions", post(direct_model_reply))
        .with_state(calls.clone());
    let axes = PermissionAxes::new(SandboxMode::DangerFullAccess, ApprovalPolicy::Never);
    let sessions = SessionStore::from_data_dir(&data);
    let finished = run_on_core(
        &startup,
        &data,
        sessions.clone(),
        axes,
        model.clone(),
        async |client, _| {
            // A stored trust preference is not an implicit grant to the task.
            client
                .set_host_workspace_trust(&directory, true)
                .await
                .unwrap();
            let queued = client.host_task_submit(&id, &request).await.unwrap();
            assert_eq!(queued.checkout, directory);
            let finished = wait_terminal(&client, &id).await;
            assert_eq!(finished.status, HostTaskStatus::Completed, "{finished:?}");
            assert_eq!(finished.result.as_deref(), Some(RESULT));
            assert_eq!(finished.workspace, directory);
            assert_eq!(
                finished.working_directory.as_deref(),
                Some(directory.as_str())
            );
            assert!(finished.observed_version.is_none());
            assert!(finished.request.version.is_none());
            assert!(!finished.changes_available);
            assert!(!target.join(".vanora/host-tasks").exists());
            assert!(!startup.join("result.txt").exists());
            if cfg!(any(windows, target_os = "macos")) {
                assert!(!target.join("result.txt").exists());
            } else {
                assert_eq!(
                    fs::read_to_string(target.join("result.txt")).unwrap(),
                    WRITTEN
                );
            }
            assert_status(client.host_task_changes(&id).await.unwrap_err(), 404);
            assert_status(
                client
                    .host_task_source_code(session_id(&finished))
                    .await
                    .unwrap_err(),
                403,
            );
            let status = client
                .session_workspace(session_id(&finished))
                .await
                .unwrap();
            assert_eq!(status.path, directory);
            assert_eq!(status.trusted, Some(false));
            let expected_mode = if cfg!(any(windows, target_os = "macos")) {
                SandboxMode::ReadOnly
            } else {
                SandboxMode::WorkspaceWrite
            };
            assert_eq!(
                reported_permissions(&client, session_id(&finished)).await,
                permission_settings(PermissionAxes::new(expected_mode, ApprovalPolicy::Never))
            );
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            finished
        },
    );
    let history = sessions
        .load(session_id(&finished).parse().unwrap())
        .unwrap();
    assert_eq!(
        history.cwd(),
        Some(target.canonicalize().unwrap().as_path())
    );
    // A completed record can still be inspected after the approved location
    // has moved, but reattaching must not open a new/replacement workspace.
    let moved = files.path().join("moved-project");
    fs::rename(&target, &moved).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&moved, &target).unwrap();
    run_on_core(&startup, &data, sessions, axes, model, async |client, _| {
        let retry = client.host_task_submit(&id, &request).await.unwrap();
        assert_eq!(retry.session_id, finished.session_id);
        assert_eq!(retry.status, HostTaskStatus::Completed);
        assert_status(
            client
                .session_snapshot(session_id(&retry))
                .await
                .unwrap_err(),
            503,
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    });
}

async fn direct_model_reply(
    State(calls): State<Arc<AtomicUsize>>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let step = calls.fetch_add(1, Ordering::SeqCst);
    let messages = request["messages"].as_array().unwrap();
    assert!(messages.iter().any(|message| {
        message["role"] == "system"
            && message["content"]
                .to_string()
                .contains("Changes here are made in place")
    }));
    if let Some(tool) = messages
        .iter()
        .find(|message| message["tool_call_id"] == "direct_write")
    {
        let content = tool["content"].to_string();
        if cfg!(any(windows, target_os = "macos")) {
            assert!(
                content.contains("read-only sandbox denies file writes"),
                "{tool:?}"
            );
        } else {
            assert!(content.contains("Successfully wrote"), "{tool:?}");
        }
        model_sse(
            step,
            json!({"role": "assistant", "content": RESULT}),
            "stop",
        )
    } else {
        model_sse(
            step,
            tool_call(
                "direct_write",
                "write",
                json!({"path": "result.txt", "content": WRITTEN}),
            ),
            "tool_calls",
        )
    }
}

#[test]
fn temporary_task_starts_empty_and_retains_one_directory_across_retry() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let startup = files.path().join("startup");
    let data = files.path().join("core-data");
    fs::create_dir(&startup).unwrap();
    fs::write(startup.join("do-not-copy.txt"), INPUT).unwrap();
    fs::create_dir(&data).unwrap();
    let request = execution_request(
        HostTaskExecution::Temporary,
        "Check that the workspace is empty.",
    );
    let id = uuid::Uuid::new_v4().to_string();
    let calls = Arc::new(AtomicUsize::new(0));
    let model = Router::new()
        .route("/v1/chat/completions", post(temporary_model_reply))
        .with_state(calls.clone());
    let axes = PermissionAxes::new(SandboxMode::ReadOnly, ApprovalPolicy::Never);
    let sessions = SessionStore::from_data_dir(&data);
    let finished = run_on_core(
        &startup,
        &data,
        sessions.clone(),
        axes,
        model.clone(),
        async |client, _| {
            let (first, duplicate) = tokio::join!(
                client.host_task_submit(&id, &request),
                client.host_task_submit(&id, &request),
            );
            assert_eq!(first.unwrap().id, duplicate.unwrap().id);
            let finished = wait_terminal(&client, &id).await;
            assert_eq!(finished.status, HostTaskStatus::Completed, "{finished:?}");
            assert_eq!(finished.result.as_deref(), Some(RESULT));
            assert!(finished.workspace.is_empty());
            assert!(finished.observed_version.is_none());
            assert!(!finished.changes_available);
            let cwd = Path::new(finished.working_directory.as_deref().unwrap());
            assert_eq!(cwd, Path::new(&finished.checkout));
            assert_eq!(canonical_directory_text(cwd), finished.checkout);
            assert!(!cwd.starts_with(Path::new(&canonical_directory_text(&startup))));
            assert!(!cwd.starts_with(Path::new(&canonical_directory_text(&data))));
            assert!(cwd.file_name().unwrap().to_string_lossy().contains(&id));
            assert!(!cwd.join("do-not-copy.txt").exists());
            let mut changed = request.clone();
            changed.execution = Some(HostTaskExecution::Directory {
                path: canonical_directory_text(&startup),
            });
            assert_status(
                client.host_task_submit(&id, &changed).await.unwrap_err(),
                409,
            );
            finished
        },
    );
    let cwd = Path::new(&finished.checkout);
    assert!(cwd.is_dir());
    run_on_core(&startup, &data, sessions, axes, model, async |client, _| {
        let replay = client.host_task_submit(&id, &request).await.unwrap();
        assert_eq!(replay.status, HostTaskStatus::Completed);
        assert_eq!(replay.working_directory, finished.working_directory);
        assert_eq!(replay.session_id, finished.session_id);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        client.session_snapshot(session_id(&replay)).await.unwrap();
    });
    // Clean up only this test's Core-owned scratch directory.
    fs::remove_dir_all(cwd).unwrap();
}

async fn temporary_model_reply(
    State(calls): State<Arc<AtomicUsize>>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let step = calls.fetch_add(1, Ordering::SeqCst);
    let messages = request["messages"].as_array().unwrap();
    if let Some(tool) = messages
        .iter()
        .find(|message| message["tool_call_id"] == "empty_listing")
    {
        assert_eq!(tool["content"], "(empty directory)");
        model_sse(
            step,
            json!({"role": "assistant", "content": RESULT}),
            "stop",
        )
    } else {
        model_sse(
            step,
            tool_call("empty_listing", "ls", json!({"path": "."})),
            "tool_calls",
        )
    }
}

#[test]
fn direct_task_rejects_invalid_and_stale_targets() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let startup = files.path().join("startup");
    let target = files.path().join("selected");
    let data = files.path().join("core-data");
    fs::create_dir(&data).unwrap();
    fs::create_dir(&target).unwrap();
    fs::create_dir_all(startup.join(".vanora")).unwrap();
    fs::write(startup.join("a-file"), INPUT).unwrap();
    let directory = canonical_directory_text(&target);
    let startup_directory = canonical_directory_text(&startup);
    let request = execution_request(
        HostTaskExecution::Directory {
            path: directory.clone(),
        },
        ASK_TASK,
    );
    let model = Router::new().route("/v1/chat/completions", post(ask_model_reply));
    run_on_core(
        &startup,
        &data,
        SessionStore::from_data_dir(&data),
        PermissionAxes::new(SandboxMode::ReadOnly, ApprovalPolicy::Never),
        model,
        async |client, _| {
            let startup_path = Path::new(&startup_directory);
            for invalid in [
                "relative".to_owned(),
                startup_path.join("missing").to_str().unwrap().to_owned(),
                canonical_directory_text(&startup.join(".vanora")),
                canonical_directory_text(&data),
                startup_path.join("a-file").to_str().unwrap().to_owned(),
                startup_path
                    .ancestors()
                    .last()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned(),
            ] {
                let mut invalid_request = request.clone();
                invalid_request.execution = Some(HostTaskExecution::Directory { path: invalid });
                assert_status(
                    client
                        .host_task_submit(&uuid::Uuid::new_v4().to_string(), &invalid_request)
                        .await
                        .unwrap_err(),
                    400,
                );
            }
            #[cfg(unix)]
            {
                let linked = files.path().join("linked-control-metadata");
                fs::create_dir(&linked).unwrap();
                std::os::unix::fs::symlink(startup.join(".vanora"), linked.join(".vanora"))
                    .unwrap();
                let invalid = execution_request(
                    HostTaskExecution::Directory {
                        path: canonical_directory_text(&linked),
                    },
                    TASK,
                );
                assert_status(
                    client
                        .host_task_submit(&uuid::Uuid::new_v4().to_string(), &invalid)
                        .await
                        .unwrap_err(),
                    400,
                );
            }
            let legacy = policy_task_request(&startup, TASK);
            for mixed in [
                HostTaskRequest {
                    workspace: legacy.workspace,
                    ..request.clone()
                },
                HostTaskRequest {
                    working_directory: WORKING_DIRECTORY.to_owned(),
                    ..request.clone()
                },
                HostTaskRequest {
                    version: legacy.version,
                    ..request.clone()
                },
                HostTaskRequest {
                    legacy_snapshot: Some(json!({})),
                    ..request.clone()
                },
            ] {
                let error = client
                    .host_task_submit(&uuid::Uuid::new_v4().to_string(), &mixed)
                    .await
                    .unwrap_err();
                assert!(format!("{error:#}").contains("legacy workspace or version"));
            }
            let occupying = execution_request(
                HostTaskExecution::Directory {
                    path: startup_directory.clone(),
                },
                ASK_TASK,
            );
            let busy = [(); 2].map(|()| uuid::Uuid::new_v4().to_string());
            for id in &busy {
                client.host_task_submit(id, &occupying).await.unwrap();
                assert_eq!(
                    wait_started(&client, id).await.status,
                    HostTaskStatus::Running
                );
                wait_pending_task_interaction(&client, id).await;
            }
            let id = uuid::Uuid::new_v4().to_string();
            assert_eq!(
                client.host_task_submit(&id, &request).await.unwrap().status,
                HostTaskStatus::Queued
            );
            let moved = target.with_file_name("original-queued-directory");
            fs::rename(&target, moved).unwrap();
            fs::create_dir(&target).unwrap();
            client.cancel_host_task(&busy[0]).await.unwrap();
            let failed = wait_terminal(&client, &id).await;
            assert_eq!(failed.status, HostTaskStatus::Failed, "{failed:?}");
            assert!(failed.session_id.is_none());
            assert!(failed.started_at_ms.is_none());
            assert!(
                failed
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("directory changed")
            );
            assert_eq!(
                client.host_task_submit(&id, &request).await.unwrap().status,
                HostTaskStatus::Failed
            );
            fs::remove_dir(&target).unwrap();
            assert_status(
                client
                    .host_task_submit(&uuid::Uuid::new_v4().to_string(), &request)
                    .await
                    .unwrap_err(),
                400,
            );
            client.cancel_host_task(&busy[1]).await.unwrap();
            for id in busy {
                assert_eq!(
                    wait_terminal(&client, &id).await.status,
                    HostTaskStatus::Cancelled
                );
            }
        },
    );
}

fn execution_request(execution: HostTaskExecution, task: &str) -> HostTaskRequest {
    // A new client need not send otherwise unused legacy fields or trust.
    serde_json::from_value(json!({
        "sourceSessionId": SessionId::new().to_string(),
        "sourceHost": "source-A",
        "task": task,
        "execution": execution,
    }))
    .unwrap()
}

fn canonical_directory_text(path: &Path) -> String {
    vanora_core::workspace_trust::resolve_workspace(path)
        .unwrap()
        .into_os_string()
        .into_string()
        .unwrap()
}

fn policy_task_request(target: &Path, task: &str) -> HostTaskRequest {
    let workspace = vanora_core::workspace_trust::resolve_workspace(target).unwrap();
    HostTaskRequest {
        source_session_id: SessionId::new().to_string(),
        source_host: "source-A".to_owned(),
        workspace: workspace.to_str().unwrap().to_owned(),
        task: task.to_owned(),
        working_directory: WORKING_DIRECTORY.to_owned(),
        execution: None,
        version: Some(host_task_files::inspect(target).unwrap()),
        trust_workspace: false,
        legacy_snapshot: None,
    }
}

fn permission_settings(axes: PermissionAxes) -> PermissionSettings {
    PermissionSettings {
        sandbox_mode: match axes.sandbox_mode {
            SandboxMode::ReadOnly => vanora_protocol::SandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite => vanora_protocol::SandboxMode::WorkspaceWrite,
            SandboxMode::DangerFullAccess => vanora_protocol::SandboxMode::DangerFullAccess,
        },
        approval_policy: axes.approval.into(),
        auto_review: axes.auto_review,
    }
}

async fn reported_permissions(client: &RemoteServerClient, session: &str) -> PermissionSettings {
    let (mut writer, mut reader) = client.connect_session(session).await.unwrap().into_parts();
    let id = "report-task-state";
    writer
        .send_record(RpcInputRecord::Command(RpcCommand::GetState {
            id: Some(id.to_owned()),
        }))
        .await
        .unwrap();
    timeout(WAIT, async {
        while let Some(record) = reader.receive_record().await.unwrap() {
            if let RpcOutputRecord::Response(response) = record
                && response.id.as_deref() == Some(id)
            {
                assert!(response.success, "{response:?}");
                let data = response.data.expect("task state");
                return serde_json::from_value(data["permission"].clone()).unwrap();
            }
        }
        panic!("session closed before reporting task state");
    })
    .await
    .expect("timed out awaiting reported task policy")
}

fn run_on_core<R>(
    target: &Path,
    data: &Path,
    sessions: SessionStore,
    axes: PermissionAxes,
    model: Router,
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
            tokio::spawn(async move { axum::serve(listener, model).await.unwrap() });
            let mut config = test_config(target, MODEL, ThinkingSelection::Unspecified);
            config.provider = "deepseek".parse().unwrap();
            config.api = Some(ProviderApi::OpenAiCompletions);
            config.base_url = Some(model_url.clone());
            config.base_url_override = Some(model_url);
            config.agent_user_dir = data.join("agents");
            config.sandbox_mode = Some(axes.sandbox_mode);
            config.approval_policy = Some(axes.approval);
            config.auto_review = Some(axes.auto_review);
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

async fn wait_pending_task_interaction(
    client: &RemoteServerClient,
    id: &str,
) -> InteractionRequestMessage {
    timeout(WAIT, async {
        loop {
            let observed = client.observe_host_task(id).await.unwrap();
            assert_eq!(observed.record.status, HostTaskStatus::Running);
            if let [request] = observed.interactions.as_slice() {
                break request.clone();
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out awaiting a Host task interaction")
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
    State((calls, original_input, exercise_sandbox)): State<(
        Arc<AtomicUsize>,
        std::path::PathBuf,
        bool,
    )>,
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
        if !exercise_sandbox {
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

async fn native_model_reply(Json(request): Json<Value>) -> impl IntoResponse {
    let messages = request["messages"].as_array().unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == NATIVE_TASK)
    );
    if let Some(tool) = messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "native_shell")
    {
        assert!(
            tool["content"]
                .to_string()
                .contains("delegated-shell-finished"),
            "{tool:?}"
        );
        model_sse(1, json!({ "role": "assistant", "content": RESULT }), "stop")
    } else {
        model_sse(
            0,
            tool_call("native_shell", "bash", json!({ "command": NATIVE_COMMAND })),
            "tool_calls",
        )
    }
}

fn escalation_input(path: &str) -> Value {
    json!({
        "command": format!("echo approved > {path}; echo {ESCALATION_OUTPUT}"),
        "sandboxPermissions": "require_escalated",
        "justification": "Exercise a one-time sandbox exception in the test workspace.",
    })
}

async fn escalation_model_reply(
    State(sandbox_ready): State<bool>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let messages = request["messages"].as_array().unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == ESCALATION_TASK)
    );
    let results = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect::<Vec<_>>();
    if let Some(first) = results.first() {
        let content = first["content"].to_string();
        if cfg!(any(windows, target_os = "macos")) {
            assert!(content.contains(ESCALATION_OUTPUT), "{content}");
        } else if !sandbox_ready {
            assert!(
                content.contains("refusing unconfined commands"),
                "{content}"
            );
            return model_sse(1, json!({ "role": "assistant", "content": RESULT }), "stop");
        } else {
            assert!(content.contains("user denied permission"), "{content}");
        }
    }
    let step = results.len();
    if let Some((path, _)) = ESCALATION_CASES.get(step) {
        model_sse(
            step,
            tool_call(
                &format!("escalation_{step}"),
                "bash",
                escalation_input(path),
            ),
            "tool_calls",
        )
    } else {
        assert_eq!(step, ESCALATION_CASES.len());
        assert!(
            results[1]["content"]
                .to_string()
                .contains(ESCALATION_OUTPUT)
        );
        model_sse(
            step,
            json!({ "role": "assistant", "content": RESULT }),
            "stop",
        )
    }
}

async fn ask_model_reply(Json(request): Json<Value>) -> impl IntoResponse {
    let messages = request["messages"].as_array().unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == ASK_TASK)
    );
    let ask = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "ask")
        .unwrap();
    assert_eq!(
        ask["function"]["parameters"]["properties"]["blocking"]["default"],
        true
    );
    let answered = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect::<Vec<_>>();
    for (message, (question, answer, _)) in answered.iter().zip(QUESTIONS) {
        assert_eq!(
            message["content"],
            format!("The user answered:\n- {question} → {answer}")
        );
    }
    let step = answered.len();
    if let Some((question, answer, blocking)) = QUESTIONS.get(step) {
        let mut input = json!({
            "questions": [{ "question": question, "options": [{ "label": answer }] }]
        });
        if let Some(blocking) = blocking {
            input["blocking"] = json!(blocking);
        }
        model_sse(
            step,
            tool_call(&format!("host_question_{step}"), "ask", input),
            "tool_calls",
        )
    } else {
        assert_eq!(step, QUESTIONS.len());
        model_sse(
            step,
            json!({ "role": "assistant", "content": RESULT }),
            "stop",
        )
    }
}

async fn read_only_model_reply(Json(request): Json<Value>) -> impl IntoResponse {
    let messages = request["messages"].as_array().unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == READ_ONLY_TASK)
    );
    if let Some(tool) = messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "denied_write")
    {
        assert!(
            tool["content"]
                .to_string()
                .contains("read-only sandbox denies file writes"),
            "{tool:?}"
        );
        model_sse(1, json!({ "role": "assistant", "content": RESULT }), "stop")
    } else {
        model_sse(
            0,
            tool_call(
                "denied_write",
                "write",
                json!({ "path": "denied.txt", "content": WRITTEN }),
            ),
            "tool_calls",
        )
    }
}

#[test]
fn code_discovery_is_host_authenticated_and_scoped_to_the_selected_directory() {
    let files = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let source = files.path().join("source code");
    let startup = files.path().join("startup");
    let data = files.path().join("core-data");
    for path in [&source, &startup, &data] {
        fs::create_dir(path).unwrap();
    }
    fs::write(source.join("app.rs"), "fn main() {}\n").unwrap();
    let work = canonical_directory_text(&source);
    let sessions = SessionStore::from_data_dir(&data);
    run_on_core(
        &startup,
        &data,
        sessions.clone(),
        PermissionAxes::new(SandboxMode::ReadOnly, ApprovalPolicy::Never),
        Router::new(),
        async |client, url| {
            let roots = client.host_task_directory_roots().await.unwrap();
            let root = Path::new(&work).ancestors().last().unwrap();
            assert!(roots.iter().any(|entry| Path::new(&entry.path) == root));
            #[cfg(unix)]
            assert_eq!(roots.len(), 1);
            let listing = client
                .host_task_directory(root.to_str().unwrap(), None)
                .await
                .unwrap();
            assert_eq!(Path::new(&listing.workspace.path), root);

            let origin = client.create_workspace_session(&work).await.unwrap();
            let startup_session = client.create_session().await.unwrap();
            let probe = client.host_task_source_code(&origin).await.unwrap();
            assert_eq!(probe.presence, HostTaskCodePresence::Present);
            assert_eq!(
                probe,
                client.host_task_destination_code(&work).await.unwrap()
            );
            assert!(!sessions.session_path(origin.parse().unwrap()).exists());
            let startup_probe = client
                .host_task_source_code(&startup_session)
                .await
                .unwrap();
            assert_eq!(startup_probe.presence, HostTaskCodePresence::Absent);
            assert!(startup_probe.fingerprint.is_none());
            assert_status(
                client
                    .host_task_destination_code("relative/path")
                    .await
                    .unwrap_err(),
                400,
            );

            let grant = client
                .create_session_grant(&origin, RemoteGrantPermission::Full)
                .await
                .unwrap();
            for token in ["not-a-valid-host-token".to_owned(), grant.bearer_token] {
                let guest = RemoteServerClient::new(&url, token).unwrap();
                assert_status(guest.host_task_directory_roots().await.unwrap_err(), 401);
                assert_status(
                    guest.host_task_directory(&work, None).await.unwrap_err(),
                    401,
                );
                assert_status(
                    guest.host_task_destination_code(&work).await.unwrap_err(),
                    401,
                );
                assert_status(guest.host_task_source_code(&origin).await.unwrap_err(), 401);
                let request = execution_request(HostTaskExecution::Temporary, TASK);
                assert_status(
                    guest
                        .host_task_submit(&uuid::Uuid::new_v4().to_string(), &request)
                        .await
                        .unwrap_err(),
                    401,
                );
            }
            #[cfg(unix)]
            {
                // The source probe must inspect its recorded directory, not
                // follow a replacement link to another directory.
                fs::rename(&source, files.path().join("moved-source")).unwrap();
                std::os::unix::fs::symlink(&startup, &source).unwrap();
                assert_eq!(
                    client
                        .host_task_source_code(&origin)
                        .await
                        .unwrap()
                        .presence,
                    HostTaskCodePresence::Unknown
                );
            }
        },
    );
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
        PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
        Router::new(),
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
