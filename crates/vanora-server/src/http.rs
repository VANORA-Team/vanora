//! Axum server setup, session HTTP routes, and HTTP error mapping.

use anyhow::{Result, bail};
use axum::{
    Json, Router, extract::Path, extract::Query, extract::State, http::HeaderMap,
    http::HeaderValue, http::StatusCode, http::header, response::IntoResponse, response::Response,
    routing::delete, routing::get, routing::post, routing::put,
};
use axum_server::tls_rustls::RustlsConfig;
use serde::Deserialize;
use serde_json::json;
use std::{future::Future, num::NonZeroUsize, pin::Pin, sync::Arc};
use tokio::{net::TcpListener, sync::broadcast, sync::oneshot};
use vanora_core::{EntryId, ImageContent, SessionForkPosition, SessionId, SessionSnapshot};
use vanora_protocol::{PROTOCOL_VERSION, SessionArchiveResponse};

use crate::access::{AuthenticatedPrincipal, active_grant_for_connection};
use crate::durable::DurableManager;
use crate::grants::{SessionGrant, SessionGrantId, SessionGrantPermission, SessionGrantStore};
use crate::sessions::{ForkSessionError, SessionHandle, SessionManager};
use crate::{SessionAccessError, authenticate, authorize};

use crate::access::{access_info, create_session_grant, list_session_grants, revoke_session_grant};
use crate::durable::{
    abort_durable_task, deliver_durable_signal, durable_task_kinds, get_durable_entries,
    get_durable_submission, get_durable_task, list_durable_tasks, submit_durable_task,
};
use crate::remote::session_websocket;
use crate::{session_export, session_history, session_requests};

use anyhow::Context;
use std::str::FromStr;
use std::time::Duration;

pub(crate) const SESSION_ERROR_CODE_HEADER: &str = "x-vanora-error-code";
const MIN_OWNER_TOKEN_LENGTH: usize = 32;
const SERVER_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

/// Identify terminal access failures and retryable restoration errors.
pub(crate) fn session_access_error_response(error: SessionAccessError) -> Response {
    let (status, code, retryable) = match &error {
        SessionAccessError::NotFound(_) => (StatusCode::NOT_FOUND, "session_not_found", false),
        SessionAccessError::Archived(_) => (StatusCode::CONFLICT, "session_archived", false),
        SessionAccessError::Failed(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "session_restore_failed",
            true,
        ),
    };
    session_http_error_response(status, code, &error.to_string(), retryable)
}

pub(crate) fn session_http_error_response(
    status: StatusCode,
    code: &'static str,
    message: &str,
    retryable: bool,
) -> Response {
    let mut response = (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message,
                "retryable": retryable,
            }
        })),
    )
        .into_response();
    // An upgrade client may have only read the headers when it sees the
    // rejection. Keep the failure code available without the JSON body.
    response
        .headers_mut()
        .insert(SESSION_ERROR_CODE_HEADER, HeaderValue::from_static(code));
    if retryable {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    response
}

#[derive(Clone)]
pub(crate) struct ServerState {
    pub(crate) sessions: SessionManager,
    pub(crate) durable: Option<DurableManager>,
    pub(crate) owner_token: Arc<str>,
    pub(crate) grants: Arc<SessionGrantStore>,
    pub(crate) grant_revocations: broadcast::Sender<SessionGrantId>,
}

impl ServerState {
    pub(crate) fn durable(&self) -> Result<&DurableManager, StatusCode> {
        self.durable.as_ref().ok_or(StatusCode::NOT_FOUND)
    }
}

/// A validated rustls certificate and private key pair for the server.
///
/// Construct this before binding a non-loopback listener so malformed or
/// mismatched PEM files cannot leave a network socket open without TLS.
pub struct TlsConfig(RustlsConfig);

