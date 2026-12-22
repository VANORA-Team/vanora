//! Owner-only managed browser controls for a shared session.

#![allow(clippy::result_large_err)]

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::{
    PROTOCOL_VERSION,
    browser_use::{Engine, LaunchOptions},
};
use crate::runtime::BrowserStatus;
use crate::server::access::{AuthenticatedPrincipal, authenticate_host};
use crate::server::http::{attach_http_session, session_http_error_response};
use crate::server::{ServerState, SessionHttpError};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BrowserRequest {
    action: String,
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    headless: Option<bool>,
    #[serde(default)]
    browser_path: Option<String>,
    #[serde(default)]
    driver_path: Option<String>,
}

fn browser_status_json(status: BrowserStatus) -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "running": status.running,
        "engine": status.engine.map(Engine::as_str),
        "headless": status.headless,
        "version": status.version,
    })
}

fn parse_engine(raw: Option<&str>) -> Result<Engine, Response> {
    match raw
        .unwrap_or("chromium")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "chromium" | "chrome" => Ok(Engine::Chromium),
        "firefox" => Ok(Engine::Firefox),
        _ => Err(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "browser_engine_invalid",
            "engine must be `chromium` or `firefox`",
            false,
        )),
    }
}

async fn authorize_local_owner(
    state: &ServerState,
    headers: &HeaderMap,
) -> Result<AuthenticatedPrincipal, SessionHttpError> {
    let principal = authenticate_host(headers, state)?;
    if !matches!(principal, AuthenticatedPrincipal::Owner) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    Ok(principal)
}

pub(crate) async fn control(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<BrowserRequest>,
) -> Result<Response, SessionHttpError> {
    let principal = authorize_local_owner(&state, &headers).await?;
    let session = attach_http_session(&state, &principal, &raw_session_id).await?;
    let browser = session.browser.clone();
    match request.action.trim().to_ascii_lowercase().as_str() {
        "status" => {
            let status = browser.status().await;
            Ok((
                [(header::CACHE_CONTROL, "no-store")],
                Json(browser_status_json(status)),
            )
                .into_response())
        }
        "start" => {
            let engine = match parse_engine(request.engine.as_deref()) {
                Ok(engine) => engine,
                Err(response) => return Ok(response),
            };
            let options = LaunchOptions {
                engine,
                headless: request.headless.unwrap_or(true),
                browser_path: request
                    .browser_path
                    .filter(|path| !path.trim().is_empty())
                    .map(Into::into),
                driver_path: request
                    .driver_path
                    .filter(|path| !path.trim().is_empty())
                    .map(Into::into),
            };
            match browser.start(options).await {
                Ok(status) => Ok((
                    [(header::CACHE_CONTROL, "no-store")],
                    Json(browser_status_json(status)),
                )
                    .into_response()),
                Err(error) => Ok(session_http_error_response(
                    StatusCode::BAD_REQUEST,
                    "browser_start_failed",
                    &error.message,
                    false,
                )),
            }
        }
        "stop" => match browser.stop().await {
            Ok(()) => Ok((
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "stopped": true,
                })),
            )
                .into_response()),
            Err(error) => Ok(session_http_error_response(
                StatusCode::BAD_REQUEST,
                "browser_stop_failed",
                &error.message,
                false,
            )),
        },
        other => Ok(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "browser_action_invalid",
            &format!("Unknown browser action {other:?}; expected status, start, or stop"),
            false,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_browser_engines() {
        assert_eq!(parse_engine(None).unwrap(), Engine::Chromium);
        assert_eq!(parse_engine(Some(" firefox ")).unwrap(), Engine::Firefox);
        assert!(parse_engine(Some("webkit")).is_err());
    }
}
