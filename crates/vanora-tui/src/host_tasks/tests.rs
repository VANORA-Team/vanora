use super::*;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    net::TcpListener,
};
use vanora_protocol::host_task::HostTaskFile;

#[test]
fn a_short_host_task_picker_keeps_the_selected_destination_visible() {
    crate::widgets::init_test_theme();
    let temporary = tempfile::tempdir().unwrap();
    let draft = Draft {
        id: "task".to_owned(),
        origin: Origin {
            host: "local".to_owned(),
            session: "session".to_owned(),
            source: Source::Local(temporary.path().to_owned()),
        },
        target: None,
        reason: None,
        task: "build".to_owned(),
        working_directory: String::new(),
        requester: None,
    };
    let targets = (0..10)
        .map(|index| Target {
            host: "host".to_owned(),
            workspace: format!("/workspace-{index}"),
            purpose: None,
        })
        .collect();
    let mut app = App::new("test-provider", None, "test-model", String::new(), None);
    app.host_tasks.panel = Some(Panel::Targets {
        draft,
        targets,
        selected: 9,
    });
    let rows = render(&app, 64, 4);
    assert_eq!(crate::line_text(&rows[3]), "› host · /workspace-9");
}

#[test]
fn checkout_preview_uses_the_target_hosts_path_syntax() {
    assert_eq!(
        checkout_path(r"C:\Work\test", "task"),
        r"C:\Work\test\.vanora\host-tasks\task\checkout"
    );
    assert_eq!(
        checkout_path(r"\\host\share\", "task"),
        r"\\host\share\.vanora\host-tasks\task\checkout"
    );
    assert_eq!(
        checkout_path("/", "task"),
        "/.vanora/host-tasks/task/checkout"
    );
    assert_eq!(
        checkout_path(r"/projects/a\", "task"),
        r"/projects/a\/.vanora/host-tasks/task/checkout"
    );
}

#[test]
fn task_changes_are_downloaded_as_review_files_without_overwriting() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let output = temporary.path().join("review");
    let modified = b"new contents\0\n";
    let file = HostTaskFile {
        bytes: modified.len() as u64,
        sha256: host_task_files::digest(modified),
    };
    let changes = [
        HostTaskFileChange {
            path: "../outside".to_owned(),
            before: None,
            after: Some(file.clone()),
            content_base64: Some(STANDARD.encode(modified)),
        },
        HostTaskFileChange {
            path: "modules/proj/removed".to_owned(),
            before: Some(file),
            after: None,
            content_base64: None,
        },
    ];
    assert_eq!(write_changes(&output, &changes)?, output);
    assert_eq!(std::fs::read(output.join("00000.content"))?, modified);
    assert!(!temporary.path().join("outside").exists());
    let manifest: serde_json::Value =
        serde_json::from_reader(File::open(output.join("manifest.json"))?)?;
    assert_eq!(manifest[0]["path"], "../outside");
    assert_eq!(manifest[0]["contentFile"], "00000.content");
    assert!(manifest[1]["contentFile"].is_null());
    assert!(manifest[1]["after"].is_null());
    assert!(write_changes(&output, &changes[..1]).is_err());
    assert_eq!(std::fs::read(output.join("00000.content"))?, modified);

    let mut invalid = changes[0].clone();
    invalid.content_base64 = Some(STANDARD.encode(b"bad"));
    let invalid_output = temporary.path().join("invalid");
    assert!(write_changes(&invalid_output, &[invalid]).is_err());
    assert!(!invalid_output.exists());
    Ok(())
}

#[test]
fn approved_version_is_durable_and_proposal_replay_is_exact() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let location = temporary.path().join("origin").join("request");
    let origin = uuid::Uuid::new_v4().to_string();
    let replay_id = replay_task_id(&origin, 154);
    let version = HostTaskVersion {
        sha256: host_task_files::digest(b"prepared code"),
        files: 1,
        bytes: 13,
    };
    let draft = Draft {
        id: replay_id.clone(),
        origin: Origin {
            host: "local".to_owned(),
            session: origin.clone(),
            source: Source::Local(temporary.path().to_owned()),
        },
        target: None,
        reason: Some("Windows packaging".to_owned()),
        task: "build".to_owned(),
        working_directory: "packages/app".to_owned(),
        requester: None,
    };
    let version_source = HostTaskVersionSource::Expected {
        version: version.clone(),
    };
    let receipt = Receipt {
        id: replay_id.clone(),
        target_host: "build".to_owned(),
        version_source: Some(version_source.clone()),
        reason: draft.reason.clone(),
        request: HostTaskRequest {
            source_session_id: origin.clone(),
            source_host: "local".to_owned(),
            workspace: "/projects/demo".to_owned(),
            task: draft.task.clone(),
            working_directory: draft.working_directory.clone(),
            execution: None,
            version: Some(version.clone()),
            trust_workspace: false,
            legacy_snapshot: None,
        },
        model_requested: true,
        delivered: false,
    };
    assert!(read_receipt(&location, &origin, &replay_id)?.is_none());
    save_receipt(&location, &receipt)?;
    save_receipt(&location, &receipt)?;
    let mut changed = receipt.clone();
    changed.request.version = None;
    assert!(save_receipt(&location, &changed).is_err());
    let recovered = read_receipt(&location, &origin, &replay_id)?
        .context("recover the previously approved remote proposal")?;
    assert_eq!(recovered.request.version, Some(version));
    assert!(recovered.matches_proposal(&draft, "build", "/projects/demo", &version_source));
    assert!(!recovered.matches_proposal(
        &draft,
        "build",
        "/projects/demo",
        &HostTaskVersionSource::DestinationWorkspace,
    ));
    let mut changed_draft = draft;
    changed_draft.working_directory = "packages/other".to_owned();
    assert!(!recovered.matches_proposal(
        &changed_draft,
        "build",
        "/projects/demo",
        &version_source,
    ));
    assert_ne!(replay_task_id(&origin, 155), replay_id);
    let other_origin = uuid::Uuid::new_v4().to_string();
    assert_ne!(replay_task_id(&other_origin, 154), replay_id);
    assert!(read_receipt(&location, &other_origin, &replay_id).is_err());
    Ok(())
}