impl TlsConfig {
    /// Load and validate a PEM certificate chain and private key.
    pub async fn from_pem_files(
        certificate: impl AsRef<std::path::Path>,
        private_key: impl AsRef<std::path::Path>,
    ) -> Result<Self> {
        let config = RustlsConfig::from_pem_file(certificate, private_key)
            .await
            .context("load and validate Vanora TLS certificate and private key")?;
        Ok(Self(config))
    }
}

/// Run the HTTP/WebSocket server without TLS.
///
/// The listener must be loopback-only. Use [`serve_tls`] for a remote listener.
/// Every session route requires the configured bearer token. Browser-origin
/// WebSocket upgrades are rejected; native clients negotiate `vanora.v4`.
pub async fn serve(
    listener: TcpListener,
    sessions: SessionManager,
    durable: DurableManager,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
) -> Result<()> {
    serve_inner(
        listener,
        sessions,
        Some(durable),
        owner_token,
        grants_database,
        None,
    )
    .await
}

/// Run the HTTP/WebSocket server without Durable task routes or its scheduler.
///
/// This is the graceful-degradation path for hosts where the optional Durable
/// store cannot be opened. Session APIs continue to work normally.
pub async fn serve_without_durable(
    listener: TcpListener,
    sessions: SessionManager,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
) -> Result<()> {
    serve_inner(listener, sessions, None, owner_token, grants_database, None).await
}

/// Run the HTTPS/WebSocket server with a previously validated TLS key pair.
///
/// Use [`TlsConfig::from_pem_files`] before binding the listener. A non-loopback
/// listener is rejected unless this TLS configuration is supplied.
pub async fn serve_tls(
    listener: TcpListener,
    sessions: SessionManager,
    durable: DurableManager,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
    tls: TlsConfig,
) -> Result<()> {
    serve_inner(
        listener,
        sessions,
        Some(durable),
        owner_token,
        grants_database,
        Some(tls),
    )
    .await
}

/// Run the HTTPS/WebSocket server without Durable task routes or its scheduler.
pub async fn serve_tls_without_durable(
    listener: TcpListener,
    sessions: SessionManager,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
    tls: TlsConfig,
) -> Result<()> {
    serve_inner(
        listener,
        sessions,
        None,
        owner_token,
        grants_database,
        Some(tls),
    )
    .await
}

