use super::*;
use crate::protocol::host_task::HostTaskFile;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::TcpListener,
};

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
fn approved_location_is_durable_and_proposal_replay_is_exact() -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let location = temporary.path().join("origin").join("request");
    let origin = test_origin("local");
    let replay_id = replay_task_id(&origin, 154);
    let proposal = Delegation {
        selection: uuid::Uuid::new_v4().to_string(),
        reason: "Use the Host's platform".to_owned(),
        task: "build".to_owned(),
    };
    let receipt = Receipt {
        id: replay_id.clone(),
        target_binding: Some("test-binding".to_owned()),
        target_host: "build".to_owned(),
        version_source: None,
        selection: Some(proposal.selection.clone()),
        reason: Some(proposal.reason.clone()),
        request: HostTaskRequest {
            source_session_id: origin.session.clone(),
            source_host: origin.host.clone(),
            workspace: String::new(),
            task: proposal.task.clone(),
            working_directory: String::new(),
            execution: Some(HostTaskExecution::Directory {
                path: r"D:\projects\demo".into(),
            }),
            version: None,
            trust_workspace: false,
            legacy_snapshot: None,
        },
        model_requested: true,
        delivered: false,
    };
    let session = &origin.session;
    assert!(read_receipt(&location, session, &replay_id)?.is_none());
    save_receipt(&location, &receipt)?;
    save_receipt(&location, &receipt)?;
    let mut changed = receipt.clone();
    changed.request.execution = Some(HostTaskExecution::Temporary);
    assert!(save_receipt(&location, &changed).is_err());
    let recovered = read_receipt(&location, session, &replay_id)?
        .context("recover the previously approved remote proposal")?;
    assert_eq!(recovered.request.execution, receipt.request.execution);
    assert!(recovered.matches_proposal(&origin, &proposal));
    for changed in [
        Delegation {
            selection: "another token".into(),
            ..proposal.clone()
        },
        Delegation {
            reason: "changed reason".into(),
            ..proposal.clone()
        },
        Delegation {
            task: "changed task".into(),
            ..proposal.clone()
        },
    ] {
        assert!(!recovered.matches_proposal(&origin, &changed));
    }
    let other_host = OriginId {
        host: "other".to_owned(),
        session: session.clone(),
    };
    assert!(!recovered.matches_proposal(&other_host, &proposal));
    assert_ne!(replay_task_id(&other_host, 154), replay_id);
    assert_ne!(replay_task_id(&origin, 155), replay_id);
    let other_origin = test_origin("local");
    assert_ne!(replay_task_id(&other_origin, 154), replay_id);
    assert!(read_receipt(&location, &other_origin.session, &replay_id).is_err());
    Ok(())
}