#[test]
fn historical_receipts_remain_visible_without_resubmitting_input() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let session = uuid::Uuid::new_v4().to_string();
    let id = uuid::Uuid::new_v4().to_string();
    let old = serde_json::json!({
        "id": id,
        "target_host": "old-host",
        "request": {
            "sourceSessionId": session,
            "sourceHost": "local",
            "workspace": "/workspace",
            "task": "build",
            "snapshot": {"repositories": []},
            "inputBytes": 100,
            "inputSha256": "historical-hash",
            "trustSnapshot": false,
        },
        "source_ticket": "old-ticket",
        "model_requested": false,
    });
    write_new(temporary.path(), "receipt.json", &serde_json::to_vec(&old)?)?;
    let receipt = read_receipt(temporary.path(), &session, &id)?.context("historical receipt")?;
    let row = TaskRow {
        host: receipt.target_host.clone(),
        record: None,
        receipt: Some(receipt),
        error: None,
    };
    assert_eq!(row.request().task, "build");
    assert!(row.request().legacy_snapshot.is_some());
    assert!(!row.can_retry());
    Ok(())
}

#[test]
fn recovery_requires_explicit_retry_after_an_uncertain_result_delivery() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let first = claim_delivery(directory.path(), true)?.context("first delivery claim")?;
    assert!(claim_delivery(directory.path(), false)?.is_none());
    drop(first);
    assert!(claim_delivery(directory.path(), true)?.is_none());
    let explicit = claim_delivery(directory.path(), false)?.context("explicit recovery claim")?;
    write_new(directory.path(), "model-result.delivered", b"")?;
    drop(explicit);
    assert!(claim_delivery(directory.path(), false)?.is_none());
    Ok(())
}

#[tokio::test]
async fn offline_receipt_observes_completed_task_without_forwarding_it() -> Result<()> {
    let row = recovered_row();
    let completed = task_record(&row, HostTaskStatus::Completed);
    let updates = observe(
        row,
        [
            ("503 Service Unavailable", String::new()),
            ("200 OK", serde_json::to_string(&completed)?),
        ],
    )
    .await?;
    let [(row, observation, _)] = updates.as_slice() else {
        anyhow::bail!("expected one update when the Host is back online");
    };
    assert_eq!(*observation, Observation::RecoveredCompletion);
    assert_eq!(row.status(), "completed");
    assert!(row.error.is_none());
    assert!(!row.can_retry());
    Ok(())
}

#[tokio::test]
async fn missing_task_receipt_keeps_explicit_retry() -> Result<()> {
    let updates = observe(recovered_row(), [("404 Not Found", String::new())]).await?;
    let [(row, observation, _)] = updates.as_slice() else {
        anyhow::bail!("expected one update confirming the task is absent");
    };
    assert_eq!(*observation, Observation::Missing);
    assert!(row.can_retry());
    assert!(
        row.error
            .as_deref()
            .is_some_and(|error| error.contains("404"))
    );
    Ok(())
}

