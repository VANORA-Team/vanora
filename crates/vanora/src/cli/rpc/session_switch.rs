//! Resolves and swaps the active session for a stdio RPC connection.

use std::{path::Path, sync::Arc};

use crate::protocol::{RpcOutputRecord, RpcResponse, SwitchSessionResult};
use crate::runtime::{
    AgentSession, RunConfig, ScopedModel, SessionId, SessionStore, TaskCompletionNotificationMode,
    VanoraSettings,
};
use anyhow::{Context, Result};

use super::{
    QueueUpdateEmitter, effective_thinking_level,
    stdio::{Output, write_failure, write_record, write_response},
    thinking_level_changed_event, write_session_info_changed,
};

/// Runtime inputs needed to rebuild an [`AgentSession`] from a session file.
#[derive(Clone)]
pub(crate) struct SessionSwitchContext {
    pub action_review_mode: Option<crate::runtime::ActionReviewMode>,
    pub config: RunConfig,
    pub plugins: Arc<crate::runtime::plugins::PluginManager>,
    pub task_completion_notification_mode: TaskCompletionNotificationMode,
    pub workspace_resources: crate::runtime::workspace_resources::WorkspaceResourceOptions,
}

pub(super) struct SwitchTarget {
    store: SessionStore,
    id: SessionId,
}

pub(super) struct PendingSwitchSession {
    pub(super) id: Option<String>,
    pub(super) target: SwitchTarget,
}

pub(super) fn resolve_switch_target(session_path: &str) -> Result<SwitchTarget> {
    if session_path.trim().is_empty() {
        anyhow::bail!("sessionPath cannot be empty");
    }
    let requested = Path::new(session_path);
    let path = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        std::env::current_dir()
            .context("resolve sessionPath relative to the working directory")?
            .join(requested)
    };
    if !path.is_file() {
        anyhow::bail!("session file not found: {}", path.display());
    }
    let snapshot = SessionStore::load_path(&path)
        .with_context(|| format!("load Vanora session file {}", path.display()))?;
    let expected_name = format!("{}.jsonl", snapshot.id);
    if path.file_name().and_then(std::ffi::OsStr::to_str) != Some(expected_name.as_str()) {
        anyhow::bail!(
            "session file {} must be named {expected_name}",
            path.display()
        );
    }
    let sessions_dir = path
        .parent()
        .context("session file path has no parent directory")?;
    Ok(SwitchTarget {
        store: SessionStore::from_sessions_dir(sessions_dir),
        id: snapshot.id,
    })
}

async fn prepare_switched_agent(
    context: &SessionSwitchContext,
    target: &SwitchTarget,
    scoped_models: Vec<ScopedModel>,
) -> Result<AgentSession> {
    let snapshot = target
        .store
        .load(target.id)
        .with_context(|| format!("load Vanora session {}", target.id))?;
    let mut config = crate::runtime::restore_session_run_config(&context.config, &snapshot).await?;
    config.scoped_models = scoped_models;
    let workspace = crate::runtime::session_working_directory(&snapshot)
        .unwrap_or_else(|| config.tool_dir.clone());
    let trust = crate::runtime::workspace_trust::WorkspaceTrustStore::new(
        &context.workspace_resources.user_config_dir,
    )
    .status(&workspace)?;
    let workspace_trusted = trust.allows_project_resources();
    let changed_workspace = trust.workspace
        != crate::runtime::workspace_trust::resolve_workspace(&context.config.tool_dir)?;
    let resources = if changed_workspace || config.workspace_trusted != workspace_trusted {
        let resources = context
            .workspace_resources
            .load_with_trust(&trust.workspace, workspace_trusted)
            .await?;
        resources.configure(&mut config);
        Some(resources)
    } else {
        None
    };
    config.tool_dir.clone_from(&trust.workspace);
    config.agent_project_dir = config.tool_dir.join(".vanora/agents");
    let mut agent = AgentSession::resume_with_tool_dir(config, target.store.clone(), target.id)?;
    agent.mark_opened_by_path();
    agent.enable_session_search();
    agent.enable_browser_control();
    agent.set_workspace_resource_options(context.workspace_resources.clone());
    if let Some(resources) = resources {
        resources.install(&mut agent);
    } else {
        // Keep plugin registrations, but rediscover the files they and the workspace provide.
        let user_config_dir = &context.workspace_resources.user_config_dir;
        let settings = if workspace_trusted {
            VanoraSettings::read_for_workspace(&trust.workspace, user_config_dir)
        } else {
            VanoraSettings::read_for_user(user_config_dir)
        };
        agent.set_settings(Arc::new(settings));
        agent.set_plugins(Arc::clone(&context.plugins));
        agent.reload_workspace_resources().await?;
    }
    if let Some(mode) = context.action_review_mode {
        agent.set_action_review_mode(mode);
    }
    Ok(agent)
}