fn test_origin(host: &str) -> OriginId {
    OriginId {
        host: host.to_owned(),
        session: uuid::Uuid::new_v4().to_string(),
    }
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
        message_type: crate::protocol::InteractionRequestType::Request,
        id: 1,
        kind: InteractionKind::Question {
            question: "Which target?".to_owned(),
            choices: vec!["debug".to_owned(), "release".to_owned()],
            questions: Vec::new(),
            target: None,
        },
        deferred: false,
        submission_ref: None,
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
    let mut tab = crate::tui::widgets::equivalence::test_tab(7, "Task", RunState::Running);
    let mode = SessionMode::Remote(Box::new(RemoteSessionMode {
        host: Some(row.host.clone().into()),
        client,
        access: crate::client::RemoteAccess::Owner,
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
                target: None,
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

#[tokio::test]
async fn configured_host_picker_browses_remote_paths_and_requires_a_fresh_approval() -> Result<()> {
    crate::tui::widgets::init_test_theme();
    let mut ui = DispatchFixture::new().await?;
    let select = HostCoordinationRequest::Select {
        host: Some("worker".into()),
    };
    ui.request(7, select.clone());
    assert!(panel_text(&ui.tab().app).contains("› worker"));
    ui.press(KeyCode::Enter);
    let panel = panel_text(&ui.tab().app);
    assert_eq!(
        panel
            .lines()
            .filter(|line| line.starts_with("› ") || line.starts_with("  "))
            .collect::<Vec<_>>(),
        ["› Select directory", "  Use temporary directory"]
    );
    assert!(handle_paste(&mut ui.tab_mut().app, "/not/selected"));
    ui.press(KeyCode::Char('p'));
    assert_eq!(panel_text(&ui.tab().app), panel);
    assert!(ui.replies.is_empty());

    ui.press(KeyCode::Enter);
    let root = r"D:\";
    let directory = r"D:\Build Tools";
    let root_body = serde_json::json!({
        "path": root,
        "directories": [{"name": "Build Tools", "path": directory}, {"name": ".git", "path": r"D:\.git"}],
    });
    let folder_body = serde_json::json!({"path": directory, "parent": root, "directories": []});
    ui.respond(
        &["GET /v2/host-task-directories/roots HTTP/1.1\r\n"],
        "200 OK",
        &serde_json::json!([{ "name": root, "path": root }]).to_string(),
    )
    .await?;
    assert!(!panel_text(&ui.tab().app).contains("Select this directory"));
    const ROOT_REQUEST: &str = "GET /v2/host-task-directories?path=D%3A%5C HTTP/1.1\r\n";
    const DIR_REQUEST: &str = "GET /v2/host-task-directories?path=D%3A%5CBuild+Tools HTTP/1.1\r\n";
    ui.press(KeyCode::Enter);
    ui.respond(&[ROOT_REQUEST], "200 OK", &root_body.to_string())
        .await?;
    let panel = panel_text(&ui.tab().app);
    assert!(panel.contains("› Build Tools"));
    assert!(!panel.contains(".git"));
    assert!(!panel.contains("Select this directory"));
    ui.press(KeyCode::Enter);
    ui.respond(&[DIR_REQUEST], "200 OK", &folder_body.to_string())
        .await?;
    assert!(panel_text(&ui.tab().app).contains("› Select this directory"));
    ui.press(KeyCode::Down);
    ui.press(KeyCode::Enter);
    ui.respond(&[ROOT_REQUEST], "200 OK", &root_body.to_string())
        .await?;
    ui.press(KeyCode::Enter);
    ui.respond(&[DIR_REQUEST], "200 OK", &folder_body.to_string())
        .await?;

    ui.press(KeyCode::Enter);
    let digest = host_task_files::digest(b"example");
    let probe = serde_json::json!({"presence": "present", "fingerprint": {"profile": crate::protocol::host_task::HOST_TASK_CODE_PROBE_PROFILE, "version": {"sha256": digest, "files": 1, "bytes": 7}}});
    ui.respond(
        &[
            &ui.source_code_request(),
            "GET /v2/host-task-code?path=D%3A%5CBuild+Tools HTTP/1.1\r\n",
        ],
        "200 OK",
        &probe.to_string(),
    )
    .await?;
    let selected = ui.reply(7)?.value.context("selection and evidence")?;
    assert_eq!(selected["host"], "worker");
    assert_eq!(
        selected["execution"],
        serde_json::json!({"kind": "directory", "path": directory})
    );
    assert_eq!(selected["evidence"]["source"]["presence"], "present");
    assert_eq!(selected["evidence"]["destination"]["presence"], "present");
    assert_eq!(selected["evidence"]["equality"], "same");
    assert!(!selected.to_string().contains(&digest));
    assert!(!ui.tab().app.host_tasks.is_open());
    assert!(ui.rx.is_empty());

    let selection = selected["selection"]
        .as_str()
        .context("opaque selection ID")?
        .to_owned();
    assert!(uuid::Uuid::parse_str(&selection).is_ok());
    // A replay of the selection interaction can recover its reply, never a task.
    ui.request(7, select);
    assert_eq!(ui.reply(7)?.value, Some(selected));
    let current = origin(ui.tab(), &ui.hosts)?.id;
    let state = &mut ui.tab_mut().app.host_tasks;
    let wrong_origin = OriginId {
        host: "another-origin".into(),
        session: current.session.clone(),
    };
    assert!(state.selection_for(&wrong_origin, &selection).is_none());
    let expiration = state.selection.as_ref().unwrap().expires_at;
    state.selection.as_mut().unwrap().expires_at = Instant::now();
    assert!(state.selection_for(&current, &selection).is_none());
    state.selection.as_mut().unwrap().expires_at = expiration;

    ui.request(8, delegate_request("not selected".into()));
    ui.update().await?;
    assert!(ui.reply(8)?.error.unwrap().contains("selection is missing"));
    assert!(!ui.tab().app.host_tasks.is_open());
    ui.request(9, delegate_request(selection.clone()));
    let Some(Panel::Confirm {
        approval,
        trust: false,
        ..
    }) = &ui.tab().app.host_tasks.panel
    else {
        bail!("a selection must only open the usual explicit approval");
    };
    assert_eq!(
        approval.request.execution,
        Some(HostTaskExecution::Directory {
            path: directory.into()
        })
    );
    assert!(approval.request.workspace.is_empty());
    assert!(approval.request.working_directory.is_empty());
    assert!(!approval.request.trust_workspace);
    assert!(approval.request.legacy_snapshot.is_none());
    assert!(approval.request.version.is_none());
    let panel = panel_text(&ui.tab().app);
    assert!(panel.contains(directory));
    assert!(!panel.contains("SHA-256"));
    assert!(!panel.contains("Checkout"));
    let repeated_enter =
        KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat);
    assert!(matches!(
        handle_key(&mut ui.tab_mut().app, repeated_enter),
        Some(Action::None)
    ));
    assert!(ui.rx.is_empty());
    assert!(ui.replies.is_empty());
    ui.press(KeyCode::Esc);
    assert!(ui.reply(9)?.error.unwrap().contains("declined"));
    ui.request(10, delegate_request(selection));
    ui.update().await?;
    assert!(ui.reply(10)?.error.unwrap().contains("already used"));
    assert!(!ui.tab().app.host_tasks.is_open());
    Ok(())
}

#[tokio::test]
async fn manual_temp_selection_hands_advisory_evidence_to_the_original_model() -> Result<()> {
    crate::tui::widgets::init_test_theme();
    let mut ui = DispatchFixture::new().await?;
    ui.perform(TaskAction::Command(
        "new Summarize the Host platform".to_owned(),
    ));
    assert!(panel_text(&ui.tab().app).contains("› another"));
    ui.press(KeyCode::Down);
    ui.press(KeyCode::Enter);
    ui.press(KeyCode::Down);
    ui.press(KeyCode::Enter);
    // The only request for a temporary selection is to inspect the source. Even
    // when evidence is unavailable, dispatch is a decision for the user/model.
    ui.respond(&[&ui.source_code_request()], "503 Service Unavailable", "")
        .await?;
    let prompt = ui.prompts.try_recv()?;
    let (_, evidence) = prompt
        .text
        .split_once("read-only code evidence:\n")
        .context("prompt evidence")?;
    let (selection, _) = evidence.split_once("\n\n").context("selection data")?;
    let selection: serde_json::Value = serde_json::from_str(selection)?;
    assert_eq!(selection["execution"]["kind"], "temporary");
    assert_eq!(selection["evidence"]["source"]["presence"], "unknown");
    assert_eq!(selection["evidence"]["destination"]["presence"], "absent");
    assert_eq!(selection["evidence"]["equality"], "unknown");
    assert!(prompt.text.contains("Summarize the Host platform"));
    assert!(
        prompt
            .text
            .contains("First tell me what the evidence shows")
    );
    assert!(prompt.images.is_empty());
    assert_eq!(ui.tab().app.state, RunState::Running);
    assert!(!ui.tab().app.host_tasks.is_open());
    ui.request(
        17,
        delegate_request(selection["selection"].as_str().unwrap().to_owned()),
    );
    let panel = panel_text(&ui.tab().app);
    assert!(panel.contains("Host-generated temporary directory"));
    assert!(panel.contains("Restricted"));
    ui.tab_mut()
        .app
        .handle_worker_event(UiEvent::RemoteInteractionResolved(17));
    assert!(!ui.tab().app.host_tasks.is_open());
    assert!(ui.replies.is_empty());
    Ok(())
}

#[tokio::test]
async fn unpainted_and_unacknowledged_proposals_never_submit() -> Result<()> {
    crate::tui::widgets::init_test_theme();
    let mut ui = DispatchFixture::new().await?;
    ui.request(
        30,
        HostCoordinationRequest::Select {
            host: Some("worker".into()),
        },
    );
    ui.press(KeyCode::Enter);
    ui.press(KeyCode::Down);
    ui.press(KeyCode::Enter);
    ui.respond(&[&ui.source_code_request()], "503 Unavailable", "")
        .await?;
    let selected = ui.reply(30)?.value.context("selection")?;
    ui.request(
        31,
        delegate_request(selected["selection"].as_str().unwrap().to_owned()),
    );
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    let approval_id = ui
        .tab()
        .app
        .host_tasks
        .confirmation_id()
        .context("approval")?
        .to_owned();
    assert!(matches!(
        handle_painted_key(&mut ui.tab_mut().app, enter, None),
        Some(Action::None)
    ));
    assert!(matches!(
        handle_painted_key(&mut ui.tab_mut().app, enter, Some("stale")),
        Some(Action::None)
    ));
    assert!(ui.replies.is_empty());
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 48))?;
    let paint = |terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
                 ui: &DispatchFixture|
     -> Result<Option<String>> {
        let mut painted = None;
        terminal.draw(|frame| {
            painted = crate::tui::draw::draw(&ui.tab().app, &ui.tabs, 0, frame, ImageProtocol::Off)
                .host_task_confirmation;
        })?;
        Ok(painted)
    };
    ui.tab_mut().app.show_info_page = true;
    assert!(paint(&mut terminal, &ui)?.is_none());
    ui.tab_mut().app.show_info_page = false;
    assert_eq!(
        paint(&mut terminal, &ui)?.as_deref(),
        Some(approval_id.as_str())
    );
    // An ordinary, freshly painted confirmation requests source acknowledgement first.
    let Some(Action::HostTask(action)) =
        handle_painted_key(&mut ui.tab_mut().app, enter, Some(&approval_id))
    else {
        bail!("painted approval should take Enter");
    };
    ui.perform(action);
    let reply = ui.replies.try_recv()?;
    assert_eq!(reply.id, 31);
    assert_eq!(reply.host_scope, Some(uuid::Uuid::nil()));
    reply
        .ack
        .context("acknowledged reply")?
        .send(Err("source request already closed".to_owned()))
        .unwrap();
    ui.update().await?;
    assert!(ui.tab().app.host_tasks.records.is_empty());
    assert!(!ui.tab().app.host_tasks.is_open());
    assert!(ui.tab().app.status.contains("was not submitted"));
    Ok(())
}

#[tokio::test]
async fn cancelled_picker_drops_late_evidence() -> Result<()> {
    let mut ui = DispatchFixture::new().await?;
    ui.request(
        24,
        HostCoordinationRequest::Select {
            host: Some("worker".into()),
        },
    );
    ui.press(KeyCode::Enter);
    ui.press(KeyCode::Down);
    ui.press(KeyCode::Enter);
    ui.press(KeyCode::Esc);
    assert!(ui.reply(24)?.error.unwrap().contains("cancelled"));
    ui.respond(
        &[&ui.source_code_request()],
        "200 OK",
        &serde_json::to_string(&HostTaskCodeProbe::empty())?,
    )
    .await?;
    assert!(ui.tab().app.host_tasks.selection.is_none());
    assert!(!ui.tab().app.host_tasks.is_open());
    assert!(ui.replies.is_empty());
    Ok(())
}

#[test]
fn new_task_shows_the_actual_directory_and_never_offers_download() {
    crate::tui::widgets::init_test_theme();
    let mut app = crate::tui::widgets::equivalence::test_app();
    let mut row = recovered_row();
    let mut completed = task_record(&row, HostTaskStatus::Completed);
    completed.changes_available = true;
    row.record = Some(completed);
    let key = row.key();
    app.host_tasks.records.insert(key.clone(), row);
    app.host_tasks.panel = Some(Panel::Detail { key, first_row: 0 });
    let panel = panel_text(&app);
    assert!(panel.contains("Working directory  /tmp/worker-123"));
    assert!(!panel.contains("download"));
    assert!(!panel.contains("Checkout"));
    assert!(matches!(
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)
        ),
        Some(Action::None)
    ));
}