#[tokio::test]
async fn recovered_running_task_keeps_live_completion_delivery() -> Result<()> {
    let row = recovered_row();
    let running = serde_json::to_string(&task_record(&row, HostTaskStatus::Running))?;
    let completed = serde_json::to_string(&task_record(&row, HostTaskStatus::Completed))?;
    let updates = observe(row, [("200 OK", running), ("200 OK", completed)]).await?;
    let [
        (running, Observation::Progress, _),
        (completed, Observation::LiveCompletion, _),
    ] = updates.as_slice()
    else {
        anyhow::bail!("expected the active run followed by its live completion");
    };
    assert_eq!(running.status(), "running");
    assert_eq!(completed.status(), "completed");
    Ok(())
}

#[tokio::test]
async fn pending_interactions_change_without_updating_the_task_record() -> Result<()> {
    let mut row = recovered_row();
    let record = task_record(&row, HostTaskStatus::Running);
    row.record = Some(record.clone());
    row.error = None;
    let pending = vec![InteractionRequestMessage {
        message_type: vanora_protocol::InteractionRequestType::Request,
        id: 1,
        kind: InteractionKind::Question {
            question: "Which target?".to_owned(),
            choices: vec!["debug".to_owned(), "release".to_owned()],
            questions: Vec::new(),
        },
        deferred: false,
    }];
    let waiting = serde_json::to_string(&HostTaskObservation {
        record: record.clone(),
        interactions: pending.clone(),
    })?;
    let running = serde_json::to_string(&record)?;
    let completed = serde_json::to_string(&task_record(&row, HostTaskStatus::Completed))?;
    let updates = observe(
        row,
        [
            ("200 OK", running.clone()),
            ("200 OK", waiting.clone()),
            ("200 OK", waiting.clone()),
            ("503 Service Unavailable", String::new()),
            ("200 OK", waiting),
            ("200 OK", running),
            ("200 OK", completed),
        ],
    )
    .await?;
    let [
        (_, Observation::Progress, Some(first)),
        (offline, Observation::Progress, None),
        (_, Observation::Progress, Some(restored)),
        (_, Observation::Progress, Some(resolved)),
        (_, Observation::LiveCompletion, _),
    ] = updates.as_slice()
    else {
        anyhow::bail!("expected one update per request change, disconnect, and recovery");
    };
    assert_eq!(*first, pending);
    assert!(offline.error.is_some());
    assert_eq!(*restored, pending);
    assert!(resolved.is_empty());
    Ok(())
}

#[tokio::test]
async fn cancelling_a_managed_tab_preserves_the_prompt_until_core_withdraws_it() -> Result<()> {
    let row = recovered_row();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let client = RemoteServerClient::new(&format!("http://{}", listener.local_addr()?), "token")?;
    let mut tab = crate::widgets::equivalence::test_tab(7, "Task", RunState::Running);
    let mode = SessionMode::Remote(Box::new(RemoteSessionMode {
        host: Some(row.host.clone().into()),
        client,
        access: vanora_client::RemoteAccess::Owner,
        model_catalog: Default::default(),
        keymap: tab.app.keymap.clone(),
    }));
    tab.app
        .handle_worker_event(UiEvent::Interaction(UiInteractionRequest::Remote {
            id: 23,
            kind: InteractionKind::Question {
                question: "Continue the delegated run?".to_owned(),
                choices: Vec::new(),
                questions: Vec::new(),
            },
            deferred: false,
        }));
    let (tx, mut rx) = mpsc::unbounded_channel();
    assert!(!cancel_managed_task(&mut tab, &mode, &tx));

    tab.app.host_tasks.managed_task_id = Some(row.id().to_owned());
    assert!(cancel_managed_task(&mut tab, &mode, &tx));
    assert_eq!(tab.app.state, RunState::AwaitingInteraction);
    assert!(matches!(*tab.cancel_tx.borrow(), CancelCommand::Idle));

    let request_line = format!("DELETE /v2/host-tasks/{} HTTP/1.1\r\n", row.id());
    let response = serde_json::to_string(&task_record(&row, HostTaskStatus::Cancelling))?;
    let (_, (tab_id, event)) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(
            serve_response(&listener, &request_line, "200 OK", &response),
            async { rx.recv().await.context("no cancellation result") }
        )
    })
    .await??;
    assert_eq!(tab_id, tab.id);
    let UiEvent::HostTask(event) = event else {
        anyhow::bail!("expected Host task cancellation result");
    };
    let Event::Notice(Ok(message)) = *event else {
        anyhow::bail!("expected cancellation acknowledgement");
    };
    assert!(message.contains("cancelling"));
    assert_eq!(
        tab.app
            .current_interaction()
            .and_then(UiInteractionRequest::remote_id),
        Some(23)
    );
    tab.app
        .handle_worker_event(UiEvent::RemoteInteractionResolved(23));
    assert!(tab.app.current_interaction().is_none());
    Ok(())
}

