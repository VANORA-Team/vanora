//! Host task admission, execution, and result retrieval.

#[cfg(test)]
mod paired_tests;
mod store;

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use crate::protocol::{
    RpcCommand, RpcInputRecord, RpcOutputRecord, SessionListItem, SessionRunOutcome,
    host_capacity::{HostTaskLoad, HostTaskTiming},
    host_task::{
        HostTaskCodeProbe, HostTaskCompletion, HostTaskExecution, HostTaskFileChange,
        HostTaskObservation, HostTaskRecord, HostTaskRequest, HostTaskStatus,
    },
    workspace::{HostWorkspaceDirectory, WorkspacePathRequest},
};
use crate::runtime::{
    CancellationToken, SessionId, host_task_files, workspace_trust::resolve_workspace,
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, broadcast::error::RecvError};

use super::sync::CoreDatabase;
use crate::server::{
    ServerState, SessionHandle, SessionManager,
    access::{AuthenticatedPrincipal, authenticate_host},
    session_http_error_response,
    sync::mutex_lock,
};
use crate::service::task_directory::{
    DirectoryIdentity, OWNER_TASK_SUBMITTER, check_task_control_metadata,
    ensure_separate_directory, target_directory, valid_directory_text,
};
#[cfg(windows)]
use crate::service::task_directory::{
    check_target_directory_path, ensure_canonical_directory, is_local_windows_drive,
};
use store::{Reservation, SessionLink, Store, now_ms};

const MAX_CONCURRENT_TASKS: usize = 2;
const MAX_PARALLEL_INSPECTIONS: usize = 2;
const MAX_RESULT_CHARS: usize = 16_384;
const CHANGES_FILE: &str = "changes.json";

#[derive(Clone)]
pub(crate) struct HostTasks {
    store: Arc<Store>,
    control_dir: PathBuf,
    execution: Arc<Semaphore>,
    inspections: Arc<Semaphore>,
    preparations: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl HostTasks {
    pub(super) fn open(core: CoreDatabase) -> Result<Self> {
        let control_dir = core
            .path()
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(control_dir)?;
        let control_dir =
            resolve_workspace(control_dir).context("resolve Host task data directory")?;
        Ok(Self {
            store: Arc::new(Store::open(core)?),
            control_dir,
            execution: Arc::new(Semaphore::new(MAX_CONCURRENT_TASKS)),
            inspections: Arc::new(Semaphore::new(MAX_PARALLEL_INSPECTIONS)),
            preparations: Arc::default(),
        })
    }

    pub(crate) async fn active_count(&self) -> Result<usize, StatusCode> {
        let records = self
            .db(|store| store.list(None, None))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(records
            .iter()
            .filter(|record| !record.status.is_terminal())
            .count())
    }

    pub(crate) async fn for_session(
        &self,
        id: SessionId,
    ) -> Result<Option<HostTaskRecord>, StatusCode> {
        match self
            .db(move |store| store.for_session(&id.to_string()))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            SessionLink::Ordinary => Ok(None),
            SessionLink::Task(record) => Ok(Some(*record)),
            SessionLink::Unavailable => Err(StatusCode::NOT_FOUND),
        }
    }

    pub(crate) async fn hidden_session_ids(
        &self,
        principal: &AuthenticatedPrincipal,
    ) -> Result<HashSet<String>, StatusCode> {
        let owner = matches!(principal, AuthenticatedPrincipal::Owner);
        let submitted_by = submitter(principal);
        self.db(move |store| store.hidden_session_ids(owner, submitted_by.as_deref()))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }

    pub(crate) async fn filter_session_list(
        &self,
        principal: &AuthenticatedPrincipal,
        summaries: &mut Vec<SessionListItem>,
    ) -> Result<(), StatusCode> {
        let hidden = self.hidden_session_ids(principal).await?;
        summaries.retain_mut(|summary| {
            if summary
                .parent_session
                .as_ref()
                .is_some_and(|id| hidden.contains(id))
            {
                summary.parent_session = None;
            }
            !hidden.contains(&summary.session_id)
        });
        Ok(())
    }

    pub(crate) async fn capacity(
        &self,
        workspace: String,
        submitter: Option<String>,
    ) -> Result<(HostTaskLoad, Vec<HostTaskTiming>)> {
        self.db(move |store| {
            Ok((
                store.load()?,
                store.recent_timings(&workspace, submitter.as_deref())?,
            ))
        })
        .await
    }

    async fn db<T: Send + 'static>(
        &self,
        query: impl FnOnce(&Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = Arc::clone(&self.store);
        crate::server::store_thread::run(move || query(&store)).await?
    }

