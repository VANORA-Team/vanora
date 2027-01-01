//! Axum server setup, session HTTP routes, and HTTP error mapping.

use crate::protocol::{
    MAX_SESSION_IMPORT_BYTES, PROTOCOL_VERSION, ProjectPluginTrust, ProjectPluginTrustUpdate,
    SessionArchiveResponse, SessionListItem, host_task::HostTaskRecord,
};
use crate::runtime::{
    EntryId, ImageContent, SessionForkPosition, SessionId, SessionSnapshot, SessionStore,
};
use anyhow::{Result, bail};
use axum::{
    Json, Router, body::Bytes, extract::DefaultBodyLimit, extract::FromRequest, extract::Path,
    extract::Query, extract::Request, extract::State, http::HeaderMap, http::HeaderValue,
    http::StatusCode, http::header, response::IntoResponse, response::Response, routing::delete,
    routing::get, routing::patch, routing::post, routing::put,
};
use axum_server::tls_rustls::RustlsConfig;
use serde::Deserialize;
use serde_json::json;
use std::{future::Future, num::NonZeroUsize, pin::Pin, sync::Arc};
use tokio::{net::TcpListener, sync::broadcast, sync::oneshot};

use crate::remote::relay::TaskReports;
use crate::server::access::{AuthenticatedPrincipal, authenticate_host, authorize_host_session};
use crate::server::durable::DurableManager;
use crate::server::grants::{
    SessionGrant, SessionGrantId, SessionGrantPermission, SessionGrantStore,
};
use crate::server::sessions::{
    ChangeSavedModelError, ForkSessionError, SessionHandle, SessionImportError,
};
use crate::server::{SessionAccessError, SessionService, authenticate};
use crate::service::access::{RecheckError, recheck_session_access};
use crate::service::connection::ConnectionQueueMetrics;
use crate::service::local_plugin::LocalPluginRegistry;

use crate::server::access::{
    access_info, create_session_grant, list_session_grants, revoke_session_grant,
};
use crate::server::durable::{
    abort_durable_task, deliver_durable_signal, durable_task_kinds, get_durable_entries,
    get_durable_submission, get_durable_task, list_durable_tasks, submit_durable_task,
};
use crate::server::multiplex::connection_websocket;
use crate::server::remote::session_websocket;
use crate::server::{https, session_export, session_history, session_requests};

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
        SessionAccessError::InUse(_) => (StatusCode::CONFLICT, "session_in_use", false),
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
    // A peer requesting an upgrade may have only read the headers when it sees the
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
    pub(crate) im: Option<Arc<crate::im::managed::ManagedIm>>,
    pub(crate) sessions: SessionService,
    pub(crate) host_tasks: crate::server::host_tasks::HostTasks,
    pub(crate) durable: Option<DurableManager>,
    pub(crate) owner_token: Arc<str>,
    pub(crate) lan_pairing: Option<Arc<crate::server::pairing::PairingDiscovery>>,
    pub(crate) grants: Arc<SessionGrantStore>,
    pub(crate) provider_auth: Arc<tokio::sync::Semaphore>,
    pub(crate) grant_revocations: broadcast::Sender<SessionGrantId>,
    pub(crate) downloads: Arc<session_export::DownloadSlots>,
    pub(crate) local_plugins: LocalPluginRegistry,
    pub(crate) ws_queues: Arc<ConnectionQueueMetrics>,
}

impl ServerState {
    pub(crate) fn durable(&self) -> Result<&DurableManager, StatusCode> {
        self.durable.as_ref().ok_or(StatusCode::NOT_FOUND)
    }
}

/// The queue the account Relay host sends task reports from, filled by the
/// sessions of this server.
fn relay_task_reports(sessions: &SessionService) -> Arc<TaskReports> {
    let reports = Arc::new(TaskReports::default());
    sessions
        .supervisor
        .report_tasks_to(Arc::clone(&reports) as Arc<_>);
    reports
}

#[cfg(test)]
pub(crate) fn lan_state_for_test(
    sessions: SessionService,
    grants_database: &std::path::Path,
) -> Result<ServerState> {
    let core = sessions.supervisor.core_database(grants_database)?;
    let (grant_revocations, _) = broadcast::channel(32);
    let task_reports = relay_task_reports(&sessions);
    let local_plugins = sessions.supervisor.local_plugins();
    Ok(ServerState {
        im: None,
        sessions,
        host_tasks: crate::server::host_tasks::HostTasks::open(core.clone())?,
        durable: None,
        owner_token: Arc::from("test-lan-owner-token-for-workspace-access"),
        lan_pairing: Some(Arc::new(crate::server::pairing::PairingDiscovery::new(
            std::net::SocketAddr::from(([192, 168, 1, 1], 7717)),
            [],
            grants_database,
            rcgen::generate_simple_self_signed(vec!["192.168.1.1".into()])?
                .cert
                .pem(),
            task_reports,
        )?)),
        grants: Arc::new(SessionGrantStore::open_in(core)?),
        provider_auth: Arc::new(tokio::sync::Semaphore::new(1)),
        grant_revocations,
        downloads: Arc::default(),
        local_plugins,
        ws_queues: Arc::new(ConnectionQueueMetrics::default()),
    })
}

/// A validated rustls certificate and private key pair for the server.
///
/// Construct this before binding a non-loopback listener so malformed or
/// mismatched PEM files cannot leave a network socket open without TLS.
pub struct TlsConfig(RustlsConfig, String);

impl TlsConfig {
    /// Load and validate a PEM certificate chain and private key.
    pub async fn from_pem_files(
        certificate: impl AsRef<std::path::Path>,
        private_key: impl AsRef<std::path::Path>,
    ) -> Result<Self> {
        let pem = tokio::fs::read_to_string(certificate.as_ref()).await?;
        let config = RustlsConfig::from_pem_file(certificate, private_key)
            .await
            .context("load and validate Vanora TLS certificate and private key")?;
        let begin = "-----BEGIN CERTIFICATE-----";
        let end = "-----END CERTIFICATE-----";
        let (_, body) = pem.split_once(begin).context("missing TLS certificate")?;
        let (leaf, _) = body.split_once(end).context("incomplete TLS certificate")?;
        Ok(Self(config, format!("{begin}{leaf}{end}\n")))
    }
}