async fn serve_inner(
    listener: TcpListener,
    sessions: SessionManager,
    durable: Option<DurableManager>,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
    tls: Option<TlsConfig>,
) -> Result<()> {
    let address = listener
        .local_addr()
        .context("read Vanora server listener address")?;
    if !address.ip().is_loopback() && tls.is_none() {
        bail!("Vanora server requires HTTPS/TLS for non-loopback listeners, got {address}");
    }
    validate_owner_token(&owner_token)?;
    sessions.supervisor.ensure_rpc_request_store()?;
    let sessions_for_shutdown = sessions.clone();
    let grants = SessionGrantStore::open(grants_database)?;
    let (grant_revocations, _) = broadcast::channel(32);

    let scheduler_durable = durable.clone();
    let state = ServerState {
        sessions,
        durable,
        owner_token: Arc::from(owner_token),
        grants: Arc::new(grants),
        grant_revocations,
    };
    let shutdown_signal = shutdown_signal()?;
    let mut app = Router::new()
        .route("/v2/health", get(health))
        .route("/v2/models", get(list_models))
        .route("/v2/access", get(access_info))
        .route("/v2/sessions", get(list_sessions).post(create_session))
        .route(
            "/v2/session-requests",
            post(session_requests::request_session),
        )
        .route(
            "/v2/sessions/{session_id}/archive",
            put(archive_session).delete(restore_session),
        )
        .route(
            "/v2/sessions/{session_id}/snapshot",
            get(get_session_snapshot),
        )
        .route(
            "/v2/sessions/{session_id}/snapshot/recent",
            get(session_history::get_recent_snapshot),
        )
        .route(
            "/v2/sessions/{session_id}/history",
            get(session_history::get_older_page),
        )
        .route(
            "/v2/sessions/{session_id}/export.html",
            get(session_export::download_html),
        )
        .route("/v2/sessions/{session_id}/fork", post(fork_session))
        .route(
            "/v2/sessions/{session_id}/grants",
            get(list_session_grants).post(create_session_grant),
        )
        .route("/v2/grants/{grant_id}", delete(revoke_session_grant))
        .route("/v2/sessions/{session_id}/ws", get(session_websocket));
    if scheduler_durable.is_some() {
        app = app
            .route("/v2/durable/task-kinds", get(durable_task_kinds))
            .route(
                "/v2/durable/tasks",
                get(list_durable_tasks).post(submit_durable_task),
            )
            .route(
                "/v2/durable/tasks/{task_id}",
                get(get_durable_task).delete(abort_durable_task),
            )
            .route(
                "/v2/durable/tasks/{task_id}/signals",
                post(deliver_durable_signal),
            )
            .route(
                "/v2/durable/submissions/{submission_id}",
                get(get_durable_submission),
            )
            .route(
                "/v2/durable/conversations/{conversation_id}/entries",
                get(get_durable_entries),
            );
    }
    let app = app.with_state(state);
    let (durable_shutdown, durable_shutdown_rx) = tokio::sync::watch::channel(false);
    let server: Pin<Box<dyn Future<Output = Result<()>> + Send>> = match tls {
        Some(tls) => {
            let listener = listener
                .into_std()
                .context("convert bound Vanora listener for HTTPS")?;
            Box::pin(async move {
                let handle = axum_server::Handle::new();
                let shutdown_handle = handle.clone();
                let server = axum_server::from_tcp_rustls(listener, tls.0)
                    .context("create Vanora HTTPS listener")?
                    .handle(handle)
                    .serve(app.into_make_service());
                tokio::pin!(server);
                tokio::select! {
                    result = &mut server => {
                        result.context("serve Vanora HTTPS/WebSocket API")
                    }
                    _ = shutdown_signal => {
                        shutdown_handle.graceful_shutdown(Some(SERVER_SHUTDOWN_GRACE));
                        server.await.context("serve Vanora HTTPS/WebSocket API")
                    }
                }
            })
        }
        None => Box::pin(async move {
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let server = std::future::IntoFuture::into_future(
                axum::serve(listener, app).with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                }),
            );
            tokio::pin!(server);
            tokio::select! {
                result = &mut server => {
                    result.context("serve Vanora HTTP/WebSocket API")
                }
                _ = shutdown_signal => {
                    let _ = shutdown_tx.send(());
                    match tokio::time::timeout(SERVER_SHUTDOWN_GRACE, &mut server).await {
                        Ok(result) => result.context("serve Vanora HTTP/WebSocket API"),
                        Err(_) => bail!("Vanora HTTP/WebSocket server did not stop within {SERVER_SHUTDOWN_GRACE:?}"),
                    }
                }
            }
        }),
    };
    let mut server = tokio::spawn(server);
    let scheduler = async move {
        match scheduler_durable {
            Some(durable) => durable.run_forever(durable_shutdown_rx).await,
            None => {
                let mut shutdown = durable_shutdown_rx;
                loop {
                    if *shutdown.borrow() {
                        break;
                    }
                    if shutdown.changed().await.is_err() {
                        break;
                    }
                }
                Ok(())
            }
        }
    };
    tokio::pin!(scheduler);
    enum ServerExit {
        Api(std::result::Result<Result<()>, tokio::task::JoinError>),
        Scheduler(Result<()>),
    }
    let exit = tokio::select! {
        result = &mut server => ServerExit::Api(result),
        result = &mut scheduler => ServerExit::Scheduler(result),
    };
    let (server_result, completed_scheduler) = match exit {
        ServerExit::Api(Ok(result)) => (result, None),
        ServerExit::Api(Err(error)) => {
            (Err(error).context("join Vanora server listener task"), None)
        }
        ServerExit::Scheduler(result) => {
            server.abort();
            let _ = server.await;
            (
                Err(anyhow::anyhow!(
                    "server Durable scheduler stopped before server shutdown"
                )),
                Some(result.context("run server Durable scheduler")),
            )
        }
    };
    let worker_shutdown = sessions_for_shutdown.shutdown_workers().await;
    durable_shutdown.send_replace(true);
    let scheduler_shutdown = match completed_scheduler {
        Some(result) => result,
        None => scheduler.await.context("run server Durable scheduler"),
    };
    worker_shutdown.context("stop Vanora session workers")?;
    scheduler_shutdown?;
    server_result
}