    async fn record(&self, id: String) -> Result<Option<HostTaskRecord>> {
        self.db(move |store| store.get(&id)).await
    }

    pub(crate) async fn directory_identity(
        &self,
        task: &HostTaskRecord,
    ) -> Result<Option<DirectoryIdentity>> {
        if task.request.execution.is_none() {
            return Ok(None);
        }
        let id = task.id.clone();
        Ok(Some(
            self.db(move |store| store.directory_identity(&id))
                .await?
                .context("missing approved Host task directory identity")?,
        ))
    }

    async fn update(
        &self,
        id: &str,
        update: impl FnOnce(&mut HostTaskRecord) -> bool + Send + 'static,
    ) -> Result<(HostTaskRecord, bool)> {
        let id = id.to_owned();
        self.db(move |store| store.update(&id, update)).await
    }

    async fn run(&self, sessions: SessionManager, id: String) {
        let cancellation = CancellationToken::new();
        mutex_lock(&self.preparations).insert(id.clone(), cancellation.clone());
        let result = self.execute(sessions, &id, cancellation).await;
        mutex_lock(&self.preparations).remove(&id);
        if let Err(error) = result {
            let error = format!("{error:#}");
            if let Err(save) = self
                .update(&id, move |record| {
                    if record.status.is_terminal() {
                        return false;
                    }
                    record.status = if record.status == HostTaskStatus::Cancelling
                        && record.started_at_ms.is_none()
                    {
                        HostTaskStatus::Cancelled
                    } else {
                        HostTaskStatus::Failed
                    };
                    record.error = Some(error);
                    true
                })
                .await
            {
                eprintln!("vanora: could not save Host task {id}: {save:#}");
            }
        }
    }

    async fn execute(
        &self,
        sessions: SessionManager,
        id: &str,
        cancellation: CancellationToken,
    ) -> Result<()> {
        let _execution = self.execution.acquire().await?;
        let (record, claimed) = self
            .update(id, |record| {
                if record.status != HostTaskStatus::Queued {
                    return false;
                }
                record.status = HostTaskStatus::Preparing;
                record.preparing_at_ms = Some(now_ms());
                true
            })
            .await?;
        if !claimed {
            return Ok(());
        }

        let identity = if matches!(
            record.request.execution,
            Some(HostTaskExecution::Directory { .. })
        ) {
            self.directory_identity(&record).await?
        } else {
            None
        };
        let control_dir = self.control_dir.clone();
        let PreparedTask {
            checkout,
            working_directory,
            baseline,
            temporary_identity,
        } = tokio::task::spawn_blocking(move || {
            prepare_task(&record, &cancellation, &control_dir, identity)
        })
        .await
        .context("join task workspace preparation")??;
        let checkout_text = path_string(&checkout)?;
        let working_directory_text = path_string(&working_directory)?;
        let session_id = SessionId::new();
        let task_id = id.to_owned();
        let (recorded, _) = self
            .db(move |store| {
                store.update_prepared(&task_id, temporary_identity, move |record| {
                    record.checkout = checkout_text;
                    record.working_directory = Some(working_directory_text);
                    record.observed_version = record.request.version.clone();
                    if record.status == HostTaskStatus::Preparing {
                        record.session_id = Some(session_id.to_string());
                    } else {
                        record.status = HostTaskStatus::Cancelled;
                    }
                    true
                })
            })
            .await?;
        if recorded.status.is_terminal() {
            return Ok(());
        }

        let session = sessions
            .create_task_session(session_id, &recorded, identity.or(temporary_identity))
            .await
            .context("start task session")?;
        let (_, start) = self
            .update(id, |record| match record.status {
                HostTaskStatus::Preparing => {
                    record.status = HostTaskStatus::Running;
                    record.started_at_ms = Some(now_ms());
                    true
                }
                _ => false,
            })
            .await?;
        if !start {
            sessions.finish_task_session(session_id).await;
            self.finish_cancelled(id).await?;
            return Ok(());
        }
        let run = self.run_prompt(id, &session, recorded.request.task).await;
        let result = last_assistant_text(&session).await;
        // A persistent shell can keep running after the model's last message.
        // Retire its worker and executor before publishing the result.
        sessions.finish_task_session(session_id).await;
        let (outcome, error) = match run {
            Ok(run) => run,
            Err(error) => (SessionRunOutcome::Interrupted, Some(format!("{error:#}"))),
        };
        let changes = if let Some(baseline) = baseline
            && outcome != SessionRunOutcome::Interrupted
        {
            tokio::task::spawn_blocking(move || collect_changes(&checkout, &baseline))
                .await
                .context("join result collection")?
        } else {
            Ok((false, 0))
        };
        self.update(id, move |record| {
            record.status = match outcome {
                SessionRunOutcome::Completed => HostTaskStatus::Completed,
                SessionRunOutcome::Aborted => HostTaskStatus::Cancelled,
                SessionRunOutcome::Failed => HostTaskStatus::Failed,
                SessionRunOutcome::Interrupted => HostTaskStatus::Interrupted,
            };
            record.result = result;
            record.error = error;
            let review_notice = match changes {
                Ok((available, omitted_entries)) => {
                    record.changes_available = available;
                    (omitted_entries > 0).then(|| format!(
                        "The review omitted {omitted_entries} link or special entries in the task workspace"
                    ))
                }
                Err(error) => Some(format!("Could not collect changes: {error:#}")),
            };
            if let Some(notice) = review_notice {
                if let Some(error) = record.error.as_mut() {
                    error.push('\n');
                    error.push_str(&notice);
                } else {
                    record.error = Some(notice);
                }
            }
            true
        })
        .await?;
        Ok(())
    }