/// Run the HTTP/WebSocket server without TLS.
///
/// The listener must be loopback-only. Use [`serve_tls`] for a remote listener.
/// Every session route requires the configured bearer token. Browser-origin
/// WebSocket upgrades are rejected; native peers negotiate `vanora.v4`.
pub async fn serve(
    listener: TcpListener,
    sessions: SessionService,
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
        ServeOptions::default(),
    )
    .await
}

/// Run the HTTP/WebSocket server without Durable task routes or its scheduler.
///
/// This is the graceful-degradation path for hosts where the optional Durable
/// store cannot be opened. Session APIs continue to work normally.
pub async fn serve_without_durable(
    listener: TcpListener,
    sessions: SessionService,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
) -> Result<()> {
    serve_inner(
        listener,
        sessions,
        None,
        owner_token,
        grants_database,
        ServeOptions::default(),
    )
    .await
}

/// Run the HTTPS/WebSocket server with a previously validated TLS key pair.
///
/// Use [`TlsConfig::from_pem_files`] before binding the listener. A non-loopback
/// listener is rejected unless this TLS configuration is supplied.
pub async fn serve_tls(
    listener: TcpListener,
    sessions: SessionService,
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
        ServeOptions {
            tls: Some(tls),
            ..ServeOptions::default()
        },
    )
    .await
}

/// Run the HTTPS/WebSocket server without Durable task routes or its scheduler.
pub async fn serve_tls_without_durable(
    listener: TcpListener,
    sessions: SessionService,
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
        ServeOptions {
            tls: Some(tls),
            ..ServeOptions::default()
        },
    )
    .await
}

/// Run Core with device pairing over direct TLS or Relay.
pub async fn serve_lan(
    listener: TcpListener,
    sessions: SessionService,
    durable: Option<DurableManager>,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
    tls: TlsConfig,
) -> Result<()> {
    serve_inner(
        listener,
        sessions,
        durable,
        owner_token,
        grants_database,
        ServeOptions {
            tls: Some(tls),
            lan_pairing: true,
            ..ServeOptions::default()
        },
    )
    .await
}

/// A future whose completion stops a Core.
pub type ShutdownTrigger = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// What [`serve_inner`] starts beyond the bound listener.
#[derive(Default)]
pub struct ServeOptions {
    /// Restore the local daemon’s opted-in chat accounts.
    pub manage_im: bool,
    /// Serve HTTPS instead of plain HTTP. Required for non-loopback listeners.
    pub tls: Option<TlsConfig>,
    /// Expose device pairing over direct TLS and Relay.
    pub lan_pairing: bool,
    /// Additional LAN listeners sharing the Core's port.
    pub lan_listeners: Vec<TcpListener>,
    /// The local endpoints that this Core's discovery file names.
    ///
    /// Without them a Core has no local endpoint on Windows. On Unix one that
    /// listens on loopback makes its own.
    pub local_endpoints: Option<crate::server::ipc::PreparedEndpoints>,
    /// Stop when this completes instead of on the process's stop signals.
    ///
    /// A Core embedded in another program, such as the terminal UI's
    /// `--no-daemon` mode, stops with that program. It must not take the
    /// program's Ctrl+C, nor answer `vanora daemon stop`, which is meant for
    /// the shared Core.
    pub shutdown: Option<ShutdownTrigger>,
}