pub(crate) async fn settle_outgoing_session(agent: &mut AgentSession) {
    let queue = agent.queue_handle();
    queue.abort();
    queue.clear_queue();
    queue.wait_for_idle().await;
    let bash_control = agent.bash_control_handle();
    bash_control.abort_bash();
    bash_control.wait_for_idle().await;
    agent.shutdown_plugins().await;
}

pub(super) async fn complete_switch_session(
    agent: &mut AgentSession,
    context: &SessionSwitchContext,
    output: &Output,
    id: Option<String>,
    target: &SwitchTarget,
    cancelled: bool,
    scoped_models: Vec<ScopedModel>,
) -> Result<bool> {
    let new_agent = match prepare_switched_agent(context, target, scoped_models).await {
        Ok(agent) => agent,
        Err(error) => {
            write_failure(output, id, "switch_session", format!("{error:#}"))?;
            return Ok(false);
        }
    };
    let previous_thinking = effective_thinking_level(agent);
    settle_outgoing_session(agent).await;
    *agent = new_agent;
    write_session_info_changed(output, agent.session_name())?;
    let thinking_level = effective_thinking_level(agent);
    if previous_thinking != thinking_level {
        write_record(
            output,
            &RpcOutputRecord::Event(thinking_level_changed_event(thinking_level)),
        )?;
    }
    QueueUpdateEmitter::new(agent.queue_handle()).emit_if_changed(output, true)?;
    write_response(
        output,
        RpcResponse::success(
            id,
            "switch_session",
            Some(serde_json::to_value(SwitchSessionResult { cancelled })?),
        ),
    )?;
    Ok(true)
}