#[tokio::test]
async fn completion_reports_host_directory_to_the_original_session() -> Result<()> {
    let mut ui = DispatchFixture::new().await?;
    let mut row = recovered_row();
    let request = &mut row.receipt.as_mut().unwrap().request;
    let source = origin(ui.tab(), &ui.hosts)?.id;
    request.source_session_id = source.session.clone();
    request.source_host = source.host;
    row.record = Some(task_record(&row, HostTaskStatus::Completed));
    row.receipt = None;
    deliver_completion(&mut ui.tabs[0], &ui.hosts, &row, false, &ui.tx);
    let request_line = format!(
        "POST /v2/sessions/{}/host-task-result HTTP/1.1\r\n",
        source.session
    );
    let bytes = tokio::time::timeout(
        Duration::from_secs(5),
        serve_matching(&ui.listener, "204 No Content", "", |line| {
            assert_eq!(line, request_line)
        }),
    )
    .await??;
    let payload: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(payload["workingDirectory"], "/tmp/worker-123");
    assert_eq!(payload["host"], row.host);
    assert_eq!(payload["status"], "completed");
    ui.update().await?;
    assert!(ui.tab().app.host_tasks.delivered.contains(&row.key()));
    Ok(())
}

fn panel_text(app: &App) -> String {
    render(app, 120, usize::MAX)
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn delegate_request(selection: String) -> HostCoordinationRequest {
    HostCoordinationRequest::Delegate {
        selection,
        task: "Summarize the platform".into(),
        reason: "Use the Host platform".into(),
    }
}

struct DispatchFixture {
    listener: TcpListener,
    hosts: hosts::Hosts,
    tabs: [Tab; 1],
    tx: EventTx,
    rx: mpsc::UnboundedReceiver<(usize, UiEvent)>,
    replies: mpsc::UnboundedReceiver<RemoteInteractionReply>,
    prompts: mpsc::UnboundedReceiver<TuiPrompt>,
}

impl DispatchFixture {
    async fn new() -> Result<Self> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let mut source = crate::tui::widgets::equivalence::test_tab(1, "Origin", RunState::Editing);
        source.host = Some("origin".into());
        source.remote_session_id = Some(uuid::Uuid::new_v4().to_string());
        let (replies_tx, replies) = mpsc::unbounded_channel();
        source.remote_interaction_tx = Some(replies_tx);
        let (prompts_tx, prompts) = mpsc::unbounded_channel();
        source.prompt_tx = Some(prompts_tx);
        let url = format!("http://{}", listener.local_addr()?);
        let mode = SessionMode::Remote(Box::new(RemoteSessionMode {
            host: Some("worker".into()),
            client: RemoteServerClient::new(&url, "fixture-token")?,
            access: crate::client::RemoteAccess::Owner,
            model_catalog: Default::default(),
            keymap: source.app.keymap.clone(),
        }));
        let mut label =
            crate::tui::widgets::equivalence::test_tab(0, "Mode label", RunState::Editing);
        label.host = Some("worker".into());
        // The profile supplies names to choose from; only the origin tab is open.
        let profile: hosts::ConfiguredHost = serde_json::from_value(
            serde_json::json!({"url": url, "token_env": "UNUSED_FIXTURE_TOKEN"}),
        )?;
        let profiles = BTreeMap::from([
            (
                "worker".into(),
                hosts::HostProfile::Configured(profile.clone()),
            ),
            ("another".into(), hosts::HostProfile::Configured(profile)),
            (
                "origin".into(),
                hosts::HostProfile::Configured(serde_json::from_value(
                    serde_json::json!({"url": url, "token_env": "UNUSED_FIXTURE_TOKEN"}),
                )?),
            ),
        ]);
        let hosts = hosts::Hosts::new(profiles, &label, mode);
        let (tx, rx) = mpsc::unbounded_channel();
        Ok(Self {
            listener,
            hosts,
            tabs: [source],
            tx,
            rx,
            replies,
            prompts,
        })
    }

    fn tab(&self) -> &Tab {
        &self.tabs[0]
    }

    fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[0]
    }

    fn perform(&mut self, action: TaskAction) {
        perform(
            action,
            &mut self.tabs,
            &mut 0,
            &mut 2,
            &mut self.hosts,
            &self.tx,
        );
    }

    fn press(&mut self, code: KeyCode) {
        match handle_key(
            &mut self.tab_mut().app,
            KeyEvent::new(code, KeyModifiers::NONE),
        ) {
            Some(Action::HostTask(action)) => self.perform(action),
            Some(Action::None) => {}
            _ => panic!("expected Host task panel to handle the key"),
        }
    }

    fn request(&mut self, id: u64, request: HostCoordinationRequest) {
        coordinate(
            self.tab().id,
            UiInteractionRequest::RemoteHost {
                id,
                deferred: false,
                scope: uuid::Uuid::nil(),
                kind: InteractionKind::HostCoordination { request },
            },
            &mut self.tabs,
            &self.hosts,
            &self.tx,
        );
    }

    fn reply(&mut self, id: u64) -> Result<crate::protocol::host_task::HostCoordinationResponse> {
        let reply = self.replies.try_recv()?;
        assert_eq!(reply.id, id);
        let RpcInteractionResponse::HostCoordination(response) = reply.response else {
            bail!("expected Host coordination response");
        };
        Ok(response)
    }

    fn source_code_request(&self) -> String {
        format!(
            "GET /v2/sessions/{}/host-task-code HTTP/1.1\r\n",
            self.tab().remote_session_id.as_deref().unwrap()
        )
    }

    async fn respond(&mut self, requests: &[&str], status: &str, body: &str) -> Result<()> {
        let mut waiting: HashSet<_> = requests.iter().copied().collect();
        let serve = async {
            while !waiting.is_empty() {
                serve_matching(&self.listener, status, body, |line| {
                    assert!(waiting.remove(line), "unexpected request: {line:?}");
                })
                .await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (_, (id, event)) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(serve, async {
                self.rx.recv().await.context("no Host picker result")
            })
        })
        .await??;
        self.receive(id, event)
    }

    async fn update(&mut self) -> Result<()> {
        let (id, event) = tokio::time::timeout(Duration::from_secs(5), self.rx.recv())
            .await?
            .context("no Host task update")?;
        self.receive(id, event)
    }

    fn receive(&mut self, id: usize, event: UiEvent) -> Result<()> {
        let UiEvent::HostTask(event) = event else {
            bail!("expected Host task result")
        };
        receive(id, *event, &mut self.tabs, &self.hosts, &self.tx);
        Ok(())
    }
}