    async fn finish_cancelled(&self, id: &str) -> Result<()> {
        self.update(id, |record| {
            if record.status != HostTaskStatus::Cancelling {
                return false;
            }
            record.status = HostTaskStatus::Cancelled;
            true
        })
        .await?;
        Ok(())
    }

    async fn run_prompt(
        &self,
        id: &str,
        session: &SessionHandle,
        message: String,
    ) -> Result<(SessionRunOutcome, Option<String>)> {
        let mut events = session.subscribe();
        let command = RpcCommand::Prompt {
            id: Some(id.to_owned()),
            message,
            images: Vec::new(),
            streaming_behavior: None,
            intent: None,
        };
        let response = session.request(RpcInputRecord::Command(command)).await?;
        let Some(RpcOutputRecord::Response(response)) = response else {
            anyhow::bail!("task session returned no prompt acknowledgement");
        };
        let run_id = response
            .data
            .and_then(|data| data.get("runId")?.as_str().map(str::to_owned));
        let Some(run_id) = run_id else {
            if !response.success {
                return Ok((SessionRunOutcome::Failed, response.error));
            }
            anyhow::bail!("task prompt acknowledgement is missing its run ID");
        };
        if self
            .record(id.to_owned())
            .await?
            .is_some_and(|task| task.status == HostTaskStatus::Cancelling)
        {
            abort_session(session).await;
        }
        loop {
            match events.recv().await {
                Ok(RpcOutputRecord::Event(event))
                    if event["type"] == "session_settled" && event["runId"] == run_id =>
                {
                    let outcome = serde_json::from_value(event["outcome"].clone())?;
                    let error = event["error"].as_str().map(str::to_owned);
                    return Ok((outcome, error));
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => {
                    let snapshot = session
                        .snapshot_with_history_limit(std::num::NonZeroUsize::new(1))
                        .await?;
                    if let Some(run) = snapshot.last_run.filter(|run| run.run_id == run_id) {
                        return Ok((run.outcome, None));
                    }
                }
                Err(RecvError::Closed) => {
                    anyhow::bail!("task session closed before reporting completion")
                }
            }
        }
    }
}

/// Read task records directly from the local Core's data directory.
pub fn read_local_host_tasks(data_dir: &Path, id: Option<&str>) -> Result<Vec<HostTaskRecord>> {
    let id = id
        .map(canonical_id)
        .transpose()
        .map_err(|_| anyhow::anyhow!("invalid Host task ID"))?;
    store::read_local(
        &crate::runtime::storage::state::path(data_dir),
        id.as_deref(),
    )
}

pub(crate) fn submitter(principal: &AuthenticatedPrincipal) -> Option<String> {
    match principal {
        AuthenticatedPrincipal::Paired(id) => Some(format!("device:{id}")),
        _ => None,
    }
}

pub(crate) fn routes(router: Router<ServerState>) -> Router<ServerState> {
    router
        .route("/v2/host-task-directories/roots", get(directory_roots))
        .route(
            "/v2/host-task-directories",
            get(crate::server::workspace::browse_task_directory),
        )
        .route("/v2/host-task-code", get(destination_code))
        .route("/v2/sessions/{id}/host-task-code", get(source_code))
        .route("/v2/host-task-version", get(destination_version))
        .route("/v2/host-tasks", get(list))
        .route("/v2/host-tasks/{id}", get(show).put(submit).delete(cancel))
        .route("/v2/host-tasks/{id}/changes", get(changes))
        .route("/v2/sessions/{id}/host-task-version", get(source_version))
        .route("/v2/sessions/{id}/host-task-origin", post(retain_source))
        .route("/v2/sessions/{id}/host-task-result", post(source_result))
}

async fn retain_source(
    State(state): State<ServerState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> std::result::Result<StatusCode, TaskError> {
    authenticate_host(&headers, &state)?;
    let id = id.parse::<SessionId>().map_err(|_| StatusCode::NOT_FOUND)?;
    if state.host_tasks.for_session(id).await?.is_some() {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let sessions = state.sessions;
    tokio::task::spawn_blocking(move || {
        if let Some(handle) = sessions.supervisor.get(id) {
            handle.session_reader.persist_draft()?;
        } else {
            sessions.session_summary(id)?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(anyhow::Error::from)??;
    Ok(StatusCode::NO_CONTENT)
}

async fn source_result(
    State(state): State<ServerState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(completion): Json<HostTaskCompletion>,
) -> std::result::Result<StatusCode, TaskError> {
    let principal = authenticate_host(&headers, &state)?;
    canonical_id(&completion.id)?;
    if !completion.status.is_terminal()
        || completion.host.trim().is_empty()
        || completion.host.len() > 256
        || completion
            .working_directory
            .as_deref()
            .is_some_and(|path| !valid_directory_text(path))
        || completion
            .result
            .as_ref()
            .is_some_and(|result| result.len() > 65_536)
        || completion
            .error
            .as_ref()
            .is_some_and(|error| error.len() > 65_536)
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let id = id.parse::<SessionId>().map_err(|_| StatusCode::NOT_FOUND)?;
    if state.host_tasks.for_session(id).await?.is_some() {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let handle = state
        .sessions
        .supervisor
        .get(id)
        .ok_or(StatusCode::NOT_FOUND)?;
    if matches!(principal, AuthenticatedPrincipal::Paired(_)) {
        handle.computer_use.disable_for_shared_session();
        let grants = Arc::clone(&state.grants);
        tokio::task::spawn_blocking(move || grants.record_desktop_shared_session(id))
            .await
            .context("record shared session desktop restrictions")??;
    }
    handle.post_host_task_completion(completion)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn directory_roots(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> std::result::Result<Response, TaskError> {
    authenticate_host(&headers, &state)?;
    inspect(&state.host_tasks, || Ok(discover_directory_roots())).await
}

#[cfg(not(windows))]
fn discover_directory_roots() -> Vec<HostWorkspaceDirectory> {
    vec![HostWorkspaceDirectory {
        name: "/".to_owned(),
        path: "/".to_owned(),
    }]
}

#[cfg(windows)]
fn discover_directory_roots() -> Vec<HostWorkspaceDirectory> {
    (b'A'..=b'Z')
        .filter(|&letter| is_local_windows_drive(letter))
        .filter_map(|letter| {
            let path = format!("{}:\\", char::from(letter));
            ensure_canonical_directory(Path::new(&path)).ok()?;
            Some(HostWorkspaceDirectory {
                name: path.clone(),
                path,
            })
        })
        .collect()
}

async fn destination_code(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Query(query): Query<WorkspacePathRequest>,
) -> std::result::Result<Response, TaskError> {
    authenticate_host(&headers, &state)?;
    inspect_code(&state.host_tasks, move || -> Result<HostTaskCodeProbe> {
        let directory = target_directory(&query.path)?;
        Ok(host_task_files::probe_code(&directory))
    })
    .await
}

async fn source_code(
    State(state): State<ServerState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> std::result::Result<Response, TaskError> {
    let id = authorized_source_session(&state, &headers, &id).await?;
    inspect_code(&state.host_tasks, move || {
        let workspace = state.sessions.session_probe_workspace(id)?;
        Ok(host_task_files::probe_code(&workspace))
    })
    .await
}

async fn inspect_code(
    tasks: &HostTasks,
    operation: impl FnOnce() -> Result<HostTaskCodeProbe> + Send + 'static,
) -> std::result::Result<Response, TaskError> {
    match tokio::time::timeout(std::time::Duration::from_secs(5), inspect(tasks, operation)).await {
        Ok(result) => result,
        Err(_) => Ok((
            [(header::CACHE_CONTROL, "no-store")],
            Json(HostTaskCodeProbe::unknown(
                "Host code inspection did not finish in time",
            )),
        )
            .into_response()),
    }
}

#[derive(Deserialize)]
struct VersionQuery {
    workspace: String,
}

async fn destination_version(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Query(query): Query<VersionQuery>,
) -> std::result::Result<Response, TaskError> {
    authenticate_host(&headers, &state)?;
    inspect(&state.host_tasks, move || {
        let workspace = target_workspace(&query.workspace)?;
        host_task_files::inspect(&workspace)
    })
    .await
}

async fn source_version(
    State(state): State<ServerState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> std::result::Result<Response, TaskError> {
    let id = authorized_source_session(&state, &headers, &id).await?;
    inspect(&state.host_tasks, move || {
        let workspace = state.sessions.session_workspace(id)?;
        host_task_files::inspect(&workspace)
    })
    .await
}

async fn inspect<T: Serialize + Send + 'static>(
    tasks: &HostTasks,
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> std::result::Result<Response, TaskError> {
    let slot = Arc::clone(&tasks.inspections)
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let result = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        operation()
    })
    .await
    .map_err(anyhow::Error::from)?
    .map_err(|error| TaskError::Invalid(format!("{error:#}")))?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response())
}

async fn authorized_source_session(
    state: &ServerState,
    headers: &HeaderMap,
    id: &str,
) -> std::result::Result<SessionId, TaskError> {
    authenticate_host(headers, state)?;
    let id = id.parse::<SessionId>().map_err(|_| StatusCode::NOT_FOUND)?;
    if state.host_tasks.for_session(id).await?.is_some() {
        return Err(StatusCode::FORBIDDEN.into());
    }
    Ok(id)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListQuery {
    source_session_id: Option<String>,
}

async fn list(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> std::result::Result<Json<Vec<HostTaskRecord>>, TaskError> {
    let principal = authenticate_host(&headers, &state)?;
    let owner = submitter(&principal);
    let records = state
        .host_tasks
        .db(move |store| store.list(owner.as_deref(), query.source_session_id.as_deref()))
        .await?;
    Ok(Json(records))
}

async fn show(
    State(state): State<ServerState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> std::result::Result<impl IntoResponse, TaskError> {
    let record = lookup(&state, &headers, &id).await?;
    let interactions = record
        .session_id
        .as_deref()
        .filter(|_| record.status == HostTaskStatus::Running)
        .and_then(|session_id| session_id.parse().ok())
        .and_then(|session_id| state.sessions.supervisor.get(session_id))
        .map_or_else(Vec::new, |session| session.pending_interactions());
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(HostTaskObservation {
            record,
            interactions,
        }),
    ))
}

async fn submit(
    State(state): State<ServerState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<HostTaskRequest>,
) -> std::result::Result<Json<HostTaskRecord>, TaskError> {
    let principal = authenticate_host(&headers, &state)?;
    let submitted_by = submitter(&principal).unwrap_or_else(|| OWNER_TASK_SUBMITTER.to_owned());
    let id = canonical_id(&id)?;
    validate_request(&request)?;
    let fingerprint: [u8; 32] =
        Sha256::digest(serde_json::to_vec(&request).map_err(anyhow::Error::from)?).into();

    // Complete admission even if the requester disconnects before receiving its reply.
    tokio::spawn(async move {
        let tasks = state.host_tasks;
        // A retry finds its task even if the directory is gone by now.
        let known = (id.clone(), submitted_by.clone());
        let existing = tasks
            .db(move |store| store.existing(&known.0, &known.1, &fingerprint))
            .await?;
        let reservation = if let Some(existing) = existing {
            existing
        } else {
            // A directory on a network drive can take long to answer. The
            // store thread, which every session depends on, must not wait.
            let control_dir = tasks.control_dir.clone();
            let (request, id, paths) = tokio::task::spawn_blocking(move || {
                let paths = admission_paths(&request, &id, &control_dir);
                (request, id, paths)
            })
            .await
            .map_err(anyhow::Error::from)?;
            let (workspace, checkout, identity) =
                paths.map_err(|error| TaskError::Invalid(format!("{error:#}")))?;
            let now = now_ms();
            let record = HostTaskRecord {
                id,
                submitted_by,
                request,
                workspace: path_string(&workspace)?,
                checkout: path_string(&checkout)?,
                observed_version: None,
                working_directory: None,
                session_id: None,
                status: HostTaskStatus::Queued,
                created_at_ms: now,
                updated_at_ms: now,
                preparing_at_ms: None,
                started_at_ms: None,
                finished_at_ms: None,
                result: None,
                error: None,
                changes_available: false,
            };
            tasks
                .db(move |store| store.reserve(record, &fingerprint, identity))
                .await?
        };
        match reservation {
            Reservation::Inserted(record) => {
                let id = record.id.clone();
                tokio::spawn(async move { tasks.run(state.sessions, id).await });
                Ok(Json(*record))
            }
            Reservation::Existing(record) => Ok(Json(*record)),
            Reservation::Conflict => Err(TaskError::Conflict),
        }
    })
    .await
    .map_err(anyhow::Error::from)?
}

async fn cancel(
    State(state): State<ServerState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> std::result::Result<Json<HostTaskRecord>, TaskError> {
    let record = lookup(&state, &headers, &id).await?;
    // The store write survives a dropped request. Detach the signal with it
    // so a disconnect cannot leave an active task marked Cancelling but unsignalled.
    tokio::spawn(async move {
        let (record, changed) = state
            .host_tasks
            .update(&record.id, request_task_cancellation)
            .await?;
        let cancelling = record.status == HostTaskStatus::Cancelling;
        if (changed || cancelling)
            && let Some(cancellation) = mutex_lock(&state.host_tasks.preparations).get(&record.id)
        {
            cancellation.cancel();
        }
        if cancelling
            && let Some(session) = record.session_id.as_deref().and_then(|id| id.parse().ok())
            && let Some(handle) = state.sessions.supervisor.get(session)
        {
            tokio::spawn(async move { abort_session(&handle).await });
        }
        Ok(Json(record))
    })
    .await
    .map_err(anyhow::Error::from)?
}

fn request_task_cancellation(record: &mut HostTaskRecord) -> bool {
    record.status = match record.status {
        HostTaskStatus::AwaitingInput | HostTaskStatus::Queued => HostTaskStatus::Cancelled,
        HostTaskStatus::Preparing | HostTaskStatus::Running => HostTaskStatus::Cancelling,
        _ => return false,
    };
    true
}

async fn changes(
    State(state): State<ServerState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> std::result::Result<Json<Vec<HostTaskFileChange>>, TaskError> {
    let record = lookup(&state, &headers, &id).await?;
    if !record.changes_available
        || record.request.execution.is_some()
        || record.request.version.is_none()
    {
        return Err(StatusCode::NOT_FOUND.into());
    }
    let artifact = changes_path(Path::new(&record.checkout))?;
    let files = tokio::task::spawn_blocking(move || -> Result<Vec<HostTaskFileChange>> {
        let parent = artifact.parent().context("missing result directory")?;
        ensure!(
            resolve_workspace(parent)? == parent
                && fs::symlink_metadata(&artifact)?.file_type().is_file(),
            "task result is not a regular file in the task directory"
        );
        Ok(serde_json::from_reader(fs::File::open(artifact)?)?)
    })
    .await
    .map_err(anyhow::Error::from)??;
    Ok(Json(files))
}

async fn lookup(
    state: &ServerState,
    headers: &HeaderMap,
    id: &str,
) -> std::result::Result<HostTaskRecord, TaskError> {
    let principal = authenticate_host(headers, state)?;
    let record = state
        .host_tasks
        .record(canonical_id(id)?)
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;
    if submitter(&principal).is_some_and(|owner| owner != record.submitted_by) {
        return Err(StatusCode::NOT_FOUND.into());
    }
    Ok(record)
}

fn canonical_id(id: &str) -> std::result::Result<String, TaskError> {
    Ok(id
        .parse::<uuid::Uuid>()
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .to_string())
}

fn validate_request(request: &HostTaskRequest) -> std::result::Result<(), TaskError> {
    if request.task.trim().is_empty()
        || request.task.len() > 65_536
        || request.source_host.trim().is_empty()
        || request.source_host.len() > 256
        || request.source_session_id.parse::<SessionId>().is_err()
    {
        return Err(TaskError::Invalid(
            "A task needs valid text and origin.".into(),
        ));
    }
    if request.execution.is_some() {
        if request.has_legacy_inputs() {
            return Err(TaskError::Invalid(
                "A Host task execution choice cannot include legacy workspace or version fields."
                    .into(),
            ));
        }
        return Ok(());
    }
    if request.legacy_snapshot.is_some()
        || !request.version.as_ref().is_some_and(|version| {
            version.sha256.len() == 64
                && version
                    .sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    {
        return Err(TaskError::Invalid(
            "A task needs valid text, origin, and an approved workspace version.".into(),
        ));
    }
    relative_working_directory(&request.working_directory)
        .map_err(|error| TaskError::Invalid(format!("{error:#}")))?;
    Ok(())
}

fn admission_paths(
    request: &HostTaskRequest,
    id: &str,
    control_dir: &Path,
) -> Result<(PathBuf, PathBuf, Option<DirectoryIdentity>)> {
    match &request.execution {
        Some(HostTaskExecution::Directory { path }) => {
            let directory = target_directory(path)?;
            ensure_separate_directory(&directory, control_dir)?;
            let identity = DirectoryIdentity::read(&directory)?;
            check_task_control_metadata(&directory, request.trust_workspace)?;
            Ok((directory.clone(), directory, Some(identity)))
        }
        // The temporary directory is allocated exclusively after claiming the task.
        Some(HostTaskExecution::Temporary) => Ok((PathBuf::new(), PathBuf::new(), None)),
        None => {
            let workspace = target_workspace(&request.workspace)?;
            let checkout = workspace
                .join(".vanora/host-tasks")
                .join(id)
                .join("checkout");
            Ok((workspace, checkout, None))
        }
    }
}

struct PreparedTask {
    checkout: PathBuf,
    working_directory: PathBuf,
    baseline: Option<host_task_files::Baseline>,
    temporary_identity: Option<DirectoryIdentity>,
}

fn prepare_task(
    record: &HostTaskRecord,
    cancellation: &CancellationToken,
    control_dir: &Path,
    identity: Option<DirectoryIdentity>,
) -> Result<PreparedTask> {
    ensure!(
        !cancellation.is_cancelled(),
        "Host task preparation was cancelled"
    );
    let request = &record.request;
    let (checkout, working_directory, baseline, temporary_identity) = match &request.execution {
        Some(HostTaskExecution::Directory { path }) => {
            let directory = target_directory(path)?;
            ensure_separate_directory(&directory, control_dir)?;
            identity
                .context("missing approved Host task directory identity")?
                .verify(&directory)?;
            check_task_control_metadata(&directory, request.trust_workspace)?;
            (directory.clone(), directory, None, None)
        }
        Some(HostTaskExecution::Temporary) => {
            let (directory, identity) = create_temporary_directory(&record.id, control_dir)?;
            (directory.clone(), directory, None, Some(identity))
        }
        None => {
            let workspace = Path::new(&record.workspace);
            let checkout = PathBuf::from(&record.checkout);
            let version = request
                .version
                .as_ref()
                .context("missing approved Host task version")?;
            create_checked_path(workspace, &checkout, true)?;
            let baseline =
                host_task_files::prepare_with_cancel(workspace, &checkout, version, || {
                    cancellation.is_cancelled()
                })?;
            let directory = checkout.join(relative_working_directory(&request.working_directory)?);
            ensure!(
                resolve_workspace(&directory)? == directory && directory.is_dir(),
                "The selected task working directory must exist within the verified workspace."
            );
            (checkout, directory, Some(baseline), None)
        }
    };
    Ok(PreparedTask {
        checkout,
        working_directory,
        baseline,
        temporary_identity,
    })
}

fn relative_working_directory(path: &str) -> Result<PathBuf> {
    if path.is_empty() {
        return Ok(PathBuf::new());
    }
    ensure!(
        path.len() <= 4096
            && path.split('/').all(|part| {
                !part.is_empty()
                    && !matches!(part, "." | "..")
                    && !part.eq_ignore_ascii_case(".git")
                    && !part.eq_ignore_ascii_case(".vanora")
                    && !part.contains(['\\', ':', '\0'])
            }),
        "Use a directory within the project, relative to its root, with forward slashes."
    );
    Ok(PathBuf::from(path))
}

fn target_workspace(path: &str) -> Result<PathBuf> {
    let path = Path::new(path);
    ensure!(
        path.is_absolute(),
        "Select an absolute workspace path on this Host."
    );
    let resolved = resolve_workspace(path)
        .with_context(|| format!("resolve Host workspace {}", path.display()))?;
    ensure!(
        resolved.is_dir(),
        "The target workspace must be an existing directory."
    );
    ensure!(
        path == resolved,
        "The workspace target changed. Select its current path and confirm again."
    );
    Ok(resolved)
}

fn create_temporary_directory(
    id: &str,
    control_dir: &Path,
) -> Result<(PathBuf, DirectoryIdentity)> {
    #[cfg(not(windows))]
    let scratch = {
        let scratch = std::env::temp_dir();
        ensure!(
            scratch.is_absolute(),
            "Host temporary storage must be absolute"
        );
        resolve_workspace(&scratch).context("resolve Host temporary storage")?
    };
    #[cfg(windows)]
    let scratch = {
        // Keep delegated checkouts outside the profile’s private AppData tree.
        let profile = std::env::var_os("USERPROFILE")
            .filter(|profile| !profile.is_empty())
            .context("Host temporary storage needs a local Windows user profile")?;
        let profile = Path::new(&profile);
        ensure!(
            profile.is_absolute(),
            "The Windows user profile path must be absolute"
        );
        let home = resolve_workspace(profile)?;
        let scratch = home.join("Vanora-Host-Tasks");
        check_target_directory_path(&path_string(&scratch)?)?;
        ensure!(
            !scratch.starts_with(control_dir),
            "Host temporary storage overlaps Core control data"
        );
        match fs::create_dir(&scratch) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("create Host temporary storage"),
        }
        scratch
    };
    target_directory(&path_string(&scratch)?)?;
    ensure!(
        !scratch.starts_with(control_dir),
        "Host temporary storage overlaps Core control data"
    );
    let directory = tempfile::Builder::new()
        .prefix(&format!("vanora-host-task-{id}-"))
        .tempdir_in(&scratch)
        .context("create an empty Host task directory")?;
    let identity = DirectoryIdentity::read(directory.path())?;
    // A retained task is inspectable after shutdown. Only the Host's storage
    // policy, not task cancellation or a Core restart, removes scratch files.
    Ok((directory.keep(), identity))
}

fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .context("Host task path must be Unicode")
}

fn create_checked_path(workspace: &Path, target: &Path, require_new: bool) -> Result<()> {
    let found_workspace = resolve_workspace(workspace)?;
    ensure!(
        found_workspace == workspace,
        "target workspace changed after admission"
    );
    let relative = target.strip_prefix(workspace)?;
    let mut current = workspace.to_owned();
    for component in relative.components() {
        current.push(component);
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    && (!require_new || current != target) => {}
            Err(error) => {
                return Err(error).with_context(|| format!("create {}", current.display()));
            }
        }
        ensure!(
            fs::symlink_metadata(&current)?.file_type().is_dir()
                && resolve_workspace(&current)? == current,
            "task directory {} resolves outside its selected location",
            current.display()
        );
    }
    Ok(())
}

fn changes_path(checkout: &Path) -> Result<PathBuf> {
    Ok(checkout
        .parent()
        .context("missing task directory")?
        .join(CHANGES_FILE))
}

fn collect_changes(checkout: &Path, baseline: &host_task_files::Baseline) -> Result<(bool, usize)> {
    let review = host_task_files::changes(checkout, baseline)?;
    if review.files.is_empty() {
        return Ok((false, review.omitted_entries));
    }
    let path = changes_path(checkout)?;
    let mut temp =
        tempfile::NamedTempFile::new_in(path.parent().context("missing result directory")?)?;
    serde_json::to_writer(&mut temp, &review.files)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    crate::file_replace::persist_new(temp, &path)?;
    Ok((true, review.omitted_entries))
}

async fn abort_session(session: &SessionHandle) {
    let _ = session
        .request(RpcInputRecord::Command(RpcCommand::Abort { id: None }))
        .await;
}

async fn last_assistant_text(session: &SessionHandle) -> Option<String> {
    let response = session
        .request(RpcInputRecord::Command(RpcCommand::GetLastAssistantText {
            id: None,
        }))
        .await
        .ok()??;
    let RpcOutputRecord::Response(response) = response else {
        return None;
    };
    let result = response.data?;
    Some(
        result
            .get("text")?
            .as_str()?
            .chars()
            .take(MAX_RESULT_CHARS)
            .collect(),
    )
}

enum TaskError {
    Status(StatusCode),
    Invalid(String),
    Conflict,
    Internal(anyhow::Error),
}

impl From<StatusCode> for TaskError {
    fn from(status: StatusCode) -> Self {
        Self::Status(status)
    }
}

impl From<anyhow::Error> for TaskError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

impl IntoResponse for TaskError {
    fn into_response(self) -> Response {
        match self {
            Self::Status(status) => status.into_response(),
            Self::Invalid(message) => session_http_error_response(
                StatusCode::BAD_REQUEST,
                "host_task_invalid",
                &message,
                false,
            ),
            Self::Conflict => session_http_error_response(
                StatusCode::CONFLICT,
                "host_task_conflict",
                "This Host task ID is already in use with different input.",
                false,
            ),
            Self::Internal(error) => {
                eprintln!("vanora: Host task operation: {error:#}");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    }
}