/// Start the Core server on an already-bound listener with explicit options.
///
/// The CLI binds the listener so it can report the address before serving, and
/// tests call this to exercise the same startup path.
pub async fn serve_inner(
    listener: TcpListener,
    sessions: SessionService,
    durable: Option<DurableManager>,
    owner_token: String,
    grants_database: impl AsRef<std::path::Path>,
    options: ServeOptions,
) -> Result<()> {
    let ServeOptions {
        manage_im,
        tls,
        lan_pairing,
        lan_listeners,
        local_endpoints,
        shutdown,
    } = options;
    let address = listener
        .local_addr()
        .context("read Vanora server listener address")?;
    anyhow::ensure!(
        !lan_pairing
            || address.ip().is_loopback()
            || crate::protocol::lan::is_direct_ip(address.ip()),
        "device pairing requires a private or loopback address"
    );
    anyhow::ensure!(!lan_pairing || tls.is_some(), "LAN pairing requires TLS");
    let mut additional_ips = Vec::new();
    for listener in &lan_listeners {
        let extra = listener.local_addr()?;
        anyhow::ensure!(
            lan_pairing
                && extra.port() == address.port()
                && crate::protocol::lan::is_lan_ip(extra.ip())
                && crate::protocol::lan::is_lan_ip(address.ip()),
            "additional LAN listeners require private addresses on the same port"
        );
        additional_ips.push(extra.ip());
    }
    if !address.ip().is_loopback() && tls.is_none() {
        bail!("Vanora server requires HTTPS/TLS for non-loopback listeners, got {address}");
    }
    validate_owner_token(&owner_token)?;
    let sessions_for_shutdown = sessions.clone();
    let grants_database = grants_database.as_ref();
    let supervisor = sessions.supervisor.clone();
    let database_path = grants_database.to_path_buf();
    // Pending writes can retain the previous Core's lock after its runtime exits.
    // Acquire the lock on the same queue so those writes finish before recovery.
    let core = crate::server::store_thread::run(move || supervisor.core_database(&database_path))
        .await
        .context("open Core state on the store thread")??;
    let grants = SessionGrantStore::open_in(core.clone())?;
    let host_tasks = crate::server::host_tasks::HostTasks::open(core)?;
    let (grant_revocations, _) = broadcast::channel(32);

    let scheduler_durable = durable.clone();
    let im = if manage_im && (address.ip().is_loopback() || lan_pairing) {
        let peer = match &tls {
            Some(cert) => crate::remote::RemotePeer::with_core_pairing_certificate(
                &format!("https://{address}"),
                &owner_token,
                &cert.1,
            ),
            None => crate::remote::RemotePeer::new(&format!("http://{address}"), &owner_token),
        }?;
        let im = Arc::new(crate::im::managed::ManagedIm::new(
            peer,
            sessions.plugins().clone(),
        ));
        // A bad account must not prevent the Core from serving existing sessions or Remote.
        if let Err(error) = im.reload().await {
            eprintln!("vanora im: cannot restore accounts: {error:#}");
        }
        Some(im)
    } else {
        None
    };
    let local_plugins = sessions.supervisor.local_plugins();
    let task_reports = relay_task_reports(&sessions);
    let state = ServerState {
        im: im.clone(),
        sessions,
        host_tasks,
        durable,
        owner_token: Arc::from(owner_token),
        lan_pairing: if lan_pairing {
            Some(Arc::new(crate::server::pairing::PairingDiscovery::new(
                address,
                additional_ips,
                grants_database,
                tls.as_ref().context("LAN pairing requires TLS")?.1.clone(),
                task_reports,
            )?))
        } else {
            None
        },
        grants: Arc::new(grants),
        provider_auth: Arc::new(tokio::sync::Semaphore::new(1)),
        grant_revocations,
        downloads: Arc::default(),
        local_plugins,
        ws_queues: Arc::new(ConnectionQueueMetrics::default()),
    };
    let shutdown_signal: ShutdownTrigger = match shutdown {
        Some(trigger) => trigger,
        None => process_shutdown_trigger()?,
    };
    let mut app = Router::new()
        .route("/v2/health", get(health))
        .route(
            "/v2/host-capacity",
            get(crate::server::host_capacity::capacity),
        )
        .route(
            "/v2/diagnostics/queues",
            get(crate::server::diagnostics::queue_diagnostics),
        )
        .route("/v2/models", get(list_models))
        .route("/v2/tools", get(crate::server::admin::get_tools))
        .route(
            "/v2/permissions",
            get(crate::server::admin::get_permissions)
                .post(crate::server::admin::add_permission)
                .delete(crate::server::admin::delete_permission),
        )
        .route(
            "/v2/mcp",
            get(crate::server::admin::get_mcp)
                .post(crate::server::admin::upsert_mcp)
                .patch(crate::server::admin::upsert_mcp),
        )
        .route("/v2/mcp/test", post(crate::server::admin::test_mcp))
        .route("/v2/mcp/{name}", delete(crate::server::admin::delete_mcp))
        .route(
            "/v2/mcp/{name}/toggle",
            post(crate::server::admin::toggle_mcp),
        )
        .route(
            "/v2/models/custom",
            get(crate::server::admin::get_custom_models)
                .post(crate::server::admin::save_custom_model)
                .put(crate::server::admin::save_custom_model),
        )
        .route(
            "/v2/models/custom/{id}",
            delete(crate::server::admin::delete_custom_model),
        )
        .route(
            "/v2/capabilities",
            get(crate::server::capabilities::capabilities),
        )
        .route(
            "/v2/local/identity",
            get(crate::server::capabilities::local_identity),
        )
        .route("/v2/commands", get(crate::server::commands::get_commands))
        .route(
            "/v2/sessions/{session_id}/commands/execute",
            post(crate::server::commands::execute_command),
        )
        .route(
            "/v2/sessions/{session_id}/local-plugin",
            put(crate::server::local_plugin::register)
                .delete(crate::server::local_plugin::unregister),
        )
        .route(
            "/v2/sessions/{session_id}/browser",
            post(crate::server::browser::control),
        )
        .route(
            "/v2/settings",
            get(crate::server::settings::get_settings)
                .patch(crate::server::settings::patch_settings),
        )
        .route(
            "/v2/subagents",
            get(crate::server::subagents::get_subagents),
        )
        .route("/v2/access", get(access_info))
        .route("/v2/activity", get(server_activity))
        .route(
            "/v2/provider-auth/ws",
            get(crate::server::provider_auth::websocket),
        )
        .route(
            "/v2/workspaces",
            get(crate::server::workspace::browse).post(crate::server::workspace::create),
        )
        .route(
            "/v2/workspaces/trust",
            get(crate::server::workspace::trust_status).put(crate::server::workspace::set_trust),
        )
        .route(
            "/v2/workspaces/sessions",
            get(crate::server::workspace::list_sessions)
                .post(crate::server::workspace::create_session_request),
        )
        .route(
            "/v2/sessions/{session_id}/workspace",
            get(crate::server::workspace::session_workspace),
        )
        .route(
            "/v2/projects",
            get(crate::server::projects::list_projects)
                .post(crate::server::projects::create_project),
        )
        .route(
            "/v2/projects/{project_id}",
            get(crate::server::projects::get_project)
                .patch(crate::server::projects::update_project)
                .delete(crate::server::projects::delete_project),
        )
        .route(
            "/v2/projects/{project_id}/trust",
            get(crate::server::projects::project_trust),
        )
        .route(
            "/v2/projects/{project_id}/sessions",
            post(crate::server::projects::create_project_session),
        )
        .route("/v2/sessions", get(list_sessions).post(create_session))
        .route(
            "/v2/sessions/search",
            get(crate::server::session_search::search_host),
        )
        .route(
            "/v2/sessions/events",
            get(crate::server::session_list::websocket),
        )
        .route(
            "/v2/sessions/import",
            post(import_session).layer(DefaultBodyLimit::max(MAX_SESSION_IMPORT_BYTES)),
        )
        .route("/v2/sessions/import-file", post(import_session_file))
        .route(
            "/v2/session-requests",
            post(session_requests::request_session),
        )
        .route(
            "/v2/sessions/{session_id}",
            patch(rename_saved_session).delete(delete_saved_session),
        )
        .route("/v2/sessions/{session_id}/model", put(change_saved_model))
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
            "/v2/sessions/{session_id}/path-completions",
            get(get_path_completions),
        )
        .route(
            "/v2/sessions/{session_id}/project-plugin-trust",
            get(get_project_plugin_trust).put(set_project_plugin_trust),
        )
        .route(
            "/v2/sessions/{session_id}/sandbox/status",
            get(get_sandbox_host_status),
        )
        .route(
            "/v2/sessions/{session_id}/history/search",
            post(crate::server::session_search::search),
        )
        .route(
            "/v2/sessions/{session_id}/history/search/{match_session_id}/{entry_id}",
            get(crate::server::session_search::read),
        )
        .route(
            "/v2/sessions/{session_id}/export.html",
            get(session_export::download_html),
        )
        .route(
            "/v2/sessions/{session_id}/export.jsonl",
            get(session_export::download_jsonl),
        )
        .route(
            "/v2/sessions/{session_id}/previews/{preview_id}",
            get(session_export::download_preview),
        )
        .route("/v2/sessions/{session_id}/fork", post(fork_session))
        .route(
            "/v2/sessions/{session_id}/grants",
            get(list_session_grants).post(create_session_grant),
        )
        .route("/v2/grants/{grant_id}", delete(revoke_session_grant))
        .route("/v2/sessions/{session_id}/ws", get(session_websocket))
        .route("/v2/connection", get(connection_websocket));
    if im.is_some() {
        app = crate::server::im_config::routes(app)
            .route("/v2/im", get(im_accounts).post(im_accounts))
            .route("/v2/im/test", post(im_test));
    }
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
    if lan_pairing {
        app = crate::server::pairing::routes(app);
    }
    let mut app = crate::server::plugins_http::routes(crate::server::host_tasks::routes(app));
    let _remote = if let Some(discovery) = &state.lan_pairing {
        app = crate::server::pairing::remote::routes(app, &state);
        Some(discovery.start(&state.grants))
    } else {
        None
    };
    let discovery = state.lan_pairing.clone();
    let app = app.with_state(state);
    let local_server = crate::server::ipc::local_server_for_serve(
        local_endpoints,
        grants_database,
        address.ip().is_loopback(),
        app.clone(),
    );
    let (durable_shutdown, durable_shutdown_rx) = tokio::sync::watch::channel(false);
    let server: Pin<Box<dyn Future<Output = Result<()>> + Send>> = match tls {
        Some(tls) => {
            // A Core started on loopback listens on the LAN while Remote is on,
            // including right away when it restarts with Remote already on.
            if let Some(discovery) = &discovery {
                discovery.install_listeners(crate::server::pairing::listeners::LanListeners::new(
                    app.clone(),
                    tls.0.clone(),
                ));
            }
            let handle = axum_server::Handle::new();
            let mut servers = Vec::new();
            for listener in std::iter::once(listener).chain(lan_listeners) {
                let local = listener.local_addr()?;
                let service = app.clone().layer(axum::Extension(local));
                let server = https::server(listener.into_std()?, tls.0.clone(), lan_pairing)
                    .context("create Vanora HTTPS listener")?
                    .handle(handle.clone())
                    .serve(service.into_make_service_with_connect_info::<std::net::SocketAddr>());
                servers.push(server);
            }
            Box::pin(async move {
                let mut local_server = local_server;
                let server = futures_util::future::try_join_all(servers);
                tokio::pin!(server);
                let result = tokio::select! {
                    result = &mut server => result,
                    _ = shutdown_signal => {
                        if let Some(local) = local_server.as_mut() {
                            local.request_shutdown();
                        }
                        handle.graceful_shutdown(Some(SERVER_SHUTDOWN_GRACE));
                        if let Some(discovery) = &discovery {
                            discovery.close_lan();
                        }
                        server.await
                    }
                };
                if let Some(local) = local_server {
                    local.shutdown().await;
                }
                result.context("serve Vanora HTTPS/WebSocket API")?;
                Ok(())
            })
        }
        None => Box::pin(async move {
            let mut local_server = local_server;
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let server = std::future::IntoFuture::into_future(
                axum::serve(listener, app).with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                }),
            );
            tokio::pin!(server);
            let result = tokio::select! {
                result = &mut server => {
                    result.context("serve Vanora HTTP/WebSocket API")
                }
                _ = shutdown_signal => {
                    if let Some(local) = local_server.as_mut() {
                        local.request_shutdown();
                    }
                    let _ = shutdown_tx.send(());
                    match tokio::time::timeout(SERVER_SHUTDOWN_GRACE, &mut server).await {
                        Ok(result) => result.context("serve Vanora HTTP/WebSocket API"),
                        Err(_) => bail!("Vanora HTTP/WebSocket server did not stop within {SERVER_SHUTDOWN_GRACE:?}"),
                    }
                }
            };
            if let Some(local) = local_server {
                local.shutdown().await;
            }
            result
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
    if let Some(im) = im {
        im.stop().await;
    }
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

/// The local owner asks the daemon to deliver one message through accounts
/// bound to a plugin service. The daemon owns those adapter connections.
async fn im_test(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<serde_json::Value>,
) -> Result<impl IntoResponse, StatusCode> {
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    crate::server::access::authorize(&headers, &state.owner_token)?;
    let im = state.im.ok_or(StatusCode::NOT_FOUND)?;
    let service = request
        .get("service")
        .and_then(serde_json::Value::as_str)
        .filter(|service| !service.trim().is_empty())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let text = request
        .get("text")
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let response = im
        .test_message(service, text)
        .await
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(response)))
}

