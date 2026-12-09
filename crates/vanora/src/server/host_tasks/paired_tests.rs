use super::*;
use crate::runtime::{SessionStore, ThinkingSelection};
use axum::http::HeaderValue;
use vanora_protocol::{
    host_task::{HostTaskCodePresence, HostTaskVersion},
    workspace::WorkspaceTrustUpdate,
};

fn bearer(token: &str) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    Ok(headers)
}

fn status_error(error: impl IntoResponse) -> anyhow::Error {
    anyhow::anyhow!("unexpected HTTP status {}", error.into_response().status())
}

#[tokio::test]
async fn existing_lan_device_can_manage_workspaces_and_tasks() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let grants_path = directory.path().join("grants.sqlite");
    let paired = {
        let grants = crate::server::grants::SessionGrantStore::open(&grants_path)?;
        crate::server::pairing::pair_device_for_test(&grants)?
    };
    let sessions = SessionManager::new(
        SessionStore::project(directory.path()),
        crate::server::sessions::test_config::test_config(
            directory.path(),
            "gpt-4o-mini",
            ThinkingSelection::Unspecified,
        ),
    );
    // A desktop keeps the original bearer credential when the Core reopens its database.
    let state = crate::server::http::lan_state_for_test(sessions.clone(), &grants_path)?;
    let header = bearer(&paired.bearer_token)?;
    let target = crate::runtime::workspace_trust::resolve_workspace(directory.path())?
        .join("remote-project");
    let workspace = |path: &Path| -> Result<WorkspacePathRequest> {
        Ok(WorkspacePathRequest {
            path: path_string(path)?,
        })
    };

    let Json(opened) = crate::server::workspace::create(
        State(state.clone()),
        header.clone(),
        Json(workspace(&target)?),
    )
    .await
    .map_err(status_error)?;
    assert_eq!(opened.path, path_string(&target)?);
    assert_eq!(opened.trusted, None);
    let Json(trusted) = crate::server::workspace::set_trust(
        State(state.clone()),
        header.clone(),
        Json(WorkspaceTrustUpdate {
            path: opened.path.clone(),
            trusted: true,
        }),
    )
    .await
    .map_err(status_error)?;
    assert_eq!(trusted.trusted, Some(true));
    let Json(created) = crate::server::workspace::create_session(
        State(state.clone()),
        header.clone(),
        Json(workspace(&target)?),
    )
    .await
    .map_err(status_error)?;
    let session_text = created["sessionId"]
        .as_str()
        .context("created session ID")?;
    let session = session_text.parse::<SessionId>()?;
    let Json(scoped) = crate::server::workspace::session_workspace(
        State(state.clone()),
        AxumPath(session_text.to_owned()),
        header.clone(),
    )
    .await
    .map_err(status_error)?;
    assert_eq!(scoped.path, opened.path);
    assert_eq!(scoped.trusted, Some(true));
    assert_eq!(
        resolve_workspace(&sessions.session_workspace(session)?)?,
        target
    );

    let roots = directory_roots(State(state.clone()), header.clone())
        .await
        .map_err(status_error)?;
    assert_eq!(roots.headers()[header::CACHE_CONTROL], "no-store");
    let root = target.ancestors().last().context("workspace root")?;
    let roots: Vec<HostWorkspaceDirectory> =
        serde_json::from_slice(&axum::body::to_bytes(roots.into_body(), 65_536).await?)?;
    assert!(roots.iter().any(|entry| Path::new(&entry.path) == root));
    let probe = source_code(
        State(state.clone()),
        header.clone(),
        AxumPath(session_text.to_owned()),
    )
    .await
    .map_err(status_error)?;
    assert_eq!(probe.headers()[header::CACHE_CONTROL], "no-store");
    let probe: HostTaskCodeProbe =
        serde_json::from_slice(&axum::body::to_bytes(probe.into_body(), 65_536).await?)?;
    assert_eq!(probe.presence, HostTaskCodePresence::Absent);
    {
        let _inspections = state
            .host_tasks
            .inspections
            .try_acquire_many(MAX_PARALLEL_INSPECTIONS as u32)?;
        assert!(matches!(
            destination_code(
                State(state.clone()),
                header.clone(),
                Query(workspace(&target)?)
            )
            .await,
            Err(TaskError::Status(StatusCode::SERVICE_UNAVAILABLE))
        ));
    }

    let sample =
        || serde_json::from_value(serde_json::json!({"workspace": opened.path})).map(Query);
    let Json(capacity) =
        crate::server::host_capacity::capacity(State(state.clone()), sample()?, header.clone())
            .await
            .map_err(status_error)?;
    assert_eq!(capacity.operating_system, std::env::consts::OS);
    assert!(capacity.sampled_at_ms > 0);
    assert!(capacity.tasks.is_some());

    let request = HostTaskRequest {
        source_session_id: session_text.to_owned(),
        source_host: "origin-desktop".to_owned(),
        workspace: opened.path.clone(),
        task: "Summarize the project".to_owned(),
        working_directory: String::new(),
        execution: None,
        version: Some(HostTaskVersion {
            sha256: "a".repeat(64),
            files: 0,
            bytes: 0,
        }),
        trust_workspace: false,
        legacy_snapshot: None,
    };
    let task_id = uuid::Uuid::new_v4().to_string();
    let Json(task) = submit(
        State(state.clone()),
        header.clone(),
        AxumPath(task_id.clone()),
        Json(request.clone()),
    )
    .await
    .map_err(status_error)?;
    assert_eq!(task.id, task_id);
    assert_eq!(task.submitted_by, format!("device:{}", paired.device.id));
    assert_eq!(task.status, HostTaskStatus::Queued);
    let read = show(State(state.clone()), header, AxumPath(task_id.clone()))
        .await
        .map_err(status_error)?
        .into_response();
    let body = axum::body::to_bytes(read.into_body(), 65_536).await?;
    let old_record: HostTaskRecord = serde_json::from_slice(&body)?;
    let observation: HostTaskObservation = serde_json::from_slice(&body)?;
    assert_eq!(old_record.id, task_id);
    assert_eq!(old_record.workspace, opened.path);
    assert!(observation.interactions.is_empty());

    let grant = state.grants.create(
        session,
        crate::server::grants::SessionGrantPermission::Full,
        None,
    )?;
    let guest = bearer(&grant.bearer_token)?;
    assert!(matches!(
        directory_roots(State(state.clone()), guest.clone()).await,
        Err(TaskError::Status(StatusCode::UNAUTHORIZED))
    ));
    assert!(matches!(
        destination_code(
            State(state.clone()),
            guest.clone(),
            Query(workspace(&target)?)
        )
        .await,
        Err(TaskError::Status(StatusCode::UNAUTHORIZED))
    ));
    assert!(matches!(
        source_code(
            State(state.clone()),
            guest.clone(),
            AxumPath(session_text.to_owned())
        )
        .await,
        Err(TaskError::Status(StatusCode::UNAUTHORIZED))
    ));
    let blocked = target.join("grant-cannot-create");
    assert_eq!(
        crate::server::workspace::create(
            State(state.clone()),
            guest.clone(),
            Json(workspace(&blocked)?)
        )
        .await
        .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    assert!(!blocked.exists());
    assert_eq!(
        crate::server::workspace::set_trust(
            State(state.clone()),
            guest.clone(),
            Json(WorkspaceTrustUpdate {
                path: opened.path.clone(),
                trusted: false
            }),
        )
        .await
        .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    assert_eq!(
        crate::server::workspace::create_session(
            State(state.clone()),
            guest.clone(),
            Json(workspace(&target)?)
        )
        .await
        .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    assert_eq!(
        crate::server::host_capacity::capacity(State(state.clone()), sample()?, guest.clone())
            .await
            .err(),
        Some(StatusCode::UNAUTHORIZED)
    );
    assert!(matches!(
        submit(
            State(state.clone()),
            guest.clone(),
            AxumPath(uuid::Uuid::new_v4().to_string()),
            Json(request),
        )
        .await,
        Err(TaskError::Status(StatusCode::UNAUTHORIZED))
    ));
    assert!(matches!(
        show(State(state.clone()), guest, AxumPath(task_id)).await,
        Err(TaskError::Status(StatusCode::UNAUTHORIZED))
    ));
    // The mismatching fingerprint settles without creating a worker.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let record = state
                .host_tasks
                .record(task.id.clone())
                .await?
                .context("task record")?;
            if record.status.is_terminal() {
                assert_eq!(record.status, HostTaskStatus::Failed);
                assert!(record.session_id.is_none());
                break Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    sessions.shutdown_workers().await?;
    Ok(())
}

#[tokio::test]
async fn task_session_history_and_lifecycle_are_private_to_the_submitting_device() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let workspace = resolve_workspace(directory.path())?;
    let grants_path = workspace.join("grants.sqlite");
    let (origin, other) = {
        let grants = crate::server::grants::SessionGrantStore::open(&grants_path)?;
        (
            crate::server::pairing::pair_device_for_test(&grants)?,
            crate::server::pairing::pair_device_for_test(&grants)?,
        )
    };
    let sessions = SessionManager::new(
        SessionStore::project(&workspace),
        crate::server::sessions::test_config::test_config(
            &workspace,
            "gpt-4o-mini",
            ThinkingSelection::Unspecified,
        ),
    );
    let state = crate::server::http::lan_state_for_test(sessions.clone(), &grants_path)?;
    let session_id = SessionId::new();
    let handle = sessions
        .create_workspace_session(session_id, &workspace)
        .await?;
    handle.session_reader.persist_draft()?;
    let ordinary_id = SessionId::new();
    let ordinary = sessions
        .create_workspace_session(ordinary_id, &workspace)
        .await?;
    ordinary.session_reader.persist_draft()?;
    let path = path_string(&workspace)?;
    let version = HostTaskVersion {
        sha256: "b".repeat(64),
        files: 1,
        bytes: 1,
    };
    let now = now_ms();
    let task_id = uuid::Uuid::new_v4().to_string();
    let record = HostTaskRecord {
        id: task_id.clone(),
        submitted_by: format!("device:{}", origin.device.id),
        request: HostTaskRequest {
            source_session_id: SessionId::new().to_string(),
            source_host: "origin-desktop".to_owned(),
            workspace: path.clone(),
            task: "Produce a private review".to_owned(),
            working_directory: String::new(),
            execution: None,
            version: Some(version.clone()),
            trust_workspace: false,
            legacy_snapshot: None,
        },
        workspace: path.clone(),
        checkout: path.clone(),
        observed_version: Some(version),
        working_directory: Some(path.clone()),
        session_id: None,
        status: HostTaskStatus::Completed,
        created_at_ms: now,
        updated_at_ms: now,
        preparing_at_ms: Some(now),
        started_at_ms: Some(now),
        finished_at_ms: Some(now),
        result: Some("private result".to_owned()),
        error: None,
        changes_available: false,
    };
    let session_text = session_id.to_string();
    let linked = session_text.clone();
    let saved_task_id = task_id.clone();
    state
        .host_tasks
        .db(move |store| {
            assert!(matches!(
                store.reserve(record, &[1; 32], None)?,
                Reservation::Inserted(_)
            ));
            store.update(&saved_task_id, move |record| {
                record.session_id = Some(linked);
                true
            })?;
            Ok(())
        })
        .await?;

    let owner = bearer(&state.owner_token)?;
    let origin = bearer(&origin.bearer_token)?;
    let other = bearer(&other.bearer_token)?;
    let grant = state.grants.create(
        session_id,
        crate::server::grants::SessionGrantPermission::Full,
        None,
    )?;
    let grant = bearer(&grant.bearer_token)?;
    for (headers, expected) in [
        (&owner, StatusCode::OK),
        (&origin, StatusCode::OK),
        (&other, StatusCode::NOT_FOUND),
        (&grant, StatusCode::UNAUTHORIZED),
    ] {
        let response = show(
            State(state.clone()),
            headers.clone(),
            AxumPath(task_id.clone()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::OK {
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
    }
    for (headers, allowed) in [
        (&owner, true),
        (&origin, true),
        (&other, false),
        (&grant, false),
    ] {
        let principal = crate::server::authenticate(headers, &state)
            .map_err(|status| anyhow::anyhow!("authenticate test caller: {status}"))?;
        let attached =
            crate::server::http::attach_http_session(&state, &principal, &session_text).await;
        let saved = crate::server::session_export::download_jsonl(
            State(state.clone()),
            AxumPath(session_text.clone()),
            headers.clone(),
        )
        .await;
        if allowed {
            assert_eq!(attached.map_err(status_error)?.session_id(), session_id);
            assert_eq!(saved.map_err(status_error)?.status(), StatusCode::OK);
        } else {
            assert!(matches!(
                attached,
                Err(crate::server::SessionHttpError::Status(
                    StatusCode::FORBIDDEN
                ))
            ));
            assert!(matches!(
                saved,
                Err(crate::server::SessionHttpError::Status(
                    StatusCode::FORBIDDEN
                ))
            ));
        }
    }

    for (headers, allowed) in [(&owner, true), (&origin, true), (&other, false)] {
        let workspace_status = crate::server::workspace::session_workspace(
            State(state.clone()),
            AxumPath(session_text.clone()),
            headers.clone(),
        )
        .await;
        if allowed {
            assert_eq!(workspace_status.map_err(status_error)?.0.path, path);
        } else {
            assert!(matches!(workspace_status, Err(StatusCode::FORBIDDEN)));
        }
        let Json(list) = crate::server::workspace::list_sessions(
            State(state.clone()),
            Query(WorkspacePathRequest { path: path.clone() }),
            headers.clone(),
        )
        .await
        .map_err(status_error)?;
        let listed = list["sessions"].as_array().context("listed sessions")?;
        assert_eq!(listed.contains(&serde_json::json!(session_text)), allowed);
        assert!(listed.contains(&serde_json::json!(ordinary_id.to_string())));
    }

    let archive =
        crate::server::http::archive_session(State(state), AxumPath(session_text), other).await;
    assert!(matches!(
        archive,
        Err(crate::server::SessionHttpError::Status(
            StatusCode::FORBIDDEN
        ))
    ));
    sessions.shutdown_workers().await?;
    Ok(())
}

#[tokio::test]
async fn paired_source_result_restricts_desktop_access_on_source_session() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let grants_path = directory.path().join("grants.sqlite");
    let paired = {
        let grants = crate::server::grants::SessionGrantStore::open(&grants_path)?;
        crate::server::pairing::pair_device_for_test(&grants)?
    };
    let sessions = SessionManager::new(
        SessionStore::project(directory.path()),
        crate::server::sessions::test_config::test_config(
            directory.path(),
            "gpt-4o-mini",
            ThinkingSelection::Unspecified,
        ),
    );
    let state = crate::server::http::lan_state_for_test(sessions.clone(), &grants_path)?;
    let handle = sessions.create_session()?;
    let session_id = handle.session_id();
    assert!(!state.grants.desktop_access_restricted(session_id)?);

    let status = source_result(
        State(state.clone()),
        bearer(&paired.bearer_token)?,
        AxumPath(session_id.to_string()),
        Json(HostTaskCompletion {
            id: uuid::Uuid::new_v4().to_string(),
            host: "remote-peer".to_owned(),
            working_directory: None,
            status: HostTaskStatus::Completed,
            result: Some("done".to_owned()),
            error: None,
            changes_available: false,
        }),
    )
    .await
    .map_err(status_error)?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(state.grants.desktop_access_restricted(session_id)?);

    sessions.shutdown_workers().await?;
    Ok(())
}
