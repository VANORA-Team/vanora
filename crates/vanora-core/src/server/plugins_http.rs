//! Authenticated owner plugin management routes and inbound plugin webhook router.

#![allow(clippy::result_large_err)]

use std::{env, path::PathBuf};

use crate::protocol::PROTOCOL_VERSION;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::runtime::permissions::is_same_file;
use crate::runtime::plugins::{
    PluginError, PluginErrorCode, PluginPackageError, PluginScope, PluginUnitSummary,
    WebhookRequest, install_plugin_package, installed_plugin_summary, remove_plugin_package,
    set_all_project_plugin_trust, set_plugin_package_enabled, set_project_plugin_trust,
    update_plugin_packages,
};

use crate::server::{
    access::{authorize, bearer, constant_time_equal},
    http::{SESSION_ERROR_CODE_HEADER, ServerState, session_http_error_response},
};

/// Maximum request body size (`1 MiB`) accepted by `/v2/plugins/{id}/webhook`.
pub(crate) const MAX_WEBHOOK_BODY_BYTES: usize = 1024 * 1024;

const WEBHOOK_SECRET_HEADER: &str = "x-vanora-plugin-secret";

pub(crate) fn routes(router: Router<ServerState>) -> Router<ServerState> {
    router
        .route("/v2/plugins", get(list_plugins))
        .route("/v2/plugins/reload", post(reload_plugins))
        .route("/v2/plugins/install", post(install_plugin_route))
        .route("/v2/plugins/add", post(install_plugin_route))
        .route("/v2/plugins/update", post(update_plugins_route))
        .route("/v2/plugins/trust", post(trust_all_project_plugins_route))
        .route("/v2/plugins/{plugin_id}/remove", post(remove_plugin_route))
        .route(
            "/v2/plugins/{plugin_id}/trust",
            post(trust_project_plugin_route),
        )
        .route("/v2/plugins/{plugin_id}/enable", post(enable_plugin))
        .route("/v2/plugins/{plugin_id}/disable", post(disable_plugin))
        .route(
            "/v2/plugins/{plugin_id}/webhook",
            any(webhook_root).layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES)),
        )
        .route(
            "/v2/plugins/{plugin_id}/webhook/{*path}",
            any(webhook_subpath).layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY_BYTES)),
        )
}

async fn list_plugins(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let summaries = state.sessions.plugins().unit_summaries();
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "plugins": summaries,
    })))
}

async fn reload_plugins(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    authorize(&headers, &state.owner_token)?;
    let (summaries, error_messages) = plugin_snapshot_after_reload(&state).await;
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "plugins": summaries,
        "errors": error_messages,
    })))
}