/// The local owner requests a reload of the daemon's own configuration. No
/// credentials, executable names, or configuration paths cross this API.
async fn im_accounts(
    State(state): State<ServerState>,
    headers: HeaderMap,
    method: axum::http::Method,
) -> Result<impl IntoResponse, StatusCode> {
    if headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    crate::server::access::authorize(&headers, &state.owner_token)?;
    let im = state.im.ok_or(StatusCode::NOT_FOUND)?;
    if method == axum::http::Method::POST {
        im.reload().await.map_err(|error| {
            eprintln!("vanora im: cannot reload accounts: {error:#}");
            StatusCode::UNPROCESSABLE_ENTITY
        })?;
    }
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(im.status().await),
    ))
}

/// Completes on this process's stop signals, `vanora daemon stop` included.
///
/// The signals are registered by this call, not when the trigger is first
/// polled, so one that arrives in between is kept. A Core that publishes its
/// endpoint calls this first: from then on somebody can ask it to stop, while
/// it may still take a moment until [`serve_inner`] runs.
pub fn process_shutdown_trigger() -> Result<ShutdownTrigger> {
    Ok(Box::pin(shutdown_signal()?))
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

/// Ctrl+C or Ctrl+Break in the server's console, the console closing, or a
/// stop request from `vanora daemon stop`, which has no console in common
/// with a daemon.
#[cfg(windows)]
fn shutdown_signal() -> Result<impl Future<Output = ()> + Send + 'static> {
    let mut ctrl_break = tokio::signal::windows::ctrl_break()
        .context("register Vanora server Ctrl+Break handler")?;
    let mut ctrl_close =
        tokio::signal::windows::ctrl_close().context("register Vanora server close handler")?;
    let stop = crate::runtime::daemon::stop_requested()
        .context("listen for Vanora daemon stop requests")?;
    Ok(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = ctrl_break.recv() => {},
            _ = ctrl_close.recv() => {},
            () = stop => {},
        }
    })
}