#[cfg(unix)]
fn shutdown_signal() -> Result<impl Future<Output = ()> + Send + 'static> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("register Vanora server SIGTERM handler")?;
    Ok(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
    })
}

#[cfg(not(unix))]
fn shutdown_signal() -> Result<impl Future<Output = ()> + Send + 'static> {
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

/// Validate a token before binding the server, including tokens supplied by an
/// environment variable. Generated UUID v4 tokens meet the length requirement.
pub fn validate_owner_token(token: &str) -> Result<()> {
    if token.len() < MIN_OWNER_TOKEN_LENGTH
        || !token.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
    {
        bail!(
            "server bearer tokens must contain at least {MIN_OWNER_TOKEN_LENGTH} visible ASCII characters"
        );
    }
    Ok(())
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "protocolVersion": PROTOCOL_VERSION,
    }))
}

async fn list_models(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let principal = authenticate(&headers, &state)?;
    if matches!(
        principal,
        AuthenticatedPrincipal::Grant {
            grant: SessionGrant {
                permission: SessionGrantPermission::View,
                ..
            },
            ..
        }
    ) {
        return Err(StatusCode::FORBIDDEN);
    }
    let models = state
        .sessions
        .available_models()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "models": models,
    })))
}

#[derive(Deserialize)]
struct SessionListQuery {
    #[serde(default)]
    archived: bool,
}

async fn list_sessions(
    State(state): State<ServerState>,
    Query(query): Query<SessionListQuery>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let principal = authenticate(&headers, &state)?;
    let session_summaries = match principal {
        AuthenticatedPrincipal::Owner => state
            .sessions
            .session_summaries_for(query.archived)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        AuthenticatedPrincipal::Grant { bearer_token, .. } => {
            if query.archived {
                return Err(StatusCode::FORBIDDEN);
            }
            let summaries = state
                .grants
                .list_session_ids_for_token(&bearer_token)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .into_iter()
                .map(|session_id| {
                    state
                        .sessions
                        .session_summary(session_id)
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            summaries
                .into_iter()
                .filter(|summary| summary.archived_at_ms.is_none())
                .collect()
        }
    };
    let sessions = session_summaries
        .iter()
        .map(|summary| summary.session_id.clone())
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessions": sessions,
        "sessionSummaries": session_summaries,
    })))
}

pub(crate) async fn create_session(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let session = state
        .sessions
        .create_session()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(created_session_response(session.session_id()))
}

pub(crate) fn created_session_response(session_id: SessionId) -> Json<serde_json::Value> {
    Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessionId": session_id.to_string(),
    }))
}