fn recovered_row() -> TaskRow {
    let receipt = Receipt {
        id: uuid::Uuid::new_v4().to_string(),
        target_binding: Some("test-binding".to_owned()),
        target_host: "worker".to_owned(),
        version_source: None,
        selection: Some(uuid::Uuid::new_v4().to_string()),
        reason: None,
        request: HostTaskRequest {
            source_session_id: uuid::Uuid::new_v4().to_string(),
            source_host: "local".to_owned(),
            workspace: String::new(),
            working_directory: String::new(),
            task: "build".to_owned(),
            execution: Some(HostTaskExecution::Temporary),
            version: None,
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
        workspace: "/tmp/worker-123".into(),
        checkout: "/tmp/worker-123".into(),
        observed_version: None,
        working_directory: Some("/tmp/worker-123".into()),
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
    serve_matching(listener, status, body, |line| {
        assert_eq!(line, request_line)
    })
    .await?;
    Ok(())
}

async fn serve_matching(
    listener: &TcpListener,
    status: &str,
    body: &str,
    check: impl FnOnce(&str),
) -> Result<Vec<u8>> {
    let (stream, _) = listener.accept().await?;
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    check(&line);
    let mut content_length = 0;
    loop {
        line.clear();
        ensure!(stream.read_line(&mut line).await? > 0, "incomplete request");
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse()?;
        }
    }
    let mut request = vec![0; content_length];
    stream.read_exact(&mut request).await?;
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
    Ok(request)
}