#[cfg(not(any(unix, windows)))]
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

async fn server_activity(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let principal = authenticate(&headers, &state)?;
    if !matches!(principal, AuthenticatedPrincipal::Owner) {
        return Err(StatusCode::FORBIDDEN);
    }
    let busy_sessions = state.sessions.busy_session_count();
    let active_host_tasks = state.host_tasks.active_count().await?;
    let active_durable_tasks = match &state.durable {
        Some(durable) => durable.active_task_count().await?,
        None => 0,
    };
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "busySessions": busy_sessions,
        "activeHostTasks": active_host_tasks,
        "activeDurableTasks": active_durable_tasks,
    })))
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
                permission: SessionGrantPermission::View | SessionGrantPermission::Message,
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
    if query.archived && matches!(principal, AuthenticatedPrincipal::Grant { .. }) {
        return Err(StatusCode::FORBIDDEN);
    }
    // Read before listing: a change made during the listing then leaves the
    // device with an older revision, and its next event makes it list again.
    let list_revision = state.sessions.store.list_revision().to_string();
    let sessions = state.sessions.clone();
    let grants = Arc::clone(&state.grants);
    // A listing reads every session file and the runtime database, so it runs
    // on a blocking thread instead of an async worker.
    let (mut session_summaries, principal) = tokio::task::spawn_blocking(
        move || -> Result<(Vec<SessionListItem>, AuthenticatedPrincipal), StatusCode> {
            let summaries = match &principal {
                AuthenticatedPrincipal::Owner | AuthenticatedPrincipal::Paired(_) => sessions
                    .session_summaries_for(query.archived)
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR),
                AuthenticatedPrincipal::Grant { bearer_token, .. } => {
                    let session_ids = grants
                        .list_session_ids_for_token(bearer_token)
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    sessions
                        .granted_session_summaries(session_ids)
                        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
                }
            }?;
            Ok((summaries, principal))
        },
    )
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    state
        .host_tasks
        .filter_session_list(&principal, &mut session_summaries)
        .await?;
    let sessions = session_summaries
        .iter()
        .map(|summary| summary.session_id.clone())
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessions": sessions,
        "sessionSummaries": session_summaries,
        "listRevision": list_revision,
    })))
}

pub(crate) async fn create_session(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize_host_session(&headers, &state)?;
    let session = state
        .sessions
        .create_session_at(SessionId::new(), None)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(created_session_response(session.session_id()))
}

pub(crate) fn created_session_response(session_id: SessionId) -> Json<serde_json::Value> {
    Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "sessionId": session_id.to_string(),
    }))
}

