//! Host-authorized subagent role catalog route.

use std::path::PathBuf;

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;

use crate::protocol::PROTOCOL_VERSION;
use crate::runtime::{AgentScope, VanoraSettings, subagents::build_subagent_catalog};
use crate::server::access::authenticate_host;
use crate::server::{ServerState, SessionHttpError};

#[derive(Deserialize)]
pub(crate) struct SubagentsQuery {
    workspace: Option<String>,
}

pub(crate) async fn get_subagents(
    State(state): State<ServerState>,
    Query(query): Query<SubagentsQuery>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    authenticate_host(&headers, &state)?;
    let sessions = state.sessions;
    let requested = match query.workspace {
        Some(workspace) => PathBuf::from(workspace),
        None => sessions.default_workspace().to_path_buf(),
    };
    if !requested.is_absolute() {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let (workspace, catalog, scope) = tokio::task::spawn_blocking(
        move || -> Result<(PathBuf, crate::protocol::SubagentsCatalog, &'static str), StatusCode> {
            let trust = sessions
                .workspace_trust_store()
                .status(&requested)
                .map_err(workspace_status_error)?;
            let workspace_trusted = trust.allows_project_resources();
            let workspace = trust.workspace;
            let user_config_dir = sessions.user_config_dir().to_path_buf();
            let user_dir = user_config_dir.join("agents");
            let project_dir = workspace.join(".vanora/agents");
            let settings = if workspace_trusted {
                VanoraSettings::read_for_workspace(&workspace, &user_config_dir)
            } else {
                VanoraSettings::read_for_user(&user_config_dir)
            };
            let plugin_paths = sessions
                .plugins()
                .subagent_paths()
                .into_iter()
                .map(|(_, path)| path)
                .collect::<Vec<_>>();
            let (scope, scope_name) = if workspace_trusted {
                (AgentScope::Both, "both")
            } else {
                (AgentScope::User, "user")
            };
            let catalog = build_subagent_catalog(
                &user_dir,
                &project_dir,
                scope,
                &plugin_paths,
                &settings.subagents,
                None,
                None,
                workspace_trusted,
            )
            .map_err(|error| {
                eprintln!(
                    "vanora: list subagents for {}: {error:#}",
                    workspace.display()
                );
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
            Ok((workspace, catalog, scope_name))
        },
    )
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    let workspace = workspace.to_str().ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
    let mut value = serde_json::to_value(catalog).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(object) = value.as_object_mut() {
        object.insert("protocolVersion".to_owned(), json!(PROTOCOL_VERSION));
        object.insert("workspace".to_owned(), json!(workspace));
        object.insert("scope".to_owned(), json!(scope));
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response())
}

fn workspace_status_error(error: anyhow::Error) -> StatusCode {
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return match io.kind() {
            std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            std::io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
            std::io::ErrorKind::InvalidInput | std::io::ErrorKind::NotADirectory => {
                StatusCode::BAD_REQUEST
            }
            _ => internal_status_error(error),
        };
    }
    let message = format!("{error:#}");
    if message.contains("is not a directory") || message.contains("resolve workspace directory") {
        StatusCode::BAD_REQUEST
    } else {
        internal_status_error(error)
    }
}

fn internal_status_error(error: anyhow::Error) -> StatusCode {
    eprintln!("vanora: remote workspace operation: {error:#}");
    StatusCode::INTERNAL_SERVER_ERROR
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

    fn write_role(path: &std::path::Path, name: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!(
                "name = \"{name}\"\ndescription = \"Test role\"\ntools = [\"read\"]\nisolation = \"none\"\n"
            ),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn subagents_use_workspace_trust_for_scope_and_settings() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("project");
        std::fs::create_dir(&workspace).unwrap();
        let user_config = directory.path().join("user");
        let user_dir = user_config.join("agents");
        write_role(&user_dir.join("user-role.toml"), "user-role");
        write_role(
            &workspace.join(".vanora/agents/project-role.toml"),
            "project-role",
        );
        let mut config = crate::server::sessions::test_config::test_config(
            &workspace,
            "gpt-4o-mini",
            ThinkingSelection::Unspecified,
        );
        config.agent_user_dir = user_dir;
        let sessions =
            crate::server::SessionManager::new(SessionStore::project(&workspace), config);
        let state = crate::server::http::lan_state_for_test(
            sessions.clone(),
            &directory.path().join("grants.sqlite"),
        )
        .unwrap();
        let headers = owner_headers(&state.owner_token);
        let workspace_text = workspace
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let untrusted = get_subagents(
            State(state.clone()),
            Query(SubagentsQuery {
                workspace: Some(workspace_text.clone()),
            }),
            headers.clone(),
        )
        .await
        .unwrap();
        assert_eq!(untrusted.status(), StatusCode::OK);
        let body = to_bytes(untrusted.into_body(), usize::MAX).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["workspaceTrusted"], false);
        let ids = value["roles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|role| role["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(ids.contains(&"planner"));
        assert!(ids.contains(&"user-role"));
        assert!(!ids.contains(&"project-role"));

        state
            .sessions
            .workspace_trust_store()
            .set(std::path::Path::new(&workspace_text), true)
            .unwrap();
        let trusted = get_subagents(
            State(state),
            Query(SubagentsQuery {
                workspace: Some(workspace_text),
            }),
            headers,
        )
        .await
        .unwrap();
        assert_eq!(trusted.status(), StatusCode::OK);
        let body = to_bytes(trusted.into_body(), usize::MAX).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["workspaceTrusted"], true);
        let ids = value["roles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|role| role["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(ids.contains(&"project-role"));
        sessions.shutdown_workers().await.unwrap();
    }
}