#[test]
fn stale_refresh_preserves_newer_task_status_and_receipt() {
    let mut ui = TaskUi::default();
    let mut row = recovered_row();
    let mut stale = row.clone();
    row.record = Some(task_record(&row, HostTaskStatus::Running));
    row.receipt.as_mut().unwrap().delivered = true;
    row.error = None;
    assert!(remember_row(&mut ui, &mut row));

    let mut preparing = task_record(&row, HostTaskStatus::Preparing);
    stale.record = Some(preparing.clone());
    assert!(!remember_row(&mut ui, &mut stale));
    assert_eq!(stale.status(), "running");
    assert!(stale.error.is_none());
    assert!(stale.receipt.as_ref().unwrap().delivered);

    row.record = Some(task_record(&row, HostTaskStatus::Completed));
    assert!(remember_row(&mut ui, &mut row));
    preparing.updated_at_ms += 1;
    stale.record = Some(preparing);
    assert!(!remember_row(&mut ui, &mut stale));
    assert_eq!(ui.records[&row.key()].status(), "completed");
}

fn recovered_row() -> TaskRow {
    let receipt = Receipt {
        id: uuid::Uuid::new_v4().to_string(),
        target_host: "worker".to_owned(),
        version_source: Some(HostTaskVersionSource::DestinationWorkspace),
        reason: None,
        request: HostTaskRequest {
            source_session_id: uuid::Uuid::new_v4().to_string(),
            source_host: "local".to_owned(),
            workspace: "/workspace".to_owned(),
            working_directory: ".".to_owned(),
            task: "build".to_owned(),
            execution: None,
            version: Some(HostTaskVersion {
                sha256: host_task_files::digest(b"code"),
                files: 1,
                bytes: 4,
            }),
            trust_workspace: false,
            legacy_snapshot: None,
        },
        model_requested: true,
        delivered: false,
    };
    TaskRow {
        host: receipt.target_host.clone(),
        receipt: Some(receipt),
        record: None,
        error: Some("Host unavailable during initial refresh".to_owned()),
    }
}

fn task_record(row: &TaskRow, status: HostTaskStatus) -> HostTaskRecord {
    HostTaskRecord {
        id: row.id().to_owned(),
        submitted_by: "origin".to_owned(),
        request: row.request().clone(),
        workspace: row.request().workspace.clone(),
        checkout: checkout_path(&row.request().workspace, row.id()),
        observed_version: row.request().version.clone(),
        working_directory: None,
        session_id: None,
        status,
        created_at_ms: 1,
        updated_at_ms: 2,
        preparing_at_ms: None,
        started_at_ms: None,
        finished_at_ms: status.is_terminal().then_some(2),
        result: status.is_terminal().then(|| "finished".to_owned()),
        error: None,
        changes_available: false,
    }
}

type TaskUpdate = (TaskRow, Observation, Option<Vec<InteractionRequestMessage>>);

async fn observe<const N: usize>(
    row: TaskRow,
    responses: [(&'static str, String); N],
) -> Result<Vec<TaskUpdate>> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let client = RemoteServerClient::new(&format!("http://{}", listener.local_addr()?), "token")?;
    let request_line = format!("GET /v2/host-tasks/{} HTTP/1.1\r\n", row.id());
    let server = async move {
        for (status, body) in responses {
            serve_response(&listener, &request_line, status, &body).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(server, async {
            poll_task(client, 7, tx, row, Duration::ZERO).await;
            Ok(())
        })
    })
    .await??;
    let mut updates = Vec::new();
    while let Ok((tab_id, message)) = rx.try_recv() {
        assert_eq!(tab_id, 7);
        let UiEvent::HostTask(event) = message else {
            anyhow::bail!("expected Host task update");
        };
        let Event::Updated {
            row,
            observation,
            interactions,
        } = *event
        else {
            anyhow::bail!("expected observed task update");
        };
        updates.push((*row, observation, interactions));
    }
    Ok(updates)
}

async fn serve_response(
    listener: &TcpListener,
    request_line: &str,
    status: &str,
    body: &str,
) -> Result<()> {
    let (stream, _) = listener.accept().await?;
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    assert_eq!(line, request_line);
    loop {
        line.clear();
        ensure!(stream.read_line(&mut line).await? > 0, "incomplete request");
        if line == "\r\n" {
            break;
        }
    }
    let length = body.len();
    stream
        .get_mut()
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            )
            .as_bytes(),
        )
        .await?;
    Ok(())
}