async fn import_session(
    State(state): State<ServerState>,
    request: Request,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate_host(request.headers(), &state)?;
    let restrict_desktop = matches!(principal, AuthenticatedPrincipal::Paired(_));
    let jsonl = Bytes::from_request(request, &state)
        .await
        .map_err(|error| error.status())?;
    import_session_jsonl(&state, jsonl, restrict_desktop).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ImportSessionFileRequest {
    path: String,
}

/// Import an exported session file the owner names on the Core's machine, as
/// a terminal there imported files itself. The Core reads the file, so the
/// upload limit does not apply to it.
async fn import_session_file(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<ImportSessionFileRequest>,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate_host(&headers, &state)?;
    if !matches!(principal, AuthenticatedPrincipal::Owner) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let path = std::path::PathBuf::from(request.path);
    if !path.is_absolute() {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let read = tokio::task::spawn_blocking(move || {
        std::fs::read(&path).with_context(|| format!("read session export {}", path.display()))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match read {
        Ok(jsonl) => import_session_jsonl(&state, Bytes::from(jsonl), false).await,
        Err(error) => Ok(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "session_import_invalid",
            &format!("{error:#}"),
            false,
        )),
    }
}

async fn import_session_jsonl(
    state: &ServerState,
    jsonl: Bytes,
    restrict_desktop: bool,
) -> Result<Response, SessionHttpError> {
    let response = match state
        .sessions
        .import_session(jsonl, Arc::clone(&state.grants), restrict_desktop)
        .await
    {
        Ok(id) => (StatusCode::CREATED, created_session_response(id)).into_response(),
        Err(SessionImportError::Invalid(error)) => session_http_error_response(
            StatusCode::BAD_REQUEST,
            "session_import_invalid",
            &error.to_string(),
            false,
        ),
        Err(SessionImportError::AlreadyExists(id)) => session_http_error_response(
            StatusCode::CONFLICT,
            "session_already_exists",
            &format!("session {id} already exists on this Core"),
            false,
        ),
        Err(SessionImportError::Archived(id)) => {
            session_access_error_response(SessionAccessError::Archived(id))
        }
        Err(SessionImportError::Retired(id)) => session_http_error_response(
            StatusCode::CONFLICT,
            "session_retired",
            &format!("session {id} is retired on this Core"),
            false,
        ),
        Err(SessionImportError::Failed(error)) => {
            eprintln!("vanora: session import failed: {error:#}");
            return Err(StatusCode::INTERNAL_SERVER_ERROR.into());
        }
    };
    Ok(response)
}

#[derive(Deserialize)]
struct RenameSavedSessionRequest {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SavedModelRequest {
    provider: String,
    model_id: String,
    expected_leaf: Option<EntryId>,
}

async fn change_saved_model(
    State(state): State<ServerState>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<SavedModelRequest>,
) -> Result<StatusCode, SessionHttpError> {
    let principal = authenticate_host(&headers, &state)?;
    let id = authorize_http_session_id(&principal, &raw_id)?;
    if authorized_task_session(&state, &principal, id)
        .await?
        .is_some()
    {
        return Err(StatusCode::FORBIDDEN.into());
    }
    if request.provider.trim().is_empty() || request.model_id.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    state
        .sessions
        .change_saved_model(
            id,
            request.expected_leaf,
            request.provider,
            request.model_id,
            Arc::clone(&state.grants),
            &principal,
        )
        .await
        .map_err(|error| match error {
            ChangeSavedModelError::ModelUnavailable => StatusCode::UNPROCESSABLE_ENTITY.into(),
            ChangeSavedModelError::Recheck(error) => recheck_status(error).into(),
            ChangeSavedModelError::Session(error) => saved_session_access_error(error),
            ChangeSavedModelError::BranchChanged => StatusCode::CONFLICT.into(),
            ChangeSavedModelError::Interrupted => StatusCode::INTERNAL_SERVER_ERROR.into(),
        })?;
    Ok(StatusCode::NO_CONTENT)
}

async fn rename_saved_session(
    State(state): State<ServerState>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<RenameSavedSessionRequest>,
) -> Result<StatusCode, SessionHttpError> {
    let principal = authenticate_host(&headers, &state)?;
    let id = parse_session_id(&raw_id).map_err(|_| SessionHttpError::InvalidSessionId)?;
    authorized_task_session(&state, &principal, id).await?;
    let name = request.name.trim();
    if name.is_empty() || name.contains(['\r', '\n']) {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    state
        .sessions
        .rename_saved_session(id, name.to_owned())
        .await
        .map_err(SessionHttpError::Access)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_saved_session(
    State(state): State<ServerState>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, SessionHttpError> {
    let principal = authenticate_host(&headers, &state)?;
    let id = parse_session_id(&raw_id).map_err(|_| SessionHttpError::InvalidSessionId)?;
    authorized_task_session(&state, &principal, id).await?;
    state
        .sessions
        .delete_saved_session(id)
        .await
        .map_err(SessionHttpError::Access)?;
    Ok(StatusCode::NO_CONTENT)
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
    let principal = authenticate_host(headers, state)?;
    let session_id =
        parse_session_id(raw_session_id).map_err(|_| SessionHttpError::InvalidSessionId)?;
    authorized_task_session(state, &principal, session_id).await?;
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
    let principal = authenticate_host(&headers, &state)?;
    let source_id = SessionId::from_str(&raw_session_id).map_err(|_| StatusCode::NOT_FOUND)?;
    if authorized_task_session(&state, &principal, source_id)
        .await?
        .is_some()
    {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let entry_id = request
        .entry_id
        .as_deref()
        .map(EntryId::from_str)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let (session, selected_text, selected_images) = state
        .sessions
        .fork_session_restricted(
            source_id,
            entry_id,
            request.position,
            &state.grants,
            matches!(principal, AuthenticatedPrincipal::Paired(_)),
        )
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

#[derive(Debug)]
pub(crate) enum SessionHttpError {
    InvalidSessionId,
    EntryNotFound,
    ProjectPluginTrustChanged,
    NoVerifiedPluginSignatures,
    RequestIdConflict,
    /// A conversation could not be opened. The reason is missing if the client
    /// may not see it.
    OpenFailed(Option<String>),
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
            Self::ProjectPluginTrustChanged => session_http_error_response(
                StatusCode::CONFLICT,
                "project_plugin_trust_changed",
                &crate::runtime::plugins::ProjectPluginTrustChanged.to_string(),
                false,
            ),
            Self::NoVerifiedPluginSignatures => session_http_error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "no_verified_plugin_signatures",
                &crate::runtime::plugins::NoVerifiedPluginSignatures.to_string(),
                false,
            ),
            Self::RequestIdConflict => session_http_error_response(
                StatusCode::CONFLICT,
                "request_id_conflict",
                "requestId was already used for a different workspace session operation",
                false,
            ),
            Self::OpenFailed(reason) => session_http_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "session_open_failed",
                reason.as_deref().unwrap_or(
                    "The conversation could not be opened. The log of this Core says why",
                ),
                false,
            ),
            Self::Status(status) => status.into_response(),
            Self::Access(error) => session_access_error_response(error),
        }
    }
}

async fn get_project_plugin_trust(
    State(state): State<ServerState>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    let trust: ProjectPluginTrust = project_plugin_trust_operation(
        &state,
        &headers,
        &raw_id,
        crate::runtime::plugins::project_plugin_trust,
    )
    .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(trust)).into_response())
}

async fn set_project_plugin_trust(
    State(state): State<ServerState>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    Json(update): Json<ProjectPluginTrustUpdate>,
) -> Result<Json<usize>, SessionHttpError> {
    let count =
        project_plugin_trust_operation(&state, &headers, &raw_id, move |workspace, settings| {
            if workspace.to_string_lossy() != update.workspace {
                return Err(crate::runtime::plugins::ProjectPluginTrustChanged.into());
            }
            crate::runtime::plugins::update_project_plugin_trust(
                workspace,
                settings,
                &update.reviewed,
                update.trusted,
            )
        })
        .await?;
    Ok(Json(count))
}

async fn project_plugin_trust_operation<T: Send + 'static>(
    state: &ServerState,
    headers: &HeaderMap,
    raw_id: &str,
    operation: impl FnOnce(&std::path::Path, &std::path::Path) -> Result<T> + Send + 'static,
) -> Result<T, SessionHttpError> {
    let principal = authenticate_host(headers, state)?;
    let id = parse_session_id(raw_id).map_err(|_| SessionHttpError::InvalidSessionId)?;
    if authorized_task_session(state, &principal, id)
        .await?
        .is_some()
    {
        return Err(StatusCode::FORBIDDEN.into());
    }
    state
        .sessions
        .attach_session(id)
        .await
        .map_err(SessionHttpError::Access)?;
    let attached = state.sessions.supervisor.attach_gate(id).lock_owned().await;
    ensure_active_saved_session(&state.sessions, id)?;
    let session = state
        .sessions
        .supervisor
        .get(id)
        .ok_or(SessionHttpError::Access(SessionAccessError::NotFound(id)))?;
    let workspace = session.session_reader.working_directory().to_path_buf();
    let settings = state.sessions.plugin_trust_settings_path();
    let result = tokio::task::spawn_blocking(move || {
        let _attached = attached;
        operation(&workspace, &settings)
    })
    .await
    .context("join project plugin trust operation")
    .flatten();
    result.map_err(|error| {
        if error.is::<crate::runtime::plugins::ProjectPluginTrustChanged>() {
            SessionHttpError::ProjectPluginTrustChanged
        } else if error.is::<crate::runtime::plugins::NoVerifiedPluginSignatures>() {
            SessionHttpError::NoVerifiedPluginSignatures
        } else {
            eprintln!("vanora: project plugin trust: {error:#}");
            StatusCode::INTERNAL_SERVER_ERROR.into()
        }
    })
}

#[derive(Deserialize)]
struct PathCompletionQuery {
    #[serde(default)]
    prefix: String,
}

async fn get_path_completions(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    Query(query): Query<PathCompletionQuery>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate(&headers, &state)?;
    if matches!(&principal, AuthenticatedPrincipal::Grant { grant, .. }
        if matches!(grant.permission, SessionGrantPermission::View | SessionGrantPermission::Message))
    {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let session = attach_http_session(&state, &principal, &raw_session_id).await?;
    let items = session
        .session_reader
        .complete_workspace_paths(&query.prefix)
        .await;
    recheck_session_grant(&principal, session.session_id(), &state.grants)?;
    ensure_active_saved_session(&state.sessions, session.session_id())?;
    let items = items.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(items)).into_response())
}

async fn get_sandbox_host_status(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    let principal = crate::server::access::authenticate_host(&headers, &state)?;
    let session = attach_http_session(&state, &principal, &raw_session_id).await?;
    let report = session.session_reader.sandbox_host_status().await;
    recheck_session_grant(&principal, session.session_id(), &state.grants)?;
    ensure_active_saved_session(&state.sessions, session.session_id())?;
    let report = report.map_err(|error| {
        eprintln!("vanora: read sandbox host status: {error:#}");
        StatusCode::SERVICE_UNAVAILABLE
    })?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(report)).into_response())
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
    let session = match attach_http_session(&state, &principal, &raw_session_id).await {
        Ok(session) => session,
        Err(SessionHttpError::Access(SessionAccessError::Failed(error))) => {
            if let Some(limit) = recent_limit
                && let Some(model) = error.downcast_ref::<crate::runtime::UnavailableModel>()
                && !matches!(principal, AuthenticatedPrincipal::Grant { .. })
            {
                let id = authorize_http_session_id(&principal, &raw_session_id)?;
                if authorized_task_session(&state, &principal, id)
                    .await?
                    .is_none()
                {
                    return session_history::model_recovery(&state, &principal, id, limit, model)
                        .await;
                }
            }
            return Err(SessionHttpError::Access(SessionAccessError::Failed(error)));
        }
        Err(error) => return Err(error),
    };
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
    let session =
        if let Some(task) = authorized_task_session(state, principal, session_id).await? {
            let identity = state
                .host_tasks
                .directory_identity(&task)
                .await
                .map_err(|error| SessionHttpError::Access(SessionAccessError::Failed(error)))?;
            state
                .sessions
                .attach_task_session(session_id, &task, identity)
                .await
        } else if matches!(principal, AuthenticatedPrincipal::Grant { .. }) {
            state.sessions.attach_session(session_id).await
        } else {
            state
                .sessions
                .attach_host_session(session_id, Arc::clone(&state.grants))
                .await
        }
        .map_err(SessionHttpError::Access)?;
    recheck_session_grant(principal, session_id, &state.grants)?;
    session.redactor.register_secret(&state.owner_token);
    if let AuthenticatedPrincipal::Grant { bearer_token, .. } = principal {
        session.redactor.register_secret(bearer_token);
    }
    if state
        .grants
        .desktop_access_restricted(session_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        session.computer_use.disable_for_shared_session();
    }
    let has_collaborators = state
        .grants
        .has_active_collaborator_grants(session_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    session
        .multi_user
        .set_has_collaborator_grants(has_collaborators);
    if has_collaborators {
        session.participants.refresh();
    }
    Ok(session)
}

