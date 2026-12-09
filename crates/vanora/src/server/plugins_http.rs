//! Authenticated owner plugin management routes and inbound plugin webhook router.

use std::env;

use crate::protocol::PROTOCOL_VERSION;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde_json::json;

use crate::runtime::plugins::{PluginError, PluginErrorCode, WebhookRequest};

use crate::server::{
    access::{authorize, bearer, constant_time_equal},
    http::{ServerState, session_http_error_response},
};

/// Maximum request body size (`1 MiB`) accepted by `/v2/plugins/{id}/webhook`.
pub(crate) const MAX_WEBHOOK_BODY_BYTES: usize = 1024 * 1024;

const WEBHOOK_SECRET_HEADER: &str = "x-vanora-plugin-secret";

pub(crate) fn routes(router: Router<ServerState>) -> Router<ServerState> {
    router
        .route("/v2/plugins", get(list_plugins))
        .route("/v2/plugins/reload", post(reload_plugins))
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
    let errors = state.sessions.reload_plugins().await;
    let summaries = state.sessions.plugins().unit_summaries();
    let error_messages: Vec<String> = errors.into_iter().map(|err| err.to_string()).collect();
    Ok(Json(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "plugins": summaries,
        "errors": error_messages,
    })))
}

async fn enable_plugin(
    State(state): State<ServerState>,
    Path(plugin_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    set_enabled_route(&state, &headers, &plugin_id, true).await
}

async fn disable_plugin(
    State(state): State<ServerState>,
    Path(plugin_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    set_enabled_route(&state, &headers, &plugin_id, false).await
}

async fn set_enabled_route(
    state: &ServerState,
    headers: &HeaderMap,
    plugin_id: &str,
    enabled: bool,
) -> Result<Response, StatusCode> {
    authorize(headers, &state.owner_token)?;
    validate_route_plugin_id(plugin_id)?;

    let manager = state.sessions.plugins();
    if let Err(error) = manager.set_plugin_enabled(plugin_id, enabled).await {
        return Ok(plugin_error_response(error));
    }

    let summaries = manager.unit_summaries();
    let Some(summary) = summaries.iter().find(|unit| unit.id == plugin_id).cloned() else {
        return Err(StatusCode::NOT_FOUND);
    };

    let mut body = serde_json::to_value(&summary).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(obj) = body.as_object_mut() {
        obj.insert("protocolVersion".to_owned(), json!(PROTOCOL_VERSION));
        obj.insert(
            "plugin".to_owned(),
            serde_json::to_value(&summary).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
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

    #[test]
    fn webhook_secret_env_name_sanitizes_plugin_ids() {
        assert_eq!(
            webhook_secret_env_name("demo-plug"),
            "VANORA_PLUGIN_WEBHOOK_SECRET_DEMO_PLUG"
        );
        assert_eq!(
            webhook_secret_env_name("github.events_v2"),
            "VANORA_PLUGIN_WEBHOOK_SECRET_GITHUB_EVENTS_V2"
        );
    }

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
}