pub(super) async fn respond_switch_session(
    agent: &mut AgentSession,
    context: &SessionSwitchContext,
    output: &Output,
    id: Option<String>,
    session_path: &str,
    scoped_models: Vec<ScopedModel>,
) -> Result<bool> {
    let target = match resolve_switch_target(session_path) {
        Ok(target) => target,
        Err(error) => {
            write_failure(output, id, "switch_session", format!("{error:#}"))?;
            return Ok(false);
        }
    };
    complete_switch_session(agent, context, output, id, &target, false, scoped_models).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::runtime::{CancellationToken, ThinkingSelection};
    use anyhow::bail;
    use serde_json::json;

    use super::super::lock;

    fn switch_fixture(
        directory: &Path,
        captured: Arc<Mutex<Option<serde_json::Value>>>,
    ) -> Result<(SessionSwitchContext, SwitchTarget)> {
        use crate::runtime::{
            ProviderApi, ProviderRequestOptions, SessionMetadata,
            workspace_resources::WorkspaceResourceOptions,
        };

        let workspace = directory.join("workspace");
        let project = workspace.join(".vanora");
        let user = directory.join("user");
        std::fs::create_dir_all(&project)?;
        let store = SessionStore::from_data_dir(directory.join("data"));
        let snapshot = store.create(SessionMetadata::new(json!({ "cwd": workspace })))?;
        let target = SwitchTarget {
            store,
            id: snapshot.id,
        };
        let context = SessionSwitchContext {
            action_review_mode: None,
            config: RunConfig {
                provider: "anthropic".parse()?,
                api: Some(ProviderApi::AnthropicMessages),
                model: "claude-sonnet-4-6".into(),
                api_key: "test-key".into(),
                api_key_override: Some("test-key".into()),
                base_url_override: None,
                base_url: None,
                google_cloud_project: None,
                google_cloud_location: None,
                tool_dir: workspace,
                workspace_trusted: false,
                no_context_files: true,
                system_prompt: None,
                append_system_prompt: Vec::new(),
                agent_user_dir: user.join("agents"),
                agent_project_dir: project.join("agents"),
                request_options: ProviderRequestOptions {
                    on_payload: Some(Arc::new(move |body, _| {
                        *lock(&captured) = Some(body.clone());
                        Box::pin(async { bail!("catalog captured before sending") })
                    })),
                    ..Default::default()
                },
                thinking_selection: ThinkingSelection::Unspecified,
                permission_mode: Default::default(),
                permission_preset: None,
                sandbox_mode: None,
                approval_policy: None,
                auto_review: None,
                tool_execution_mode: Default::default(),
                mcp: Default::default(),
                scoped_models: Vec::new(),
                auto_resize_images: true,
            },
            plugins: Arc::new(crate::runtime::plugins::PluginManager::empty()),
            task_completion_notification_mode: Default::default(),
            workspace_resources: WorkspaceResourceOptions::new(user),
        };
        Ok((context, target))
    }

    #[tokio::test]
    async fn same_workspace_switch_discovers_current_commands() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (context, target) = switch_fixture(directory.path(), Arc::default())?;
        let user = &context.workspace_resources.user_config_dir;
        std::fs::create_dir_all(user.join("prompts"))?;
        std::fs::write(user.join("prompts/review.md"), "Review this change.")?;
        let switched = prepare_switched_agent(&context, &target, Vec::new()).await?;
        let commands = switched.queue_handle().prompt_command_metadata(false);
        assert!(
            commands["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["name"] == "review")
        );
        Ok(())
    }

    #[tokio::test]
    async fn same_workspace_switch_preserves_web_search_settings_in_catalog() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let payload = Arc::new(Mutex::new(None));
        let (mut context, target) = switch_fixture(directory.path(), Arc::clone(&payload))?;
        let user = &context.workspace_resources.user_config_dir;
        let project = context.config.tool_dir.join(".vanora");
        let trust = crate::runtime::workspace_trust::WorkspaceTrustStore::new(user);
        let off = r#"{"webSearch":{"enabled":false}}"#;
        let on = r#"{"webSearch":{"enabled":true}}"#;
        let env_disabled = std::env::var("VANORA_SEARCH_PROVIDER")
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("disabled"));
        for (trusted, user_settings, project_settings, enabled) in [
            (true, "{}", off, false),
            (true, off, on, false),
            (false, off, "{}", false),
            (false, "{}", off, true),
        ] {
            trust.set(&context.config.tool_dir, trusted)?;
            context.config.workspace_trusted = trusted;
            std::fs::write(user.join("settings.json"), user_settings)?;
            std::fs::write(project.join("settings.json"), project_settings)?;

            let switched = prepare_switched_agent(&context, &target, Vec::new()).await?;
            // A side question carries the session's model catalog; the payload hook
            // captures it locally and stops before any provider request is sent.
            let error = switched
                .side_question_source()?
                .ask(
                    "What tools are available?",
                    &CancellationToken::new(),
                    &mut |_| {},
                )
                .await
                .expect_err("the payload hook stops the request");
            assert!(format!("{error:#}").contains("catalog captured before sending"));
            let body = lock(&payload).take().context("model request body")?;
            let description = body["tools"]
                .as_array()
                .context("model tools")?
                .iter()
                .find(|tool| tool["name"] == "tool_search")
                .and_then(|tool| tool["description"].as_str())
                .context("compact catalog advertises searchable tools")?;
            assert!(description.contains("web_fetch"));
            assert_eq!(
                description.contains("web_search"),
                enabled && !env_disabled,
                "trusted={trusted}, user settings={user_settings}, project settings={project_settings}"
            );
        }
        Ok(())
    }

    // A file outside sessionDir still receives edits, but it must not move
    // subsequent conversations out of the configured workspace store.
    #[tokio::test]
    async fn external_session_switch_preserves_the_store_for_new_sessions_and_forks() -> Result<()>
    {
        let directory = tempfile::tempdir()?;
        let (mut context, target) = switch_fixture(directory.path(), Arc::default())?;
        target.store.append(
            target.id,
            "message",
            json!({"type":"user","payload":"original"}),
        )?;
        let user = &context.workspace_resources.user_config_dir;
        let project = context.config.tool_dir.join(".vanora");
        let trust = crate::runtime::workspace_trust::WorkspaceTrustStore::new(user);
        for trusted in [false, true] {
            trust.set(&context.config.tool_dir, trusted)?;
            context.config.workspace_trusted = trusted;
            for directory in [user, &project] {
                std::fs::write(
                    directory.join("settings.json"),
                    serde_json::to_vec(&json!({
                        "sessionDir": directory.join("sessions")
                    }))?,
                )?;
            }
            let destination = SessionStore::from_data_dir(if trusted { &project } else { user });
            let mut switched = prepare_switched_agent(&context, &target, Vec::new()).await?;
            switched.set_session_name("updated")?;
            assert_eq!(
                target.store.load(target.id)?.display_name(),
                Some("updated")
            );
            let child = if trusted {
                switched
                    .fork_session(None, crate::runtime::SessionForkPosition::At)
                    .await?
                    .session_id
            } else {
                let id = switched.new_session(None)?.context("new session")?;
                switched
                    .apply_goal_action(&json!({"action":"set","objective":"create session"}))?;
                id
            };
            assert_eq!(destination.load(child)?.id, child);
            assert!(
                !target
                    .store
                    .sessions_dir()
                    .join(format!("{child}.jsonl"))
                    .exists()
            );
        }
        Ok(())
    }
}