pub(crate) async fn authorized_task_session(
    state: &ServerState,
    principal: &AuthenticatedPrincipal,
    session_id: SessionId,
) -> Result<Option<HostTaskRecord>, StatusCode> {
    let task = state.host_tasks.for_session(session_id).await?;
    if let Some(task) = &task
        && (matches!(principal, AuthenticatedPrincipal::Grant { .. })
            || crate::server::host_tasks::submitter(principal)
                .is_some_and(|owner| owner != task.submitted_by))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(task)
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
    read: impl FnOnce(Arc<SessionSnapshot>) -> Result<T, SessionHttpError> + Send + 'static,
) -> Result<T, SessionHttpError> {
    authorized_task_session(state, principal, session_id).await?;
    let sessions = state.sessions.clone();
    let result = tokio::task::spawn_blocking(move || {
        ensure_active_saved_session(&sessions, session_id)?;
        let snapshot = sessions
            .store
            .load_shared(session_id)
            .map_err(SessionAccessError::from)
            .map_err(saved_session_access_error)?;
        read(snapshot)
    })
    .await;
    // Reading saved history can outlast a grant or overlap archival.
    recheck_session_grant(principal, session_id, &state.grants)?;
    authorized_task_session(state, principal, session_id).await?;
    ensure_active_saved_session(&state.sessions, session_id)?;
    result.map_err(|error| saved_session_access_error(SessionAccessError::Failed(error.into())))?
}

