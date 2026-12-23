//! Owner-only read and patch routes for the Core host's user settings.

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::PROTOCOL_VERSION;
use crate::runtime::{
    VanoraSettings, patch_user_settings_at, read_settings_value_at, settings_revision_at,
};
use crate::server::access::{AuthenticatedPrincipal, authenticate_host};
use crate::server::http::session_http_error_response;
use crate::server::{ServerState, SessionHttpError};

#[derive(Default, Deserialize)]
pub(crate) struct SettingsQuery {
    workspace: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SettingsPatchRequest {
    #[serde(default)]
    expected_revision: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    workspace: Option<String>,
    patch: Value,
}

pub(crate) async fn get_settings(
    State(state): State<ServerState>,
    Query(query): Query<SettingsQuery>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    authorize_owner(&state, &headers)?;
    let path = state.sessions.user_config_dir().join("settings.json");
    let trust_store = state.sessions.workspace_trust_store();
    let workspace_arg = query.workspace;
    let loaded = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let user = read_settings_value_at(&path)?;
        let revision = settings_revision_at(&path)?;
        let (project, sources, workspace) = if let Some(raw) = workspace_arg {
            let requested = std::path::PathBuf::from(raw);
            let trust = trust_store.status(&requested)?;
            let trusted = trust.allows_project_resources();
            let workspace = trust.workspace;
            let project_path = workspace.join(".vanora").join("settings.json");
            let project = if trusted && project_path.is_file() {
                read_settings_value_at(&project_path)?
            } else {
                json!({})
            };
            let mut sources = serde_json::Map::new();
            collect_project_sources(&project, "", &mut sources);
            (project, Value::Object(sources), Some(workspace))
        } else {
            (json!({}), json!({}), None)
        };
        let values = merge_json_values(&user, &project);
        Ok((values, user, project, sources, workspace, revision))
    })
    .await;
    let (values, user, project, sources, workspace, revision) = match loaded {
        Ok(Ok(loaded)) => loaded,
        Ok(Err(error)) => {
            eprintln!("vanora: read settings: {error:#}");
            return Ok(session_http_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "settings_read_failed",
                "The Core settings file could not be read",
                false,
            ));
        }
        Err(_) => {
            return Ok(session_http_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "settings_read_failed",
                "The Core settings read task failed",
                false,
            ));
        }
    };
    let mut response = json!({
        "protocolVersion": PROTOCOL_VERSION,
        "scope": "user",
        "revision": revision,
        "values": values,
        "user": user,
        "project": project,
        "sources": sources,
    });
    if let Some(workspace) = workspace {
        response["workspace"] = json!(workspace.to_string_lossy());
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(response)).into_response())
}

fn merge_json_values(base: &Value, overlay: &Value) -> Value {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            let mut merged = base.clone();
            for (key, value) in overlay {
                let next = match merged.get(key) {
                    Some(existing) if existing.is_object() && value.is_object() => {
                        merge_json_values(existing, value)
                    }
                    _ => value.clone(),
                };
                merged.insert(key.clone(), next);
            }
            Value::Object(merged)
        }
        _ => overlay.clone(),
    }
}

fn collect_project_sources(
    value: &Value,
    prefix: &str,
    sources: &mut serde_json::Map<String, Value>,
) {
    if let Some(object) = value.as_object() {
        for (key, child) in object {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            sources.insert(path.clone(), json!("project"));
            if child.is_object() {
                collect_project_sources(child, &path, sources);
            }
        }
    }
}