async fn plugin_snapshot_after_reload(
    state: &ServerState,
) -> (Vec<crate::runtime::plugins::PluginUnitSummary>, Vec<String>) {
    let errors = state.sessions.reload_plugins().await;
    let summaries = state.sessions.plugins().unit_summaries();
    let error_messages: Vec<String> = errors.into_iter().map(|err| err.to_string()).collect();
    (summaries, error_messages)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallPluginRequest {
    source: String,
    #[serde(default)]
    scope: PluginScope,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    approve_permissions: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginScopeRequest {
    #[serde(default)]
    scope: PluginScope,
    #[serde(default)]
    workspace: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdatePluginsRequest {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    scope: PluginScope,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    approve_permissions: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrustProjectPluginRequest {
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    trusted: Option<bool>,
}

async fn install_plugin_route(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = authorize_owner(&headers, &state) {
        return response;
    }
    let request: InstallPluginRequest = match parse_required_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let workspace = match resolve_requested_workspace(&state, request.workspace.as_deref()) {
        Ok(workspace) => workspace,
        Err(error) => return plugin_package_error_response(error),
    };
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let installed = match install_plugin_package(
        &request.source,
        request.scope,
        &workspace,
        &user_config_dir,
        request.approve_permissions,
    )
    .await
    {
        Ok(installed) => installed,
        Err(error) => return plugin_package_error_response(error),
    };

    let (plugins, errors) = plugin_snapshot_after_reload(&state).await;
    let plugin_value = serde_json::to_value(&installed).unwrap_or_else(|_| json!({}));
    let mut body = plugin_value.clone();
    if let Some(object) = body.as_object_mut() {
        object.insert("protocolVersion".to_owned(), json!(PROTOCOL_VERSION));
        object.insert("plugin".to_owned(), plugin_value);
        object.insert("plugins".to_owned(), json!(plugins));
        object.insert("errors".to_owned(), json!(errors));
    }
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

async fn update_plugins_route(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = authorize_owner(&headers, &state) {
        return response;
    }
    let request: UpdatePluginsRequest = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let workspace = match resolve_requested_workspace(&state, request.workspace.as_deref()) {
        Ok(workspace) => workspace,
        Err(error) => return plugin_package_error_response(error),
    };
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let updated = match update_plugin_packages(
        request.id.as_deref(),
        request.scope,
        &workspace,
        &user_config_dir,
        request.approve_permissions,
    )
    .await
    {
        Ok(updated) => updated,
        Err(error) => return plugin_package_error_response(error),
    };

    let updated_values: Vec<serde_json::Value> = updated
        .iter()
        .map(|plugin| serde_json::to_value(plugin).unwrap_or_else(|_| json!({})))
        .collect();
    let (plugins, errors) = plugin_snapshot_after_reload(&state).await;
    let body = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "updated": updated_values,
        "plugins": plugins,
        "errors": errors,
    });
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

async fn remove_plugin_route(
    State(state): State<ServerState>,
    Path(plugin_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = authorize_owner(&headers, &state) {
        return response;
    }
    let request: PluginScopeRequest = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let workspace = match resolve_requested_workspace(&state, request.workspace.as_deref()) {
        Ok(workspace) => workspace,
        Err(error) => return plugin_package_error_response(error),
    };
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let removed = match remove_plugin_package(
        &plugin_id,
        request.scope,
        &workspace,
        &user_config_dir,
    )
    .await
    {
        Ok(removed) => removed,
        Err(error) => return plugin_package_error_response(error),
    };

    let (plugins, errors) = plugin_snapshot_after_reload(&state).await;
    let mut body = serde_json::to_value(&removed).unwrap_or_else(|_| json!({}));
    if let Some(object) = body.as_object_mut() {
        object.insert("protocolVersion".to_owned(), json!(PROTOCOL_VERSION));
        object.insert("plugins".to_owned(), json!(plugins));
        object.insert("errors".to_owned(), json!(errors));
    }
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

async fn trust_project_plugin_route(
    State(state): State<ServerState>,
    Path(plugin_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = authorize_owner(&headers, &state) {
        return response;
    }
    let request: TrustProjectPluginRequest = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let workspace = match resolve_requested_workspace(&state, request.workspace.as_deref()) {
        Ok(workspace) => workspace,
        Err(error) => return plugin_package_error_response(error),
    };
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let trusted = match set_project_plugin_trust(
        &plugin_id,
        &workspace,
        &user_config_dir,
        request.trusted.unwrap_or(true),
    )
    .await
    {
        Ok(trusted) => trusted,
        Err(error) => return plugin_package_error_response(error),
    };

    let (plugins, errors) = plugin_snapshot_after_reload(&state).await;
    let mut body = serde_json::to_value(&trusted).unwrap_or_else(|_| json!({}));
    if let Some(object) = body.as_object_mut() {
        object.insert("protocolVersion".to_owned(), json!(PROTOCOL_VERSION));
        object.insert("plugins".to_owned(), json!(plugins));
        object.insert("errors".to_owned(), json!(errors));
    }
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

async fn trust_all_project_plugins_route(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = authorize_owner(&headers, &state) {
        return response;
    }
    let request: TrustProjectPluginRequest = match parse_optional_json(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let workspace = match resolve_requested_workspace(&state, request.workspace.as_deref()) {
        Ok(workspace) => workspace,
        Err(error) => return plugin_package_error_response(error),
    };
    let trusted = request.trusted.unwrap_or(true);
    let user_config_dir = state.sessions.user_config_dir().to_path_buf();
    let updated = match set_all_project_plugin_trust(&workspace, &user_config_dir, trusted).await {
        Ok(updated) => updated,
        Err(error) => return plugin_package_error_response(error),
    };

    let updated_values: Vec<serde_json::Value> = updated
        .iter()
        .map(|plugin| serde_json::to_value(plugin).unwrap_or_else(|_| json!({})))
        .collect();
    let (plugins, errors) = plugin_snapshot_after_reload(&state).await;
    let body = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "trusted": trusted,
        "updated": updated_values,
        "plugins": plugins,
        "errors": errors,
    });
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

fn authorize_owner(headers: &HeaderMap, state: &ServerState) -> Result<(), Response> {
    authorize(headers, &state.owner_token).map_err(|status| {
        session_http_error_response(
            status,
            "unauthorized",
            "A valid owner bearer token is required",
            false,
        )
    })
}

fn resolve_requested_workspace(
    state: &ServerState,
    requested: Option<&str>,
) -> Result<PathBuf, PluginPackageError> {
    match requested {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(PluginPackageError::InvalidWorkspace(
                    "workspace must not be empty".to_owned(),
                ));
            }
            let path = std::path::Path::new(trimmed);
            if !path.is_absolute() {
                return Err(PluginPackageError::InvalidWorkspace(
                    "workspace must be an absolute path".to_owned(),
                ));
            }
            crate::runtime::workspace_trust::resolve_workspace(path)
                .map_err(|error| PluginPackageError::InvalidWorkspace(format!("{error:#}")))
        }
        None => Ok(state.sessions.default_workspace().to_path_buf()),
    }
}

fn parse_required_json<T: DeserializeOwned>(body: &Bytes) -> Result<T, Response> {
    if body.is_empty() || body.iter().all(u8::is_ascii_whitespace) {
        return Err(plugin_request_error("A JSON request body is required"));
    }
    serde_json::from_slice(body)
        .map_err(|error| plugin_request_error(format!("Invalid JSON request body: {error}")))
}

fn parse_optional_json<T: DeserializeOwned + Default>(body: &Bytes) -> Result<T, Response> {
    if body.is_empty() || body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(body)
        .map_err(|error| plugin_request_error(format!("Invalid JSON request body: {error}")))
}

fn plugin_request_error(message: impl Into<String>) -> Response {
    plugin_http_error_response(
        StatusCode::BAD_REQUEST,
        "plugin_request_invalid",
        message,
        None,
    )
}

fn plugin_package_error_response(error: PluginPackageError) -> Response {
    let (status, code) = match &error {
        PluginPackageError::InvalidRequest(_) => {
            (StatusCode::BAD_REQUEST, "plugin_request_invalid")
        }
        PluginPackageError::InvalidPluginId(_) => (StatusCode::BAD_REQUEST, "plugin_id_invalid"),
        PluginPackageError::InvalidWorkspace(_) => {
            (StatusCode::BAD_REQUEST, "plugin_workspace_invalid")
        }
        PluginPackageError::InvalidManifest(_) => {
            (StatusCode::BAD_REQUEST, "plugin_manifest_invalid")
        }
        PluginPackageError::InvalidPackage(_) => {
            (StatusCode::BAD_REQUEST, "plugin_package_invalid")
        }
        PluginPackageError::UnsupportedSource(_) => {
            (StatusCode::BAD_REQUEST, "plugin_source_unsupported")
        }
        PluginPackageError::SourceNotFound(_) => (StatusCode::NOT_FOUND, "plugin_source_not_found"),
        PluginPackageError::PluginNotFound(_) => (StatusCode::NOT_FOUND, "plugin_not_found"),
        PluginPackageError::PermissionApprovalRequired { .. } => {
            (StatusCode::CONFLICT, "plugin_permission_approval_required")
        }
        PluginPackageError::ResourceLimit(_) => {
            (StatusCode::PAYLOAD_TOO_LARGE, "plugin_package_too_large")
        }
        PluginPackageError::FetchFailed(_) => {
            (StatusCode::BAD_GATEWAY, "plugin_source_fetch_failed")
        }
        PluginPackageError::TrustFailed(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "plugin_trust_failed")
        }
        PluginPackageError::Io(_) => (StatusCode::INTERNAL_SERVER_ERROR, "plugin_package_io_error"),
    };
    let details = match &error {
        PluginPackageError::PermissionApprovalRequired {
            plugin_id,
            permissions,
        } => Some(json!({
            "id": plugin_id,
            "permissions": permissions,
        })),
        _ => None,
    };
    plugin_http_error_response(status, code, error.to_string(), details)
}

fn plugin_http_error_response(
    status: StatusCode,
    code: &'static str,
    message: impl Into<String>,
    details: Option<serde_json::Value>,
) -> Response {
    let mut error = json!({
        "code": code,
        "message": message.into(),
        "retryable": false,
    });
    if let Some(details) = details {
        error["details"] = details;
    }
    let mut response = (status, Json(json!({ "error": error }))).into_response();
    response
        .headers_mut()
        .insert(SESSION_ERROR_CODE_HEADER, HeaderValue::from_static(code));
    response
}

async fn enable_plugin(
    State(state): State<ServerState>,
    Path(plugin_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    set_enabled_route(&state, &headers, &plugin_id, true, &body).await
}

async fn disable_plugin(
    State(state): State<ServerState>,
    Path(plugin_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    set_enabled_route(&state, &headers, &plugin_id, false, &body).await
}

async fn set_enabled_route(
    state: &ServerState,
    headers: &HeaderMap,
    plugin_id: &str,
    enabled: bool,
    body: &Bytes,
) -> Result<Response, StatusCode> {
    authorize(headers, &state.owner_token)?;
    validate_route_plugin_id(plugin_id)?;

    let manager = state.sessions.plugins();
    if body.is_empty() {
        if let Err(error) = manager.set_plugin_enabled(plugin_id, enabled).await {
            return Ok(plugin_error_response(error));
        }
    } else {
        let request: PluginScopeRequest = match parse_optional_json(body) {
            Ok(request) => request,
            Err(response) => return Ok(response),
        };
        let scope = request.scope;
        let workspace = match resolve_requested_workspace(state, request.workspace.as_deref()) {
            Ok(workspace) => workspace,
            Err(error) => return Ok(plugin_package_error_response(error)),
        };
        let user_config_dir = state.sessions.user_config_dir().to_path_buf();
        if let Err(error) =
            set_plugin_package_enabled(plugin_id, scope, &workspace, &user_config_dir, enabled)
                .await
        {
            return Ok(plugin_package_error_response(error));
        }
        match follow_saved_state(state, plugin_id, scope, &workspace, enabled).await {
            Ok(true) => {}
            Ok(false) => {
                return match installed_plugin_summary(
                    plugin_id,
                    scope,
                    &workspace,
                    &user_config_dir,
                    enabled,
                ) {
                    Ok(summary) => enabled_response(&summary),
                    Err(error) => Ok(plugin_package_error_response(error)),
                };
            }
            Err(error) => return Ok(plugin_error_response(error)),
        }
    }

    let summaries = manager.unit_summaries();
    let Some(summary) = summaries.iter().find(|unit| unit.id == plugin_id) else {
        return Err(StatusCode::NOT_FOUND);
    };
    enabled_response(summary)
}

/// Let the plugins of the Core itself follow a change of one installation, and
/// say whether they include it.
///
/// They are the plugins of the user and of the Core's own workspace. For any
/// other workspace, sessions read the lock file when they open.
async fn follow_saved_state(
    state: &ServerState,
    plugin_id: &str,
    scope: PluginScope,
    workspace: &std::path::Path,
    enabled: bool,
) -> Result<bool, PluginError> {
    if scope == PluginScope::Project && !is_same_file(workspace, state.sessions.default_workspace())
    {
        return Ok(false);
    }
    let manager = state.sessions.plugins();
    let user_plugins = state.sessions.user_config_dir().join("plugins");
    let loaded = manager.scope_of(plugin_id);
    let hides_installed = scope == PluginScope::Project && user_plugins.join(plugin_id).is_dir();
    if loaded == Some(scope) && (enabled || !hides_installed) {
        manager.set_plugin_enabled(plugin_id, enabled).await?;
    } else if scope == PluginScope::Project || loaded.is_none() {
        // The project plugin and the installed one with this ID may take turns.
        for error in state.sessions.reload_plugins().await {
            log::warn!("vanora: plugin: {error}");
        }
    }
    Ok(manager.scope_of(plugin_id) == Some(scope))
}

fn enabled_response(summary: &PluginUnitSummary) -> Result<Response, StatusCode> {
    let mut body = serde_json::to_value(summary).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(obj) = body.as_object_mut() {
        obj.insert("protocolVersion".to_owned(), json!(PROTOCOL_VERSION));
        obj.insert(
            "plugin".to_owned(),
            serde_json::to_value(summary).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        );
    }
    Ok(Json(body).into_response())
}

async fn webhook_root(
    State(state): State<ServerState>,
    Path(plugin_id): Path<String>,
    request: Request,
) -> Result<Response, StatusCode> {
    dispatch_webhook(state, plugin_id, String::new(), request).await
}

async fn webhook_subpath(
    State(state): State<ServerState>,
    Path((plugin_id, subpath)): Path<(String, String)>,
    request: Request,
) -> Result<Response, StatusCode> {
    dispatch_webhook(state, plugin_id, subpath, request).await
}

async fn dispatch_webhook(
    state: ServerState,
    plugin_id: String,
    subpath: String,
    request: Request,
) -> Result<Response, StatusCode> {
    validate_route_plugin_id(&plugin_id)?;
    authorize_webhook(request.headers(), &state.owner_token, &plugin_id)?;

    let method = request.method().as_str().to_owned();
    let query = request.uri().query().map(str::to_owned);
    let forwarded_headers = extract_forwarded_headers(request.headers());

    let body = axum::body::to_bytes(request.into_body(), MAX_WEBHOOK_BODY_BYTES)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;

    let mut normalized_path = if subpath.is_empty() {
        "/".to_owned()
    } else if subpath.starts_with('/') {
        subpath
    } else {
        format!("/{subpath}")
    };
    if let Some(q) = query
        && !q.is_empty()
    {
        normalized_path.push('?');
        normalized_path.push_str(&q);
    }

    let webhook_req = WebhookRequest {
        method,
        path: normalized_path,
        headers: forwarded_headers,
        body: body.to_vec(),
    };

    match state
        .sessions
        .plugins()
        .handle_webhook(&plugin_id, webhook_req)
        .await
    {
        Ok(webhook_resp) => {
            let status = StatusCode::from_u16(webhook_resp.status)
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut resp_headers = HeaderMap::new();
            for (name, value) in &webhook_resp.headers {
                if let (Ok(header_name), Ok(header_val)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(value),
                ) {
                    resp_headers.append(header_name, header_val);
                }
            }
            Ok((status, resp_headers, webhook_resp.body).into_response())
        }
        Err(error) => Ok(plugin_error_response(error)),
    }
}

fn validate_route_plugin_id(plugin_id: &str) -> Result<(), StatusCode> {
    if plugin_id.trim().is_empty()
        || matches!(plugin_id, "." | "..")
        || plugin_id.contains("..")
        || plugin_id
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\'))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

/// Converts a plugin ID into `<UPPER_SANITIZED_ID>` for `VANORA_PLUGIN_WEBHOOK_SECRET_<ID>`.
pub(crate) fn webhook_secret_env_name(plugin_id: &str) -> String {
    let sanitized: String = plugin_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("VANORA_PLUGIN_WEBHOOK_SECRET_{sanitized}")
}

fn authorize_webhook(
    headers: &HeaderMap,
    owner_token: &str,
    plugin_id: &str,
) -> Result<(), StatusCode> {
    if authorize(headers, owner_token).is_ok() {
        return Ok(());
    }

    let env_name = webhook_secret_env_name(plugin_id);
    let Ok(expected_secret) = env::var(&env_name) else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    if expected_secret.is_empty() {
        return Err(StatusCode::UNAUTHORIZED);
    }

    if let Some(provided) = headers
        .get(WEBHOOK_SECRET_HEADER)
        .and_then(|val| val.to_str().ok())
        && constant_time_equal(provided.as_bytes(), expected_secret.as_bytes())
    {
        return Ok(());
    }

    if let Ok(provided_bearer) = bearer(headers)
        && constant_time_equal(provided_bearer.as_bytes(), expected_secret.as_bytes())
    {
        return Ok(());
    }

    Err(StatusCode::UNAUTHORIZED)
}

fn extract_forwarded_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut forwarded = Vec::new();
    for (name, value) in headers {
        if *name == header::AUTHORIZATION
            || name.as_str().eq_ignore_ascii_case(WEBHOOK_SECRET_HEADER)
        {
            continue;
        }
        if let Ok(text) = value.to_str() {
            forwarded.push((name.as_str().to_owned(), text.to_owned()));
        }
    }
    forwarded
}

fn plugin_error_response(error: PluginError) -> Response {
    let lower = error.message.to_ascii_lowercase();
    let is_not_found = lower.contains("not found") || lower.contains("unknown plugin");
    let (status, code) = match error.code {
        _ if is_not_found => (StatusCode::NOT_FOUND, "plugin_not_found"),
        PluginErrorCode::Unsupported => (StatusCode::NOT_FOUND, "plugin_webhook_unsupported"),
        PluginErrorCode::InvalidParams | PluginErrorCode::InvalidManifest => {
            (StatusCode::BAD_REQUEST, "plugin_invalid_request")
        }
        PluginErrorCode::PermissionDenied | PluginErrorCode::TrustRequired => {
            (StatusCode::FORBIDDEN, "plugin_permission_denied")
        }
        PluginErrorCode::InvalidState => (StatusCode::CONFLICT, "plugin_disabled"),
        PluginErrorCode::Timeout => (StatusCode::GATEWAY_TIMEOUT, "plugin_timeout"),
        PluginErrorCode::ResourceLimit => (StatusCode::PAYLOAD_TOO_LARGE, "plugin_resource_limit"),
        PluginErrorCode::Cancelled => (StatusCode::SERVICE_UNAVAILABLE, "plugin_cancelled"),
        PluginErrorCode::UnsupportedRuntime | PluginErrorCode::Runtime | PluginErrorCode::Io => {
            (StatusCode::INTERNAL_SERVER_ERROR, "plugin_runtime_error")
        }
    };
    session_http_error_response(status, code, &error.to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{RpcCommand, RpcInputRecord, RpcOutputRecord};
    use crate::runtime::plugins::read_plugins_lock;
    use crate::runtime::workspace_trust::resolve_workspace;
    use crate::runtime::{RunConfig, SessionId, SessionStore, ThinkingSelection};
    use crate::server::SessionManager;
    use axum::Json;
    use axum::body::to_bytes;
    use axum::extract::Path as AxumPath;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    fn forwarded_headers_strip_owner_and_webhook_credentials() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
        headers.insert(WEBHOOK_SECRET_HEADER, "hook-secret".parse().unwrap());
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        headers.insert("x-github-event", "push".parse().unwrap());

        let forwarded = extract_forwarded_headers(&headers);
        assert_eq!(
            forwarded,
            vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("x-github-event".to_owned(), "push".to_owned()),
            ]
        );
    }

    struct PackageTestState {
        _directory: tempfile::TempDir,
        workspace: PathBuf,
        state: ServerState,
    }

    async fn package_test_state() -> PackageTestState {
        package_test_state_with_config(|_| {}).await
    }

    async fn package_test_state_with_config(
        configure: impl FnOnce(&mut RunConfig),
    ) -> PackageTestState {
        let directory = tempfile::tempdir().expect("tempdir");
        let workspace = directory.path().join("workspace");
        fs::create_dir_all(&workspace).expect("create workspace");
        let mut config = crate::server::sessions::test_config::test_config(
            &workspace,
            "gpt-4o-mini",
            ThinkingSelection::Unspecified,
        );
        configure(&mut config);
        config.agent_user_dir = directory.path().join("user/agents");
        let sessions = SessionManager::new(SessionStore::project(&workspace), config);
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &directory.path().join("grants.sqlite"),
        )
        .expect("build test server state");
        PackageTestState {
            _directory: directory,
            workspace,
            state,
        }
    }

    async fn register_local_plugin(
        state: &ServerState,
        session_id: SessionId,
        plugin_path: &str,
        instance_id: Option<&str>,
        expires_in_ms: Option<u64>,
    ) -> Response {
        crate::server::local_plugin::register(
            State(state.clone()),
            AxumPath(session_id.to_string()),
            owner_headers(state),
            Json(crate::server::local_plugin::LocalPluginRequest {
                plugin_path: plugin_path.to_owned(),
                instance_id: instance_id.map(str::to_owned),
                expires_in_ms,
            }),
        )
        .await
        .expect("register local plugin")
    }

    async fn unregister_local_plugin(
        state: &ServerState,
        session_id: SessionId,
        plugin_path: &str,
        instance_id: Option<&str>,
    ) -> Response {
        crate::server::local_plugin::unregister(
            State(state.clone()),
            AxumPath(session_id.to_string()),
            owner_headers(state),
            Json(crate::server::local_plugin::LocalPluginRequest {
                plugin_path: plugin_path.to_owned(),
                instance_id: instance_id.map(str::to_owned),
                expires_in_ms: None,
            }),
        )
        .await
        .expect("unregister local plugin")
    }

    fn owner_headers(state: &ServerState) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", state.owner_token.as_ref())
                .parse()
                .expect("authorization header"),
        );
        headers
    }

    fn write_test_plugin(
        dir: &std::path::Path,
        id: &str,
        version: &str,
        permissions: serde_json::Value,
    ) {
        fs::create_dir_all(dir).expect("create plugin dir");
        let manifest = json!({
            "apiVersion": 2,
            "id": id,
            "name": id,
            "version": version,
            "permissions": permissions,
        });
        fs::write(
            dir.join("plugin.json"),
            serde_json::to_vec(&manifest).expect("serialize manifest"),
        )
        .expect("write plugin.json");
    }

    async fn response_json(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read response body");
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes).into_owned() }));
        (status, value)
    }

    #[tokio::test]
    async fn local_plugin_instance_replacement_drops_previous_registration() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let first_session = state
            .sessions
            .create_workspace_session(SessionId::new(), &test.workspace)
            .await
            .expect("create first session");
        let second_session = state
            .sessions
            .create_workspace_session(SessionId::new(), &test.workspace)
            .await
            .expect("create second session");
        let plugin_dir = test.workspace.join("desktop-instance-plugin");
        write_test_plugin(
            &plugin_dir,
            "desktop-instance",
            "0.1.0",
            json!({"tools": []}),
        );
        let plugin_path = plugin_dir.to_string_lossy().into_owned();
        for session in [&first_session, &second_session] {
            let response = crate::server::local_plugin::register(
                State(state.clone()),
                AxumPath(session.session_id().to_string()),
                owner_headers(&state),
                Json(crate::server::local_plugin::LocalPluginRequest {
                    plugin_path: plugin_path.clone(),
                    instance_id: Some("desktop-instance-1".to_owned()),
                    expires_in_ms: Some(60_000),
                }),
            )
            .await
            .expect("register local plugin");
            assert_eq!(response.status(), StatusCode::OK);
        }
        {
            let registry = state.local_plugins.lock().expect("registry");
            assert_eq!(
                registry.len(),
                1,
                "stale instance registration must be replaced"
            );
            assert!(
                registry
                    .values()
                    .all(|registration| registration.session_id == second_session.session_id()),
                "registry must point at the newest instance/session"
            );
        }
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[derive(Clone)]
    struct HeldModelState {
        received: tokio::sync::mpsc::UnboundedSender<()>,
        release: tokio::sync::watch::Receiver<bool>,
    }

    async fn held_model_reply(State(mut state): State<HeldModelState>) -> impl IntoResponse {
        let _ = state.received.send(());
        let _ = state.release.wait_for(|released| *released).await;
        let chunk = |delta: serde_json::Value, finish_reason: Option<&str>| {
            let value = json!({
                "id": "local-plugin-busy-test",
                "object": "chat.completion.chunk",
                "model": "gpt-4o-mini",
                "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
            });
            format!("data: {value}\n\n")
        };
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!(
                "{}{}data: [DONE]\n\n",
                chunk(json!({"role": "assistant", "content": "Done."}), None),
                chunk(json!({}), Some("stop")),
            ),
        )
    }

    async fn wait_for_workspace_resources_reloaded(
        events: &mut crate::server::SessionSubscription,
    ) {
        loop {
            match events.recv().await.expect("session event") {
                RpcOutputRecord::Event(event)
                    if event["type"] == crate::protocol::EVENT_WORKSPACE_RESOURCES_RELOADED =>
                {
                    break;
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn local_plugin_registration_expires_and_auto_revokes() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let session = state
            .sessions
            .create_workspace_session(SessionId::new(), &test.workspace)
            .await
            .expect("create workspace session");
        let session_id = session.session_id();
        let plugin_dir = test.workspace.join("desktop-expiry-plugin");
        write_test_plugin(&plugin_dir, "desktop-expiry", "0.1.0", json!({"tools": []}));
        let expires_in_ms = 86_400_000;
        let response = register_local_plugin(
            &state,
            session_id,
            &plugin_dir.to_string_lossy(),
            Some("desktop-expiry-1"),
            Some(expires_in_ms),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.local_plugins.lock().expect("registry").len(), 1);
        let mut events = session.subscribe();

        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(expires_in_ms + 1)).await;
        wait_for_workspace_resources_reloaded(&mut events).await;
        assert!(
            state.local_plugins.lock().expect("registry").is_empty(),
            "expired local plugin registration was not revoked"
        );
        tokio::time::resume();
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn renewing_local_plugin_extends_expiry_without_replacement_timer_race() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let session = state
            .sessions
            .create_workspace_session(SessionId::new(), &test.workspace)
            .await
            .expect("create workspace session");
        let session_id = session.session_id();
        let plugin_dir = test.workspace.join("desktop-renew-plugin");
        write_test_plugin(&plugin_dir, "desktop-renew", "0.1.0", json!({"tools": []}));
        let response = register_local_plugin(
            &state,
            session_id,
            &plugin_dir.to_string_lossy(),
            Some("desktop-renew-1"),
            Some(30_000),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let first_expiry = state
            .local_plugins
            .lock()
            .expect("registry")
            .values()
            .next()
            .and_then(|registration| registration.expires_at_ms)
            .expect("first expiry");
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(20_000)).await;
        let response = register_local_plugin(
            &state,
            session_id,
            &plugin_dir.to_string_lossy(),
            Some("desktop-renew-1"),
            Some(30_000),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let renewed_expiry = state
            .local_plugins
            .lock()
            .expect("registry")
            .values()
            .next()
            .and_then(|registration| registration.expires_at_ms)
            .expect("renewed expiry");
        assert!(renewed_expiry >= first_expiry);
        tokio::time::advance(Duration::from_millis(15_000)).await;
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            state.local_plugins.lock().expect("registry").len(),
            1,
            "renewed registration must outlive the original expiry"
        );
        tokio::time::resume();
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn expired_local_plugin_waits_for_busy_turn_then_unregisters() {
        let (received, mut received_requests) = tokio::sync::mpsc::unbounded_channel();
        let (release, release_model) = tokio::sync::watch::channel(false);
        let model_listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind model stub");
        let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
        let model_routes = Router::new()
            .route("/v1/chat/completions", post(held_model_reply))
            .with_state(HeldModelState {
                received,
                release: release_model,
            });
        let model = tokio::spawn(async move {
            let _ = axum::serve(model_listener, model_routes).await;
        });
        let test = package_test_state_with_config(|config| {
            config.provider = "deepseek".parse().expect("DeepSeek provider");
            config.base_url = Some(model_url.clone());
            config.base_url_override = Some(model_url);
        })
        .await;
        let state = test.state.clone();
        let session = state
            .sessions
            .create_workspace_session(SessionId::new(), &test.workspace)
            .await
            .expect("create workspace session");
        let session_id = session.session_id();
        let plugin_dir = test.workspace.join("desktop-busy-plugin");
        write_test_plugin(&plugin_dir, "desktop-busy", "0.1.0", json!({"tools": []}));
        let expires_in_ms = 30_000;
        let response = register_local_plugin(
            &state,
            session_id,
            &plugin_dir.to_string_lossy(),
            Some("desktop-busy-1"),
            Some(expires_in_ms),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.local_plugins.lock().expect("registry").len(), 1);
        let mut events = session.subscribe();

        let prompt = session
            .request(RpcInputRecord::Command(RpcCommand::Prompt {
                id: Some("busy-run".to_owned()),
                message: "hold the session busy".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            }))
            .await
            .expect("start prompt");
        assert!(matches!(
            prompt,
            Some(RpcOutputRecord::Response(ref response)) if response.success
        ));
        received_requests
            .recv()
            .await
            .expect("model request received");

        // The session is busy in a model run. Expiring the registration must
        // keep it tracked until the worker can actually unregister it.
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(expires_in_ms + 1)).await;
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            state.local_plugins.lock().expect("registry").len(),
            1,
            "expired registration must remain registered while the busy worker rejects unregister"
        );

        release.send_replace(true);
        wait_for_workspace_resources_reloaded(&mut events).await;
        assert!(
            state.local_plugins.lock().expect("registry").is_empty(),
            "expired registration must be revoked after the busy turn settles"
        );
        tokio::time::resume();
        model.abort();
        let _ = model.await;
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn renewing_local_plugin_while_busy_succeeds_without_workspace_reload() {
        let (received, mut received_requests) = tokio::sync::mpsc::unbounded_channel();
        let (release, release_model) = tokio::sync::watch::channel(false);
        let model_listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind model stub");
        let model_url = format!("http://{}/v1", model_listener.local_addr().unwrap());
        let model_routes = Router::new()
            .route("/v1/chat/completions", post(held_model_reply))
            .with_state(HeldModelState {
                received,
                release: release_model,
            });
        let model = tokio::spawn(async move {
            let _ = axum::serve(model_listener, model_routes).await;
        });
        let test = package_test_state_with_config(|config| {
            config.provider = "deepseek".parse().expect("DeepSeek provider");
            config.base_url = Some(model_url.clone());
            config.base_url_override = Some(model_url);
        })
        .await;
        let state = test.state.clone();
        let session = state
            .sessions
            .create_workspace_session(SessionId::new(), &test.workspace)
            .await
            .expect("create workspace session");
        let session_id = session.session_id();
        let plugin_dir = test.workspace.join("desktop-busy-renew-plugin");
        write_test_plugin(
            &plugin_dir,
            "desktop-busy-renew",
            "0.1.0",
            json!({"tools": []}),
        );
        let response = register_local_plugin(
            &state,
            session_id,
            &plugin_dir.to_string_lossy(),
            Some("desktop-busy-renew-1"),
            Some(30_000),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut events = session.subscribe();
        let prompt = session
            .request(RpcInputRecord::Command(RpcCommand::Prompt {
                id: Some("busy-renew-run".to_owned()),
                message: "hold the session busy".to_owned(),
                images: Vec::new(),
                streaming_behavior: None,
                intent: None,
            }))
            .await
            .expect("start prompt");
        assert!(matches!(
            prompt,
            Some(RpcOutputRecord::Response(ref response)) if response.success
        ));
        received_requests
            .recv()
            .await
            .expect("model request received");

        let response = register_local_plugin(
            &state,
            session_id,
            &plugin_dir.to_string_lossy(),
            Some("desktop-busy-renew-1"),
            Some(60_000),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "renewing an existing local plugin lease must not require an idle workspace reload"
        );
        assert_eq!(
            state.local_plugins.lock().expect("registry").len(),
            1,
            "renewal must keep the single registration"
        );

        release.send_replace(true);
        loop {
            match events.recv().await.expect("session event") {
                RpcOutputRecord::Event(event) if event["type"] == "session_settled" => break,
                _ => {}
            }
        }
        model.abort();
        let _ = model.await;
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn closing_session_clears_local_plugin_registrations_and_stops_timer() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let session = state
            .sessions
            .create_workspace_session(SessionId::new(), &test.workspace)
            .await
            .expect("create workspace session");
        let session_id = session.session_id();
        let plugin_dir = test.workspace.join("desktop-close-plugin");
        write_test_plugin(&plugin_dir, "desktop-close", "0.1.0", json!({"tools": []}));
        let expires_in_ms = 86_400_000;
        let response = register_local_plugin(
            &state,
            session_id,
            &plugin_dir.to_string_lossy(),
            Some("desktop-close-1"),
            Some(expires_in_ms),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.local_plugins.lock().expect("registry").len(), 1);
        drop(session);

        state.sessions.close_session(session_id).await;
        assert!(
            state.local_plugins.lock().expect("registry").is_empty(),
            "closing a session must clear its local plugin registrations"
        );
        assert!(state.sessions.supervisor.session_ids().is_empty());

        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(expires_in_ms + 1)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            state.sessions.supervisor.session_ids().is_empty(),
            "an expiry timer must not reopen a closed session"
        );
        assert!(state.local_plugins.lock().expect("registry").is_empty());
        tokio::time::resume();
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test(start_paused = true)]
    async fn retiring_session_clears_local_plugin_registrations_and_stops_timer() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let session = state
            .sessions
            .create_workspace_session(SessionId::new(), &test.workspace)
            .await
            .expect("create workspace session");
        let session_id = session.session_id();
        let plugin_dir = test.workspace.join("desktop-retire-plugin");
        write_test_plugin(&plugin_dir, "desktop-retire", "0.1.0", json!({"tools": []}));
        let expires_in_ms = 86_400_000;
        let response = register_local_plugin(
            &state,
            session_id,
            &plugin_dir.to_string_lossy(),
            Some("desktop-retire-1"),
            Some(expires_in_ms),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.local_plugins.lock().expect("registry").len(), 1);
        drop(session);

        for _ in 0..12 {
            tokio::time::advance(crate::server::sessions::SESSION_WORKER_IDLE_CHECK).await;
            tokio::task::yield_now().await;
        }
        assert!(
            state.sessions.supervisor.session_ids().is_empty(),
            "idle worker should retire"
        );
        assert!(
            state.local_plugins.lock().expect("registry").is_empty(),
            "retiring a worker must clear its local plugin registrations"
        );

        tokio::time::advance(Duration::from_millis(expires_in_ms + 1)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            state.sessions.supervisor.session_ids().is_empty(),
            "an expiry timer must not reopen a retired session"
        );
        assert!(state.local_plugins.lock().expect("registry").is_empty());
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn stale_local_plugin_instance_delete_does_not_revoke_newer_registration() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let session = state
            .sessions
            .create_workspace_session(SessionId::new(), &test.workspace)
            .await
            .expect("create workspace session");
        let session_id = session.session_id();
        let plugin_dir = test.workspace.join("desktop-stale-delete-plugin");
        write_test_plugin(
            &plugin_dir,
            "desktop-stale-delete",
            "0.1.0",
            json!({"tools": []}),
        );
        let plugin_path = plugin_dir.to_string_lossy().into_owned();

        let response =
            unregister_local_plugin(&state, session_id, &plugin_path, Some("bad\ninstance")).await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "local_plugin_instance_invalid");

        for instance in ["desktop-old", "desktop-new"] {
            let response = register_local_plugin(
                &state,
                session_id,
                &plugin_path,
                Some(instance),
                Some(60_000),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        {
            let registry = state.local_plugins.lock().expect("registry");
            assert_eq!(registry.len(), 1);
            assert_eq!(
                registry
                    .values()
                    .next()
                    .and_then(|registration| registration.instance_id.as_deref()),
                Some("desktop-new")
            );
        }

        let response =
            unregister_local_plugin(&state, session_id, &plugin_path, Some("desktop-old")).await;
        assert_eq!(response.status(), StatusCode::OK);
        {
            let registry = state.local_plugins.lock().expect("registry");
            assert_eq!(
                registry.len(),
                1,
                "a stale instance DELETE must not revoke the newer registration"
            );
            assert_eq!(
                registry
                    .values()
                    .next()
                    .and_then(|registration| registration.instance_id.as_deref()),
                Some("desktop-new")
            );
        }

        let response =
            unregister_local_plugin(&state, session_id, &plugin_path, Some("desktop-new")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            state.local_plugins.lock().expect("registry").is_empty(),
            "the current instance DELETE must still unregister"
        );
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn package_routes_reject_non_owner_and_invalid_requests() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let unauthorized = HeaderMap::new();
        let wrong = {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, "Bearer wrong-token".parse().unwrap());
            headers
        };
        let owner = owner_headers(&state);
        let source = test.workspace.join("source");
        write_test_plugin(&source, "auth-demo", "0.1.0", json!({"tools": []}));
        let install_body = Bytes::from(json!({"source": source.to_string_lossy()}).to_string());

        for headers in [unauthorized, wrong] {
            let response =
                install_plugin_route(State(state.clone()), headers.clone(), install_body.clone())
                    .await;
            let (status, body) = response_json(response).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(body["error"]["code"], "unauthorized");

            let response =
                update_plugins_route(State(state.clone()), headers.clone(), Bytes::new()).await;
            let (status, body) = response_json(response).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(body["error"]["code"], "unauthorized");

            let response = remove_plugin_route(
                State(state.clone()),
                Path("auth-demo".to_owned()),
                headers.clone(),
                Bytes::new(),
            )
            .await;
            let (status, body) = response_json(response).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(body["error"]["code"], "unauthorized");

            let response = trust_project_plugin_route(
                State(state.clone()),
                Path("auth-demo".to_owned()),
                headers,
                Bytes::new(),
            )
            .await;
            let (status, body) = response_json(response).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(body["error"]["code"], "unauthorized");
        }

        let response = install_plugin_route(
            State(state.clone()),
            owner.clone(),
            Bytes::from("{not json"),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "plugin_request_invalid");

        let response =
            install_plugin_route(State(state.clone()), owner.clone(), Bytes::new()).await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "plugin_request_invalid");

        let response = install_plugin_route(
            State(state.clone()),
            owner.clone(),
            Bytes::from(json!({"source": "relative/source"}).to_string()),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "plugin_request_invalid");

        let missing = test.workspace.join("missing-source");
        let response = install_plugin_route(
            State(state.clone()),
            owner.clone(),
            Bytes::from(json!({"source": missing.to_string_lossy()}).to_string()),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "plugin_source_not_found");

        let response = remove_plugin_route(
            State(state.clone()),
            Path("missing-plugin".to_owned()),
            owner.clone(),
            Bytes::new(),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "plugin_not_found");

        let response = trust_project_plugin_route(
            State(state.clone()),
            Path("missing-plugin".to_owned()),
            owner.clone(),
            Bytes::new(),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "plugin_not_found");

        let response = trust_project_plugin_route(
            State(state.clone()),
            Path("auth-demo".to_owned()),
            owner,
            Bytes::from(json!({"workspace": "relative/workspace"}).to_string()),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "plugin_workspace_invalid");

        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn install_update_and_remove_routes_manage_global_plugin_packages() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let owner = owner_headers(&state);
        let source = test.workspace.join("source-http-demo");
        let permissions = json!({"tools": [], "session": "none"});
        write_test_plugin(&source, "http-demo", "0.1.0", permissions.clone());

        let response = install_plugin_route(
            State(state.clone()),
            owner.clone(),
            Bytes::from(json!({"source": source.to_string_lossy()}).to_string()),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], "http-demo");
        assert_eq!(body["version"], "0.1.0");
        assert_eq!(body["scope"], "global");
        assert_eq!(body["plugin"]["id"], "http-demo");
        assert_eq!(body["errors"], json!([]));
        assert!(
            body["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "http-demo")
        );
        let user_dir = state.sessions.user_config_dir().to_path_buf();
        assert!(user_dir.join("plugins/http-demo/plugin.json").is_file());
        assert!(user_dir.join("plugins.lock").is_file());

        let changed_permissions = json!({"tools": [], "session": "none", "exec": true});
        write_test_plugin(&source, "http-demo", "0.2.0", changed_permissions.clone());
        let response = update_plugins_route(
            State(state.clone()),
            owner.clone(),
            Bytes::from(json!({"id": "http-demo"}).to_string()),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "plugin_permission_approval_required");
        assert_eq!(body["error"]["details"]["id"], "http-demo");
        assert_eq!(body["error"]["details"]["permissions"], changed_permissions);

        let response = update_plugins_route(
            State(state.clone()),
            owner.clone(),
            Bytes::from(json!({"id": "http-demo", "approvePermissions": true}).to_string()),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["updated"][0]["id"], "http-demo");
        assert_eq!(body["updated"][0]["version"], "0.2.0");
        assert_eq!(body["errors"], json!([]));
        assert!(
            body["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "http-demo" && plugin["version"] == "0.2.0")
        );

        let response = remove_plugin_route(
            State(state.clone()),
            Path("http-demo".to_owned()),
            owner.clone(),
            Bytes::new(),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], "http-demo");
        assert_eq!(body["removed"], true);
        assert_eq!(body["scope"], "global");
        assert!(!user_dir.join("plugins/http-demo").exists());
        assert!(
            !body["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "http-demo")
        );

        let response = remove_plugin_route(
            State(state.clone()),
            Path("http-demo".to_owned()),
            owner,
            Bytes::new(),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "plugin_not_found");

        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn project_install_remove_and_trust_routes_update_project_trust() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let owner = owner_headers(&state);
        let workspace = resolve_workspace(&test.workspace).expect("resolve workspace");
        let workspace_text = workspace.to_string_lossy().into_owned();
        let source = test.workspace.join("source-project-demo");
        write_test_plugin(&source, "project-demo", "0.1.0", json!({"tools": []}));

        let response = install_plugin_route(
            State(state.clone()),
            owner.clone(),
            Bytes::from(
                json!({
                    "source": source.to_string_lossy(),
                    "scope": "project",
                    "workspace": workspace_text,
                })
                .to_string(),
            ),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], "project-demo");
        assert_eq!(body["scope"], "project");
        assert_eq!(
            body["root"].as_str(),
            Some(
                workspace
                    .join(".vanora")
                    .join("plugins")
                    .join("project-demo")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(body["errors"], json!([]));
        assert!(
            body["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "project-demo")
        );
        let settings_path = state.sessions.user_config_dir().join("settings.json");
        let trusted = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert_eq!(
            trusted.get("project-demo").map(String::as_str),
            body["sha256"].as_str()
        );

        let manual_dir = workspace.join(".vanora/plugins/manual");
        write_test_plugin(&manual_dir, "manual", "0.1.0", json!({"tools": []}));
        let response = trust_project_plugin_route(
            State(state.clone()),
            Path("manual".to_owned()),
            owner.clone(),
            Bytes::from(json!({"workspace": workspace_text}).to_string()),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], "manual");
        assert_eq!(body["trusted"], true);
        assert_eq!(body["errors"], json!([]));
        let manual_hash =
            crate::runtime::plugins::compute_tree_sha256(&manual_dir).expect("hash manual");
        assert_eq!(body["sha256"].as_str(), Some(manual_hash.as_str()));
        let trusted = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert_eq!(
            trusted.get("manual").map(String::as_str),
            Some(manual_hash.as_str())
        );
        assert!(
            body["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "manual")
        );

        write_test_plugin(&manual_dir, "manual", "0.2.0", json!({"tools": []}));
        let changed_manual_hash =
            crate::runtime::plugins::compute_tree_sha256(&manual_dir).expect("hash changed manual");
        assert_ne!(changed_manual_hash, manual_hash);
        let Json(body) = reload_plugins(State(state.clone()), owner_headers(&state))
            .await
            .expect("reload plugins");
        assert_eq!(body["protocolVersion"], PROTOCOL_VERSION);
        assert!(
            !body["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "manual"),
            "changed plugin content must invalidate prior project trust"
        );
        assert!(
            !body["errors"].as_array().expect("errors array").is_empty(),
            "untrusted project plugin must be reported on reload"
        );
        let trusted = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert_eq!(
            trusted.get("manual").map(String::as_str),
            Some(manual_hash.as_str()),
            "invalidated trust must remain on the old digest until re-approved"
        );

        let response = trust_project_plugin_route(
            State(state.clone()),
            Path("manual".to_owned()),
            owner_headers(&state),
            Bytes::from(json!({"workspace": workspace_text}).to_string()),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], "manual");
        assert_eq!(body["trusted"], true);
        assert_eq!(body["sha256"].as_str(), Some(changed_manual_hash.as_str()));
        assert_eq!(body["errors"], json!([]));
        assert!(
            body["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "manual"),
            "re-approving changed content must restore the trusted plugin"
        );
        let trusted = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert_eq!(
            trusted.get("manual").map(String::as_str),
            Some(changed_manual_hash.as_str())
        );

        let response = remove_plugin_route(
            State(state.clone()),
            Path("project-demo".to_owned()),
            owner.clone(),
            Bytes::from(json!({"scope": "project", "workspace": workspace_text}).to_string()),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["removed"], true);
        assert_eq!(body["scope"], "project");
        assert!(!workspace.join(".vanora/plugins/project-demo").exists());
        let trusted = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert!(!trusted.contains_key("project-demo"));

        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn package_routes_are_reachable_over_http() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let app = routes(Router::new()).with_state(state.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::new();
        let url = format!("http://{address}");
        let source = test.workspace.join("source-route-demo");
        write_test_plugin(&source, "route-demo", "0.1.0", json!({"tools": []}));

        let installed: serde_json::Value = client
            .post(format!("{url}/v2/plugins/install"))
            .bearer_auth(state.owner_token.as_ref())
            .json(&json!({"source": source.to_string_lossy()}))
            .send()
            .await
            .expect("POST /v2/plugins/install")
            .error_for_status()
            .expect("install 200")
            .json()
            .await
            .expect("install JSON");
        assert_eq!(installed["id"], "route-demo");

        let listed: serde_json::Value = client
            .get(format!("{url}/v2/plugins"))
            .bearer_auth(state.owner_token.as_ref())
            .send()
            .await
            .expect("GET /v2/plugins")
            .error_for_status()
            .expect("list 200")
            .json()
            .await
            .expect("list JSON");
        assert!(
            listed["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "route-demo")
        );

        let removed: serde_json::Value = client
            .post(format!("{url}/v2/plugins/route-demo/remove"))
            .bearer_auth(state.owner_token.as_ref())
            .send()
            .await
            .expect("POST /v2/plugins/{id}/remove")
            .error_for_status()
            .expect("remove 200")
            .json()
            .await
            .expect("remove JSON");
        assert_eq!(removed["removed"], true);

        let unauthorized = client
            .post(format!("{url}/v2/plugins/install"))
            .json(&json!({"source": source.to_string_lossy()}))
            .send()
            .await
            .expect("unauthorized install");
        assert_eq_status(unauthorized.status(), StatusCode::UNAUTHORIZED);

        server.abort();
        let _ = server.await;
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    async fn start_http_server(state: ServerState) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let app = routes(Router::new()).with_state(state);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}"), server)
    }

    async fn assert_http_error(
        response: reqwest::Response,
        status: StatusCode,
        code: &str,
    ) -> serde_json::Value {
        assert_eq!(response.status().as_u16(), status.as_u16());
        assert_eq!(
            response
                .headers()
                .get(SESSION_ERROR_CODE_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some(code)
        );
        let body: serde_json::Value = response.json().await.expect("error JSON");
        assert_eq!(body["error"]["code"], code);
        assert_eq!(body["error"]["retryable"], false);
        body
    }

    #[tokio::test]
    async fn package_http_routes_enforce_owner_and_map_errors() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let (base, server) = start_http_server(state.clone()).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client");
        let owner = state.owner_token.to_string();
        let source = test.workspace.join("source-errors");
        write_test_plugin(&source, "error-demo", "0.1.0", json!({"tools": []}));
        let source_text = source.to_string_lossy().into_owned();

        for (method, path) in [
            (reqwest::Method::POST, "/v2/plugins/install"),
            (reqwest::Method::POST, "/v2/plugins/add"),
            (reqwest::Method::POST, "/v2/plugins/update"),
            (reqwest::Method::POST, "/v2/plugins/error-demo/remove"),
            (reqwest::Method::POST, "/v2/plugins/error-demo/trust"),
        ] {
            let response = client
                .request(method, format!("{base}{path}"))
                .json(&json!({"source": source_text}))
                .send()
                .await
                .expect("unauthorized package request");
            let body = assert_http_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
            assert_eq!(
                body["error"]["message"],
                "A valid owner bearer token is required"
            );
        }

        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth("wrong-owner-token")
            .json(&json!({"source": source_text}))
            .send()
            .await
            .expect("wrong owner install");
        assert_http_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;

        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .body("{not json")
            .send()
            .await
            .expect("invalid JSON install");
        assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_request_invalid").await;

        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .send()
            .await
            .expect("empty install");
        assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_request_invalid").await;

        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .json(&json!({"source": "relative/source"}))
            .send()
            .await
            .expect("relative source install");
        assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_request_invalid").await;

        let missing = test.workspace.join("missing-source");
        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .json(&json!({"source": missing.to_string_lossy()}))
            .send()
            .await
            .expect("missing source install");
        assert_http_error(response, StatusCode::NOT_FOUND, "plugin_source_not_found").await;

        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .json(&json!({"source": "http://example.com/plugin.vpkg"}))
            .send()
            .await
            .expect("unsupported source install");
        assert_http_error(
            response,
            StatusCode::BAD_REQUEST,
            "plugin_source_unsupported",
        )
        .await;

        let bad_manifest = test.workspace.join("bad-manifest");
        fs::create_dir_all(&bad_manifest).expect("create bad manifest dir");
        fs::write(bad_manifest.join("plugin.json"), "{not json").expect("write bad manifest");
        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .json(&json!({"source": bad_manifest.to_string_lossy()}))
            .send()
            .await
            .expect("bad manifest install");
        assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_manifest_invalid").await;

        let no_manifest = test.workspace.join("no-manifest");
        fs::create_dir_all(&no_manifest).expect("create manifestless dir");
        fs::write(no_manifest.join("README.md"), "# no manifest").expect("write readme");
        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .json(&json!({"source": no_manifest.to_string_lossy()}))
            .send()
            .await
            .expect("manifestless install");
        assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_package_invalid").await;

        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .json(&json!({
                "source": source_text,
                "scope": "project",
                "workspace": "relative/workspace"
            }))
            .send()
            .await
            .expect("relative workspace install");
        assert_http_error(
            response,
            StatusCode::BAD_REQUEST,
            "plugin_workspace_invalid",
        )
        .await;

        let response = client
            .post(format!("{base}/v2/plugins/bad.id/remove"))
            .bearer_auth(&owner)
            .send()
            .await
            .expect("invalid plugin id remove");
        assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_id_invalid").await;

        let response = client
            .post(format!("{base}/v2/plugins/missing-plugin/remove"))
            .bearer_auth(&owner)
            .send()
            .await
            .expect("missing plugin remove");
        assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;

        let response = client
            .post(format!("{base}/v2/plugins/missing-plugin/trust"))
            .bearer_auth(&owner)
            .send()
            .await
            .expect("missing plugin trust");
        assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;

        let response = client
            .post(format!("{base}/v2/plugins/update"))
            .bearer_auth(&owner)
            .json(&json!({"id": "missing-plugin"}))
            .send()
            .await
            .expect("missing plugin update");
        assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;

        let response = client
            .post(format!("{base}/v2/plugins/update"))
            .bearer_auth(&owner)
            .json(&json!({"id": "bad.id"}))
            .send()
            .await
            .expect("invalid plugin id update");
        assert_http_error(response, StatusCode::BAD_REQUEST, "plugin_id_invalid").await;

        server.abort();
        let _ = server.await;
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn package_http_lifecycle_installs_updates_with_approval_and_removes() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let (base, server) = start_http_server(state.clone()).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client");
        let owner = state.owner_token.to_string();
        let source = test.workspace.join("source-http-lifecycle");
        write_test_plugin(
            &source,
            "http-lifecycle",
            "0.1.0",
            json!({"tools": [], "session": "none"}),
        );

        let response = client
            .post(format!("{base}/v2/plugins/add"))
            .bearer_auth(&owner)
            .json(&json!({"source": source.to_string_lossy()}))
            .send()
            .await
            .expect("install via /add alias");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let installed: serde_json::Value = response.json().await.expect("install JSON");
        assert_eq!(installed["id"], "http-lifecycle");
        assert_eq!(installed["version"], "0.1.0");
        assert_eq!(installed["scope"], "global");
        assert_eq!(installed["plugin"]["id"], "http-lifecycle");
        assert_eq!(installed["errors"], json!([]));
        assert!(
            installed["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "http-lifecycle")
        );
        let user_dir = state.sessions.user_config_dir().to_path_buf();
        assert!(
            user_dir
                .join("plugins/http-lifecycle/plugin.json")
                .is_file()
        );

        write_test_plugin(
            &source,
            "http-lifecycle",
            "0.2.0",
            json!({"tools": [], "session": "none"}),
        );
        let response = client
            .post(format!("{base}/v2/plugins/update"))
            .bearer_auth(&owner)
            .json(&json!({"id": "http-lifecycle"}))
            .send()
            .await
            .expect("version bump update");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let updated: serde_json::Value = response.json().await.expect("update JSON");
        assert_eq!(updated["updated"][0]["version"], "0.2.0");
        assert_eq!(updated["errors"], json!([]));

        let changed_permissions = json!({"tools": [], "session": "none", "exec": true});
        write_test_plugin(
            &source,
            "http-lifecycle",
            "0.3.0",
            changed_permissions.clone(),
        );
        let response = client
            .post(format!("{base}/v2/plugins/update"))
            .bearer_auth(&owner)
            .json(&json!({"id": "http-lifecycle"}))
            .send()
            .await
            .expect("permission changing update");
        let body = assert_http_error(
            response,
            StatusCode::CONFLICT,
            "plugin_permission_approval_required",
        )
        .await;
        assert_eq!(body["error"]["details"]["id"], "http-lifecycle");
        assert_eq!(body["error"]["details"]["permissions"], changed_permissions);

        let response = client
            .post(format!("{base}/v2/plugins/update"))
            .bearer_auth(&owner)
            .json(&json!({"id": "http-lifecycle", "approvePermissions": true}))
            .send()
            .await
            .expect("approved update");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let updated: serde_json::Value = response.json().await.expect("approved update JSON");
        assert_eq!(updated["updated"][0]["version"], "0.3.0");
        assert!(
            updated["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "http-lifecycle" && plugin["version"] == "0.3.0")
        );

        let response = client
            .post(format!("{base}/v2/plugins/http-lifecycle/remove"))
            .bearer_auth(&owner)
            .send()
            .await
            .expect("remove plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let removed: serde_json::Value = response.json().await.expect("remove JSON");
        assert_eq!(removed["id"], "http-lifecycle");
        assert_eq!(removed["removed"], true);
        assert_eq!(removed["scope"], "global");
        assert!(!user_dir.join("plugins/http-lifecycle").exists());
        assert!(
            !removed["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "http-lifecycle")
        );

        let response = client
            .post(format!("{base}/v2/plugins/http-lifecycle/remove"))
            .bearer_auth(&owner)
            .send()
            .await
            .expect("remove missing plugin");
        assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;

        server.abort();
        let _ = server.await;
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn project_package_http_lifecycle_installs_trusts_and_removes() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let (base, server) = start_http_server(state.clone()).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client");
        let owner = state.owner_token.to_string();
        let workspace = resolve_workspace(&test.workspace).expect("resolve workspace");
        let workspace_text = workspace.to_string_lossy().into_owned();
        let source = test.workspace.join("source-project-http");
        write_test_plugin(&source, "project-http", "0.1.0", json!({"tools": []}));

        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .json(&json!({
                "source": source.to_string_lossy(),
                "scope": "project",
                "workspace": workspace_text
            }))
            .send()
            .await
            .expect("project install");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let installed: serde_json::Value = response.json().await.expect("project install JSON");
        assert_eq!(installed["id"], "project-http");
        assert_eq!(installed["scope"], "project");
        assert_eq!(
            installed["root"].as_str(),
            Some(
                workspace
                    .join(".vanora")
                    .join("plugins")
                    .join("project-http")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(installed["errors"], json!([]));
        let settings_path = state.sessions.user_config_dir().join("settings.json");
        let trusted = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert_eq!(
            trusted.get("project-http").map(String::as_str),
            installed["sha256"].as_str()
        );

        let manual_dir = workspace.join(".vanora/plugins/manual-http");
        write_test_plugin(&manual_dir, "manual-http", "0.1.0", json!({"tools": []}));
        let response = client
            .post(format!("{base}/v2/plugins/manual-http/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": workspace_text}))
            .send()
            .await
            .expect("trust manual project plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let trusted_plugin: serde_json::Value = response.json().await.expect("trust JSON");
        assert_eq!(trusted_plugin["id"], "manual-http");
        assert_eq!(trusted_plugin["trusted"], true);
        assert_eq!(trusted_plugin["errors"], json!([]));
        let manual_hash =
            crate::runtime::plugins::compute_tree_sha256(&manual_dir).expect("hash manual");
        assert_eq!(
            trusted_plugin["sha256"].as_str(),
            Some(manual_hash.as_str())
        );
        let trusted = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert_eq!(
            trusted.get("manual-http").map(String::as_str),
            Some(manual_hash.as_str())
        );
        assert!(
            trusted_plugin["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "manual-http")
        );

        let response = client
            .post(format!("{base}/v2/plugins/project-http/remove"))
            .bearer_auth(&owner)
            .json(&json!({
                "scope": "project",
                "workspace": workspace_text
            }))
            .send()
            .await
            .expect("remove project plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let removed: serde_json::Value = response.json().await.expect("project remove JSON");
        assert_eq!(removed["id"], "project-http");
        assert_eq!(removed["removed"], true);
        assert_eq!(removed["scope"], "project");
        assert!(!workspace.join(".vanora/plugins/project-http").exists());
        let trusted = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert!(!trusted.contains_key("project-http"));

        server.abort();
        let _ = server.await;
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn project_plugin_trust_route_can_revoke_single_trust() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let (base, server) = start_http_server(state.clone()).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client");
        let owner = state.owner_token.to_string();
        let workspace = resolve_workspace(&test.workspace).expect("resolve workspace");
        let workspace_text = workspace.to_string_lossy().into_owned();
        let settings_path = state.sessions.user_config_dir().join("settings.json");

        let alpha_dir = workspace.join(".vanora/plugins/alpha");
        write_test_plugin(&alpha_dir, "alpha", "0.1.0", json!({"tools": []}));
        let alpha_hash =
            crate::runtime::plugins::compute_tree_sha256(&alpha_dir).expect("hash alpha");

        let response = client
            .post(format!("{base}/v2/plugins/alpha/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": workspace_text}))
            .send()
            .await
            .expect("trust alpha project plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let trusted: serde_json::Value = response.json().await.expect("trust JSON");
        assert_eq!(trusted["id"], "alpha");
        assert_eq!(trusted["trusted"], true);
        assert_eq!(trusted["sha256"].as_str(), Some(alpha_hash.as_str()));
        assert_eq!(trusted["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(trusted["errors"], json!([]));
        let saved = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert_eq!(
            saved.get("alpha").map(String::as_str),
            Some(alpha_hash.as_str())
        );

        let response = client
            .post(format!("{base}/v2/plugins/alpha/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": workspace_text, "trusted": false}))
            .send()
            .await
            .expect("untrust alpha project plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let untrusted: serde_json::Value = response.json().await.expect("untrust JSON");
        assert_eq!(untrusted["id"], "alpha");
        assert_eq!(untrusted["trusted"], false);
        assert_eq!(untrusted["sha256"].as_str(), Some(alpha_hash.as_str()));
        assert_eq!(untrusted["workspace"], workspace_text);
        assert_eq!(untrusted["protocolVersion"], PROTOCOL_VERSION);
        assert!(
            !untrusted["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "alpha"),
            "revoked project plugin must not remain loaded"
        );
        assert!(
            !untrusted["errors"]
                .as_array()
                .expect("errors array")
                .is_empty(),
            "revoked project plugin must report trust required on reload"
        );
        let saved = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert!(!saved.contains_key("alpha"));

        let response = client
            .post(format!("{base}/v2/plugins/alpha/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": workspace_text, "trusted": true}))
            .send()
            .await
            .expect("re-trust alpha project plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let retrusted: serde_json::Value = response.json().await.expect("re-trust JSON");
        assert_eq!(retrusted["id"], "alpha");
        assert_eq!(retrusted["trusted"], true);
        assert_eq!(retrusted["sha256"].as_str(), Some(alpha_hash.as_str()));
        assert_eq!(retrusted["workspace"], workspace_text);
        assert_eq!(retrusted["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(retrusted["errors"], json!([]));
        assert!(
            retrusted["plugins"]
                .as_array()
                .expect("plugins array")
                .iter()
                .any(|plugin| plugin["id"] == "alpha"),
            "re-trusting a revoked project plugin must restore it"
        );
        let saved = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert_eq!(
            saved.get("alpha").map(String::as_str),
            Some(alpha_hash.as_str())
        );

        let alias_dir = workspace.join(".vanora/plugins/alias-dir");
        write_test_plugin(&alias_dir, "alias-manifest", "0.1.0", json!({"tools": []}));
        let response = client
            .post(format!("{base}/v2/plugins/alias-dir/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": workspace_text}))
            .send()
            .await
            .expect("trust aliased project plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let trusted: serde_json::Value = response.json().await.expect("trust JSON");
        assert_eq!(trusted["id"], "alias-manifest");
        assert_eq!(trusted["trusted"], true);
        let saved = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert!(saved.contains_key("alias-manifest"));

        let response = client
            .post(format!("{base}/v2/plugins/alias-dir/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": workspace_text, "trusted": false}))
            .send()
            .await
            .expect("untrust aliased project plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let untrusted: serde_json::Value = response.json().await.expect("untrust JSON");
        assert_eq!(untrusted["id"], "alias-manifest");
        assert_eq!(untrusted["trusted"], false);
        let saved = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert!(!saved.contains_key("alias-manifest"));
        assert!(!saved.contains_key("alias-dir"));

        let response = client
            .post(format!("{base}/v2/plugins/missing-plugin/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": workspace_text, "trusted": false}))
            .send()
            .await
            .expect("untrust missing project plugin");
        assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;

        server.abort();
        let _ = server.await;
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn bulk_project_plugin_trust_route_trusts_and_untrusts_all_plugins() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let (base, server) = start_http_server(state.clone()).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client");
        let owner = state.owner_token.to_string();
        let workspace = resolve_workspace(&test.workspace).expect("resolve workspace");
        let workspace_text = workspace.to_string_lossy().into_owned();
        let settings_path = state.sessions.user_config_dir().join("settings.json");

        let alpha_dir = workspace.join(".vanora/plugins/alpha");
        write_test_plugin(&alpha_dir, "alpha", "0.1.0", json!({"tools": []}));
        let beta_dir = workspace.join(".vanora/plugins/beta");
        write_test_plugin(&beta_dir, "beta", "0.1.0", json!({"tools": []}));
        let alpha_hash =
            crate::runtime::plugins::compute_tree_sha256(&alpha_dir).expect("hash alpha");
        let beta_hash = crate::runtime::plugins::compute_tree_sha256(&beta_dir).expect("hash beta");
        fs::create_dir_all(settings_path.parent().expect("settings parent"))
            .expect("create settings dir");
        fs::write(
            &settings_path,
            serde_json::to_vec(&json!({
                "trustedPlugins": {"other-plugin": "sha256:other"}
            }))
            .expect("serialize settings"),
        )
        .expect("write settings");

        let response = client
            .post(format!("{base}/v2/plugins/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": workspace_text}))
            .send()
            .await
            .expect("bulk trust project plugins");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let trusted: serde_json::Value = response.json().await.expect("bulk trust JSON");
        assert_eq!(trusted["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(trusted["trusted"], true);
        assert_eq!(trusted["errors"], json!([]));
        let updated = trusted["updated"].as_array().expect("updated array");
        assert_eq!(updated.len(), 2);
        assert_eq!(updated[0]["id"], "alpha");
        assert_eq!(updated[0]["trusted"], true);
        assert_eq!(updated[0]["sha256"].as_str(), Some(alpha_hash.as_str()));
        assert_eq!(updated[0]["workspace"], workspace_text);
        assert_eq!(updated[1]["id"], "beta");
        assert_eq!(updated[1]["trusted"], true);
        assert_eq!(updated[1]["sha256"].as_str(), Some(beta_hash.as_str()));
        assert!(trusted["plugins"].is_array());
        let saved = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert_eq!(
            saved.get("alpha").map(String::as_str),
            Some(alpha_hash.as_str())
        );
        assert_eq!(
            saved.get("beta").map(String::as_str),
            Some(beta_hash.as_str())
        );
        assert_eq!(
            saved.get("other-plugin").map(String::as_str),
            Some("sha256:other")
        );

        let response = client
            .post(format!("{base}/v2/plugins/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": workspace_text, "trusted": false}))
            .send()
            .await
            .expect("bulk untrust project plugins");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let untrusted: serde_json::Value = response.json().await.expect("bulk untrust JSON");
        assert_eq!(untrusted["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(untrusted["trusted"], false);
        assert!(untrusted["errors"].is_array());
        assert!(untrusted["plugins"].is_array());
        let updated = untrusted["updated"].as_array().expect("updated array");
        assert_eq!(updated.len(), 2);
        assert!(updated.iter().all(|plugin| plugin["trusted"] == false));
        let saved = crate::runtime::plugins::trusted_plugin_hashes(&settings_path)
            .expect("read trusted hashes");
        assert!(!saved.contains_key("alpha"));
        assert!(!saved.contains_key("beta"));
        assert_eq!(
            saved.get("other-plugin").map(String::as_str),
            Some("sha256:other")
        );

        let empty_workspace = test.workspace.join("empty-workspace");
        fs::create_dir_all(&empty_workspace).expect("create empty workspace");
        let empty_text = empty_workspace
            .canonicalize()
            .expect("canonical empty workspace")
            .to_string_lossy()
            .into_owned();
        let response = client
            .post(format!("{base}/v2/plugins/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": empty_text}))
            .send()
            .await
            .expect("bulk trust empty workspace");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let empty_trusted: serde_json::Value = response.json().await.expect("empty trust JSON");
        assert_eq!(empty_trusted["trusted"], true);
        assert_eq!(empty_trusted["updated"], json!([]));

        let response = client
            .post(format!("{base}/v2/plugins/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": empty_text, "trusted": false}))
            .send()
            .await
            .expect("bulk untrust empty workspace");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let empty_untrusted: serde_json::Value = response.json().await.expect("empty untrust JSON");
        assert_eq!(empty_untrusted["trusted"], false);
        assert_eq!(empty_untrusted["updated"], json!([]));

        let response = client
            .post(format!("{base}/v2/plugins/trust"))
            .json(&json!({"workspace": workspace_text}))
            .send()
            .await
            .expect("unauthorized bulk trust");
        assert_http_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;

        let response = client
            .post(format!("{base}/v2/plugins/trust"))
            .bearer_auth(&owner)
            .json(&json!({"workspace": "relative/workspace"}))
            .send()
            .await
            .expect("bulk trust relative workspace");
        assert_http_error(
            response,
            StatusCode::BAD_REQUEST,
            "plugin_workspace_invalid",
        )
        .await;

        server.abort();
        let _ = server.await;
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    #[tokio::test]
    async fn enable_disable_routes_persist_scoped_lock_updates_and_report_missing_plugins() {
        let test = package_test_state().await;
        let state = test.state.clone();
        let (base, server) = start_http_server(state.clone()).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client");
        let owner = state.owner_token.to_string();
        let user_dir = state.sessions.user_config_dir().to_path_buf();
        let workspace = resolve_workspace(&test.workspace).expect("resolve workspace");
        let workspace_text = workspace.to_string_lossy().into_owned();
        let project_lock_dir = workspace.join(".vanora");

        let global_source = test.workspace.join("source-global-toggle-http");
        write_test_plugin(
            &global_source,
            "global-toggle-http",
            "0.1.0",
            json!({"tools": []}),
        );
        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .json(&json!({"source": global_source.to_string_lossy()}))
            .send()
            .await
            .expect("install global plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        assert!(
            read_plugins_lock(&user_dir)
                .expect("read global lock")
                .plugins
                .get("global-toggle-http")
                .expect("global lock entry")
                .enabled
        );

        let response = client
            .post(format!("{base}/v2/plugins/global-toggle-http/disable"))
            .bearer_auth(&owner)
            .json(&json!({"scope": "global"}))
            .send()
            .await
            .expect("disable global plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let disabled: serde_json::Value = response.json().await.expect("disable JSON");
        assert_eq!(disabled["id"], "global-toggle-http");
        assert_eq!(disabled["enabled"], false);
        assert_eq!(disabled["plugin"]["enabled"], false);
        assert!(
            !read_plugins_lock(&user_dir)
                .expect("read global lock")
                .plugins
                .get("global-toggle-http")
                .expect("global lock entry")
                .enabled
        );

        let response = client
            .post(format!("{base}/v2/plugins/global-toggle-http/enable"))
            .bearer_auth(&owner)
            .json(&json!({"scope": "global"}))
            .send()
            .await
            .expect("enable global plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let enabled: serde_json::Value = response.json().await.expect("enable JSON");
        assert_eq!(enabled["id"], "global-toggle-http");
        assert_eq!(enabled["enabled"], true);
        assert_eq!(enabled["plugin"]["enabled"], true);
        assert!(
            read_plugins_lock(&user_dir)
                .expect("read global lock")
                .plugins
                .get("global-toggle-http")
                .expect("global lock entry")
                .enabled
        );

        let project_source = test.workspace.join("source-project-toggle-http");
        write_test_plugin(
            &project_source,
            "project-toggle-http",
            "0.1.0",
            json!({"tools": []}),
        );
        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .json(&json!({
                "source": project_source.to_string_lossy(),
                "scope": "project",
                "workspace": workspace_text
            }))
            .send()
            .await
            .expect("install project plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        assert!(
            read_plugins_lock(&project_lock_dir)
                .expect("read project lock")
                .plugins
                .get("project-toggle-http")
                .expect("project lock entry")
                .enabled
        );

        let response = client
            .post(format!("{base}/v2/plugins/project-toggle-http/disable"))
            .bearer_auth(&owner)
            .json(&json!({"scope": "project", "workspace": workspace_text}))
            .send()
            .await
            .expect("disable project plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let disabled: serde_json::Value = response.json().await.expect("project disable JSON");
        assert_eq!(disabled["id"], "project-toggle-http");
        assert_eq!(disabled["enabled"], false);
        assert_eq!(disabled["plugin"]["enabled"], false);
        assert!(
            !read_plugins_lock(&project_lock_dir)
                .expect("read project lock")
                .plugins
                .get("project-toggle-http")
                .expect("project lock entry")
                .enabled
        );
        assert!(
            read_plugins_lock(&user_dir)
                .expect("read global lock")
                .plugins
                .get("global-toggle-http")
                .expect("global lock entry")
                .enabled,
            "project disable must not change global lock"
        );
        assert!(
            !read_plugins_lock(&user_dir)
                .expect("read global lock")
                .plugins
                .contains_key("project-toggle-http")
        );

        let response = client
            .post(format!("{base}/v2/plugins/project-toggle-http/enable"))
            .bearer_auth(&owner)
            .json(&json!({"scope": "project", "workspace": workspace_text}))
            .send()
            .await
            .expect("enable project plugin");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let enabled: serde_json::Value = response.json().await.expect("project enable JSON");
        assert_eq!(enabled["id"], "project-toggle-http");
        assert_eq!(enabled["enabled"], true);
        assert!(
            read_plugins_lock(&project_lock_dir)
                .expect("read project lock")
                .plugins
                .get("project-toggle-http")
                .expect("project lock entry")
                .enabled
        );

        let response = client
            .post(format!("{base}/v2/plugins/missing-toggle/enable"))
            .bearer_auth(&owner)
            .json(&json!({}))
            .send()
            .await
            .expect("enable missing global plugin");
        assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;

        let response = client
            .post(format!("{base}/v2/plugins/missing-toggle/disable"))
            .bearer_auth(&owner)
            .json(&json!({"scope": "project", "workspace": workspace_text}))
            .send()
            .await
            .expect("disable missing project plugin");
        assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;

        let response = client
            .post(format!("{base}/v2/plugins/global-toggle-http/disable"))
            .bearer_auth(&owner)
            .json(&json!({"scope": "project", "workspace": workspace_text}))
            .send()
            .await
            .expect("disable global plugin in project scope");
        assert_http_error(response, StatusCode::NOT_FOUND, "plugin_not_found").await;
        assert!(
            read_plugins_lock(&user_dir)
                .expect("read global lock")
                .plugins
                .get("global-toggle-http")
                .expect("global lock entry")
                .enabled,
            "missing scoped plugin must not change the global lock"
        );

        let response = client
            .post(format!("{base}/v2/plugins/global-toggle-http/disable"))
            .bearer_auth(&owner)
            .json(&json!({"scope": "project", "workspace": "relative/workspace"}))
            .send()
            .await
            .expect("disable with relative workspace");
        assert_http_error(
            response,
            StatusCode::BAD_REQUEST,
            "plugin_workspace_invalid",
        )
        .await;
        assert!(
            read_plugins_lock(&user_dir)
                .expect("read global lock")
                .plugins
                .get("global-toggle-http")
                .expect("global lock entry")
                .enabled,
            "invalid workspace must not change the global lock"
        );

        // A plugin of another project, with the ID of the user's plugin.
        let elsewhere = test._directory.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).expect("create another workspace");
        let elsewhere = resolve_workspace(&elsewhere).expect("resolve another workspace");
        let response = client
            .post(format!("{base}/v2/plugins/install"))
            .bearer_auth(&owner)
            .json(&json!({
                "source": global_source.to_string_lossy(),
                "scope": "project",
                "workspace": elsewhere.to_string_lossy()
            }))
            .send()
            .await
            .expect("install in another workspace");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let response = client
            .post(format!("{base}/v2/plugins/global-toggle-http/disable"))
            .bearer_auth(&owner)
            .json(&json!({"scope": "project", "workspace": elsewhere.to_string_lossy()}))
            .send()
            .await
            .expect("disable in another workspace");
        assert_eq!(response.status().as_u16(), StatusCode::OK.as_u16());
        let disabled: serde_json::Value = response.json().await.expect("other disable JSON");
        assert_eq!(disabled["plugin"]["id"], "global-toggle-http");
        assert_eq!(disabled["plugin"]["version"], "0.1.0");
        assert_eq!(disabled["plugin"]["enabled"], false);
        assert!(
            !read_plugins_lock(&elsewhere.join(".vanora"))
                .expect("read the lock of the other workspace")
                .plugins["global-toggle-http"]
                .enabled
        );
        let running = state.sessions.plugins().unit_summaries();
        assert!(
            running
                .iter()
                .any(|unit| unit.id == "global-toggle-http" && unit.enabled),
            "the user's plugin must keep running: {running:?}"
        );

        server.abort();
        let _ = server.await;
        state
            .sessions
            .shutdown_workers()
            .await
            .expect("shutdown workers");
    }

    fn assert_eq_status(left: reqwest::StatusCode, right: StatusCode) {
        assert_eq!(left.as_u16(), right.as_u16());
    }
}
