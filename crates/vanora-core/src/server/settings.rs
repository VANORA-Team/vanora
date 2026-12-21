//! Owner-only read and patch routes for the Core host's user settings.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::PROTOCOL_VERSION;
use crate::runtime::{patch_user_settings_at, read_settings_value_at, settings_revision_at};
use crate::server::access::{AuthenticatedPrincipal, authenticate_host};
use crate::server::http::session_http_error_response;
use crate::server::{ServerState, SessionHttpError};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SettingsPatchRequest {
    #[serde(default)]
    expected_revision: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    patch: Value,
}

pub(crate) async fn get_settings(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    authorize_owner(&state, &headers)?;
    let path = state.sessions.user_config_dir().join("settings.json");
    let (values, revision) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let values = read_settings_value_at(&path)?;
        let revision = settings_revision_at(&path)?;
        Ok((values, revision))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|error| {
        eprintln!("vanora: read user settings: {error:#}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "scope": "user",
            "revision": revision,
            "values": values,
        })),
    )
        .into_response())
}

pub(crate) async fn patch_settings(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<SettingsPatchRequest>,
) -> Result<Response, SessionHttpError> {
    authorize_owner(&state, &headers)?;
    if let Some(scope) = request.scope.as_deref()
        && scope != "user"
    {
        return Ok(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "settings_scope_unsupported",
            "Only user settings can be patched through this route",
            false,
        ));
    }
    let path = state.sessions.user_config_dir().join("settings.json");
    let expected = request.expected_revision;
    let patch = request.patch;
    let result = tokio::task::spawn_blocking(move || {
        patch_user_settings_at(&path, &patch, expected.as_deref())
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match result {
        Ok((revision, values)) => Ok((
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "scope": "user",
                "revision": revision,
                "values": values,
                "appliesTo": "new_sessions",
            })),
        )
            .into_response()),
        Err(error) => {
            let message = format!("{error:#}");
            if message.contains("settings_revision_conflict") {
                Ok(session_http_error_response(
                    StatusCode::CONFLICT,
                    "settings_revision_conflict",
                    &message,
                    false,
                ))
            } else if message.contains("settings patch")
                || message.contains("settings limit")
                || message.contains("must contain a JSON object")
                || message.contains("parse ")
            {
                Ok(session_http_error_response(
                    StatusCode::BAD_REQUEST,
                    "settings_invalid",
                    &message,
                    false,
                ))
            } else {
                eprintln!("vanora: patch user settings: {message}");
                Ok(StatusCode::INTERNAL_SERVER_ERROR.into_response())
            }
        }
    }
}

fn authorize_owner(state: &ServerState, headers: &HeaderMap) -> Result<(), SessionHttpError> {
    let principal = authenticate_host(headers, state)?;
    if !matches!(principal, AuthenticatedPrincipal::Owner) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{SessionStore, ThinkingSelection};
    use axum::body::to_bytes;
    use axum::http::header;

    fn owner_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn settings_round_trip_and_reject_stale_revisions() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let mut config = crate::server::sessions::test_config::test_config(
            workspace,
            "gpt-4o-mini",
            ThinkingSelection::Unspecified,
        );
        config.agent_user_dir = directory.path().join("user/agents");
        let sessions = crate::server::SessionManager::new(SessionStore::project(workspace), config);
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &workspace.join("grants.sqlite"),
        )
        .unwrap();
        let headers = owner_headers(&state.owner_token);
        let response = get_settings(State(state.clone()), headers.clone())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let revision = value["revision"].as_str().unwrap().to_owned();
        assert_eq!(value["values"], json!({}));

        let response = patch_settings(
            State(state.clone()),
            headers.clone(),
            Json(SettingsPatchRequest {
                expected_revision: Some(revision.clone()),
                scope: Some("user".to_owned()),
                patch: json!({"images": {"autoResize": false}}),
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let updated: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(updated["values"]["images"]["autoResize"], false);
        let new_revision = updated["revision"].as_str().unwrap();
        assert_ne!(new_revision, revision);

        let response = patch_settings(
            State(state.clone()),
            headers,
            Json(SettingsPatchRequest {
                expected_revision: Some(revision),
                scope: None,
                patch: json!({"images": {"autoResize": true}}),
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "settings_revision_conflict");
        sessions.shutdown_workers().await.unwrap();
    }
}