pub(crate) async fn patch_settings(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(request): Json<SettingsPatchRequest>,
) -> Result<Response, SessionHttpError> {
    authorize_owner(&state, &headers)?;
    let scope = request.scope.as_deref().unwrap_or("user").to_owned();
    if scope != "user" && scope != "project" {
        return Ok(session_http_error_response(
            StatusCode::BAD_REQUEST,
            "settings_scope_unsupported",
            "Only user and trusted project settings can be patched through this route",
            false,
        ));
    }
    let (path, workspace) = if scope == "project" {
        let Some(raw) = request.workspace.as_deref() else {
            return Ok(session_http_error_response(
                StatusCode::BAD_REQUEST,
                "settings_workspace_required",
                "Project settings patches require a workspace path",
                false,
            ));
        };
        let requested = std::path::PathBuf::from(raw);
        let trust = state
            .sessions
            .workspace_trust_store()
            .status(&requested)
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        if !trust.allows_project_resources() {
            return Ok(session_http_error_response(
                StatusCode::FORBIDDEN,
                "settings_project_untrusted",
                "Trust the workspace before editing project settings",
                false,
            ));
        }
        let path = trust.workspace.join(".vanora").join("settings.json");
        (path, Some(trust.workspace))
    } else {
        (state.sessions.user_config_dir().join("settings.json"), None)
    };
    let expected = request.expected_revision;
    let patch = request.patch;
    let user_scope = workspace.is_none();
    let result = tokio::task::spawn_blocking(move || {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let saved = patch_user_settings_at(&path, &patch, expected.as_deref())?;
        // The script worker pools belong to the whole Core, so their limits apply at once.
        if user_scope && let Some(directory) = path.parent() {
            VanoraSettings::read_for_user(directory).apply_worker_limits();
        }
        anyhow::Ok(saved)
    })
    .await;
    let result = match result {
        Ok(result) => result,
        Err(_) => {
            return Ok(session_http_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "settings_write_failed",
                "The Core settings write task failed",
                false,
            ));
        }
    };
    match result {
        Ok((revision, values)) => {
            let mut response = json!({
                "protocolVersion": PROTOCOL_VERSION,
                "scope": scope,
                "revision": revision,
                "values": values,
                "appliesTo": if scope == "project" { "project_sessions" } else { "new_sessions" },
            });
            if let Some(workspace) = workspace {
                response["workspace"] = json!(workspace.to_string_lossy());
            }
            Ok(([(header::CACHE_CONTROL, "no-store")], Json(response)).into_response())
        }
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
                || message.contains("outside the workspace")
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
                Ok(session_http_error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "settings_write_failed",
                    "The Core settings file could not be written",
                    false,
                ))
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
        let response = get_settings(
            State(state.clone()),
            Query(SettingsQuery::default()),
            headers.clone(),
        )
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
                workspace: None,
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
                workspace: None,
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

    #[tokio::test]
    async fn settings_errors_are_structured_for_corrupt_and_unwritable_files() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = crate::server::sessions::test_config::test_config(
            &workspace,
            "gpt-4o-mini",
            ThinkingSelection::Unspecified,
        );
        config.agent_user_dir = directory.path().join("user/agents");
        let sessions =
            crate::server::SessionManager::new(SessionStore::project(&workspace), config);
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &workspace.join("grants.sqlite"),
        )
        .unwrap();
        let headers = owner_headers(&state.owner_token);
        let settings_path = state.sessions.user_config_dir().join("settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(&settings_path, "{not valid json").unwrap();
        let response = get_settings(
            State(state.clone()),
            Query(SettingsQuery::default()),
            headers.clone(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "settings_read_failed");
        assert_eq!(error["error"]["retryable"], false);

        std::fs::remove_file(&settings_path).unwrap();
        std::fs::create_dir_all(&settings_path).unwrap();
        let response = patch_settings(
            State(state.clone()),
            headers,
            Json(SettingsPatchRequest {
                expected_revision: None,
                scope: Some("user".to_owned()),
                workspace: None,
                patch: json!({"images": {"autoResize": false}}),
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "settings_write_failed");
        assert_eq!(error["error"]["retryable"], false);
        sessions.shutdown_workers().await.unwrap();
    }
    #[tokio::test]
    async fn settings_read_reports_project_overrides_and_sources_when_trusted() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("project");
        std::fs::create_dir_all(workspace.join(".vanora")).unwrap();
        std::fs::write(
            workspace.join(".vanora/settings.json"),
            r#"{"images":{"autoResize":false},"defaultModel":"project-model"}"#,
        )
        .unwrap();
        let mut config = crate::server::sessions::test_config::test_config(
            &workspace,
            "gpt-4o-mini",
            ThinkingSelection::Unspecified,
        );
        config.agent_user_dir = directory.path().join("user/agents");
        let sessions =
            crate::server::SessionManager::new(SessionStore::project(&workspace), config);
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &workspace.join("grants.sqlite"),
        )
        .unwrap();
        let headers = owner_headers(&state.owner_token);
        let canonical = workspace.canonicalize().unwrap();
        let response = get_settings(
            State(state.clone()),
            Query(SettingsQuery {
                workspace: Some(canonical.to_string_lossy().into_owned()),
            }),
            headers.clone(),
        )
        .await
        .unwrap();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["values"], json!({}));

        state
            .sessions
            .workspace_trust_store()
            .set(&canonical, true)
            .unwrap();
        let response = get_settings(
            State(state.clone()),
            Query(SettingsQuery {
                workspace: Some(canonical.to_string_lossy().into_owned()),
            }),
            headers.clone(),
        )
        .await
        .unwrap();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["project"]["images"]["autoResize"], false);
        assert_eq!(value["values"]["defaultModel"], "project-model");
        assert_eq!(value["sources"]["images.autoResize"], "project");
        assert_eq!(value["sources"]["defaultModel"], "project");

        let response = patch_settings(
            State(state.clone()),
            headers.clone(),
            Json(SettingsPatchRequest {
                expected_revision: None,
                scope: Some("project".to_owned()),
                workspace: Some(canonical.to_string_lossy().into_owned()),
                patch: json!({"defaultModel": "patched-project-model"}),
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let saved: Value = serde_json::from_str(
            &std::fs::read_to_string(workspace.join(".vanora/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["defaultModel"], "patched-project-model");

        state
            .sessions
            .workspace_trust_store()
            .set(&canonical, false)
            .unwrap();
        let response = patch_settings(
            State(state),
            headers,
            Json(SettingsPatchRequest {
                expected_revision: None,
                scope: Some("project".to_owned()),
                workspace: Some(canonical.to_string_lossy().into_owned()),
                patch: json!({"defaultModel": "untrusted"}),
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "settings_project_untrusted");
        sessions.shutdown_workers().await.unwrap();
    }
}