pub(crate) async fn archive_session(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<SessionArchiveResponse>, SessionHttpError> {
    set_session_archive(&state, &session_id, &headers, true).await
}

pub(crate) async fn restore_session(
    State(state): State<ServerState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<SessionArchiveResponse>, SessionHttpError> {
    set_session_archive(&state, &session_id, &headers, false).await
}

async fn set_session_archive(
    state: &ServerState,
    raw_session_id: &str,
    headers: &HeaderMap,
    archive: bool,
) -> Result<Json<SessionArchiveResponse>, SessionHttpError> {
    authorize(headers, &state.owner_token)?;
    let session_id =
        parse_session_id(raw_session_id).map_err(|_| SessionHttpError::InvalidSessionId)?;
    let archived_at_ms = state
        .sessions
        .set_archived(session_id, archive)
        .await
        .map_err(SessionHttpError::Access)?;
    Ok(Json(SessionArchiveResponse {
        protocol_version: PROTOCOL_VERSION,
        session_id: session_id.to_string(),
        archived_at_ms,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForkSessionRequest {
    #[serde(default)]
    entry_id: Option<String>,
    #[serde(default)]
    position: Option<SessionForkPosition>,
}

pub(crate) async fn fork_session(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<ForkSessionRequest>,
) -> Result<Json<serde_json::Value>, SessionHttpError> {
    authorize(&headers, &state.owner_token)?;
    let source_id = SessionId::from_str(&raw_session_id).map_err(|_| StatusCode::NOT_FOUND)?;
    let entry_id = request
        .entry_id
        .as_deref()
        .map(EntryId::from_str)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let (session, selected_text, selected_images) = state
        .sessions
        .fork_session(source_id, entry_id, request.position)
        .await
        .map_err(|error| fork_session_http_error(source_id, error))?;
    Ok(forked_session_response(
        source_id,
        session.session_id(),
        selected_text,
        selected_images,
    ))
}

pub(crate) fn fork_session_http_error(
    source_id: SessionId,
    error: ForkSessionError,
) -> SessionHttpError {
    match error {
        ForkSessionError::NotFound => StatusCode::NOT_FOUND.into(),
        ForkSessionError::Archived => {
            SessionHttpError::Access(SessionAccessError::Archived(source_id))
        }
        ForkSessionError::InvalidTarget => StatusCode::BAD_REQUEST.into(),
        ForkSessionError::Busy => StatusCode::CONFLICT.into(),
        ForkSessionError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR.into(),
    }
}

pub(crate) fn forked_session_response(
    source_id: SessionId,
    session_id: SessionId,
    selected_text: Option<String>,
    selected_images: Vec<ImageContent>,
) -> Json<serde_json::Value> {
    let mut response = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sourceSessionId": source_id.to_string(),
        "sessionId": session_id.to_string(),
    });
    if let Some(selected_text) = selected_text {
        response["selectedText"] = json!(selected_text);
    }
    if !selected_images.is_empty() {
        response["selectedImages"] = json!(selected_images);
    }
    Json(response)
}

pub(crate) fn parse_session_id(raw_session_id: &str) -> Result<SessionId, StatusCode> {
    SessionId::from_str(raw_session_id).map_err(|_| StatusCode::NOT_FOUND)
}

pub(crate) enum SessionHttpError {
    InvalidSessionId,
    EntryNotFound,
    Status(StatusCode),
    Access(SessionAccessError),
}

impl From<StatusCode> for SessionHttpError {
    fn from(status: StatusCode) -> Self {
        Self::Status(status)
    }
}

impl IntoResponse for SessionHttpError {
    fn into_response(self) -> Response {
        match self {
            Self::InvalidSessionId => session_http_error_response(
                StatusCode::NOT_FOUND,
                "session_not_found",
                "Invalid session ID",
                false,
            ),
            Self::EntryNotFound => session_http_error_response(
                StatusCode::NOT_FOUND,
                "session_entry_not_found",
                "The history cursor was not found in this session",
                false,
            ),
            Self::Status(status) => status.into_response(),
            Self::Access(error) => session_access_error_response(error),
        }
    }
}

async fn get_session_snapshot(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    read_http_session_snapshot(state, raw_session_id, headers, None).await
}

pub(crate) async fn read_http_session_snapshot(
    state: ServerState,
    raw_session_id: String,
    headers: HeaderMap,
    recent_limit: Option<NonZeroUsize>,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate(&headers, &state)?;
    let session = attach_http_session(&state, &principal, &raw_session_id).await?;
    let snapshot = session.snapshot_with_history_limit(recent_limit).await;
    // A grant can expire or be revoked while the worker is producing data.
    recheck_session_grant(&principal, session.session_id(), &state.grants)?;
    let snapshot =
        snapshot.map_err(|error| SessionHttpError::Access(SessionAccessError::Failed(error)))?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(snapshot)).into_response())
}

pub(crate) async fn attach_http_session(
    state: &ServerState,
    principal: &AuthenticatedPrincipal,
    raw_session_id: &str,
) -> Result<SessionHandle, SessionHttpError> {
    let session_id = authorize_http_session_id(principal, raw_session_id)?;
    let session = state
        .sessions
        .attach_session(session_id)
        .await
        .map_err(SessionHttpError::Access)?;
    recheck_session_grant(principal, session_id, &state.grants)?;
    Ok(session)
}

pub(crate) fn authorize_http_session_id(
    principal: &AuthenticatedPrincipal,
    raw_session_id: &str,
) -> Result<SessionId, SessionHttpError> {
    let session_id =
        parse_session_id(raw_session_id).map_err(|_| SessionHttpError::InvalidSessionId)?;
    if let AuthenticatedPrincipal::Grant { grant, .. } = principal
        && grant.session_id != session_id
    {
        return Err(StatusCode::FORBIDDEN.into());
    }
    Ok(session_id)
}

pub(crate) async fn read_saved_http_session<T: Send + 'static>(
    state: &ServerState,
    principal: &AuthenticatedPrincipal,
    session_id: SessionId,
    read: impl FnOnce(SessionSnapshot) -> Result<T, SessionHttpError> + Send + 'static,
) -> Result<T, SessionHttpError> {
    let sessions = state.sessions.clone();
    let result = tokio::task::spawn_blocking(move || {
        ensure_active_saved_session(&sessions, session_id)?;
        let snapshot = sessions
            .store
            .load(session_id)
            .map_err(SessionAccessError::from)
            .map_err(saved_session_access_error)?;
        read(snapshot)
    })
    .await;
    // Reading saved history can outlast a grant or overlap archival.
    recheck_session_grant(principal, session_id, &state.grants)?;
    ensure_active_saved_session(&state.sessions, session_id)?;
    result.map_err(|error| saved_session_access_error(SessionAccessError::Failed(error.into())))?
}

fn ensure_active_saved_session(
    sessions: &SessionManager,
    session_id: SessionId,
) -> Result<(), SessionHttpError> {
    match sessions.archived_at(session_id) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(SessionHttpError::Access(SessionAccessError::Archived(
            session_id,
        ))),
        Err(error) => Err(saved_session_access_error(SessionAccessError::Failed(
            error,
        ))),
    }
}

pub(crate) fn saved_session_access_error(error: SessionAccessError) -> SessionHttpError {
    match error {
        SessionAccessError::Failed(error) => {
            eprintln!("vanora: read saved session: {error:#}");
            SessionHttpError::Access(SessionAccessError::Failed(anyhow::anyhow!(
                "could not read the saved session"
            )))
        }
        error => SessionHttpError::Access(error),
    }
}

fn recheck_session_grant(
    principal: &AuthenticatedPrincipal,
    session_id: SessionId,
    grants: &SessionGrantStore,
) -> Result<(), StatusCode> {
    if matches!(principal, AuthenticatedPrincipal::Grant { .. })
        && active_grant_for_connection(principal, session_id, grants)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .is_none()
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(())
}

pub(crate) fn ensure_session_exists(
    sessions: &SessionManager,
    session_id: SessionId,
) -> Result<(), StatusCode> {
    let session_ids = sessions
        .session_ids()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if session_ids.contains(&session_id) {
        Ok(())
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}