/// Read a session snapshot for export or preview, falling back to an active
/// unsaved worker's in-memory snapshot when its JSONL file has not been
/// written to disk yet.
pub(crate) async fn read_exportable_http_session<T: Send + 'static>(
    state: &ServerState,
    principal: &AuthenticatedPrincipal,
    session_id: SessionId,
    read: impl FnOnce(Arc<SessionSnapshot>, bool) -> Result<T, SessionHttpError> + Send + 'static,
) -> Result<T, SessionHttpError> {
    authorized_task_session(state, principal, session_id).await?;
    let sessions = state.sessions.clone();
    let result = tokio::task::spawn_blocking(move || {
        ensure_active_saved_session(&sessions, session_id)?;
        let (snapshot, on_disk) = match sessions.store.load_shared(session_id) {
            Ok(snapshot) => (snapshot, true),
            Err(crate::runtime::SessionError::SessionNotFound(_)) => {
                match sessions
                    .supervisor
                    .get(session_id)
                    .filter(|session| session.session_reader.session_file().is_none())
                {
                    Some(session) => {
                        let mut snapshot = session
                            .session_reader
                            .share_snapshot()
                            .map_err(SessionAccessError::Failed)
                            .map_err(saved_session_access_error)?;
                        if snapshot.id != session_id {
                            Arc::make_mut(&mut snapshot).id = session_id;
                        }
                        (snapshot, false)
                    }
                    None => {
                        return Err(saved_session_access_error(SessionAccessError::NotFound(
                            session_id,
                        )));
                    }
                }
            }
            Err(error) => {
                return Err(saved_session_access_error(SessionAccessError::from(error)));
            }
        };
        read(snapshot, on_disk)
    })
    .await;
    recheck_session_grant(principal, session_id, &state.grants)?;
    authorized_task_session(state, principal, session_id).await?;
    ensure_active_saved_session(&state.sessions, session_id)?;
    let value = result
        .map_err(|error| saved_session_access_error(SessionAccessError::Failed(error.into())))??;
    ensure_session_exists(&state.sessions, session_id).map_err(|status| {
        if status == StatusCode::NOT_FOUND {
            saved_session_access_error(SessionAccessError::NotFound(session_id))
        } else {
            status.into()
        }
    })?;
    Ok(value)
}

/// Run a saved-session read using the store's compact byte-offset index rather
/// than materializing a full [`SessionSnapshot`] JSON DOM.
pub(crate) async fn read_saved_http_session_indexed<T: Send + 'static>(
    state: &ServerState,
    principal: &AuthenticatedPrincipal,
    session_id: SessionId,
    read: impl FnOnce(&SessionStore) -> Result<T, SessionHttpError> + Send + 'static,
) -> Result<T, SessionHttpError> {
    authorized_task_session(state, principal, session_id).await?;
    let sessions = state.sessions.clone();
    let result = tokio::task::spawn_blocking(move || {
        ensure_active_saved_session(&sessions, session_id)?;
        read(&sessions.store)
    })
    .await;
    recheck_session_grant(principal, session_id, &state.grants)?;
    authorized_task_session(state, principal, session_id).await?;
    ensure_active_saved_session(&state.sessions, session_id)?;
    result.map_err(|error| saved_session_access_error(SessionAccessError::Failed(error.into())))?
}

pub(crate) fn ensure_active_saved_session(
    sessions: &SessionService,
    session_id: SessionId,
) -> Result<(), SessionHttpError> {
    sessions
        .ensure_not_archived(session_id)
        .map_err(saved_session_access_error)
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

pub(crate) fn recheck_session_grant(
    principal: &AuthenticatedPrincipal,
    session_id: SessionId,
    grants: &SessionGrantStore,
) -> Result<(), StatusCode> {
    recheck_session_access(principal, session_id, grants).map_err(recheck_status)
}

fn recheck_status(error: RecheckError) -> StatusCode {
    match error {
        RecheckError::Revoked => StatusCode::UNAUTHORIZED,
        RecheckError::Unreadable => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(crate) fn ensure_session_exists(
    sessions: &SessionService,
    session_id: SessionId,
) -> Result<(), StatusCode> {
    if sessions
        .supervisor
        .get(session_id)
        .is_some_and(|session| session.session_reader.session_file().is_none())
    {
        return Ok(());
    }
    let session_ids = sessions
        .session_ids()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if session_ids.contains(&session_id) {
        Ok(())
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;
    use crate::runtime::{SessionStore, ThinkingSelection};

    #[tokio::test]
    async fn server_activity_requires_owner_and_reports_zero_when_idle() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let sessions = crate::server::SessionManager::new(
            SessionStore::project(workspace),
            crate::server::sessions::test_config::test_config(
                workspace,
                "gpt-4o-mini",
                ThinkingSelection::Unspecified,
            ),
        );
        let state = lan_state_for_test(sessions, &workspace.join("grants.sqlite")).unwrap();

        let unauth = server_activity(State(state.clone()), HeaderMap::new()).await;
        assert_eq!(unauth.unwrap_err(), StatusCode::UNAUTHORIZED);

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", state.owner_token).parse().unwrap(),
        );
        let Json(value) = server_activity(State(state), headers).await.unwrap();
        assert_eq!(value["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(value["busySessions"], 0);
        assert_eq!(value["activeHostTasks"], 0);
        assert_eq!(value["activeDurableTasks"], 0);
    }
}
