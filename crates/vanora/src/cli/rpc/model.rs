//! Read model settings and apply deferred changes in RPC command order.

use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex},
};

use crate::runtime::session_rpc::{
    model_scope_changed_event, model_scope_read_response, replace_session_model_scope,
};
use crate::runtime::{AgentSession, ScopedModel, ScopedModelDefaults};
use anyhow::Result;
use serde_json::json;
use vanora_protocol::{RpcCommand, RpcOutputRecord, RpcResponse, RpcScopedModel};

use super::{Output, lock, write_failure, write_record, write_response};

#[derive(Default)]
pub(super) struct RpcModelSnapshot {
    active_model: Mutex<Option<serde_json::Value>>,
    models: Option<std::result::Result<Vec<serde_json::Value>, String>>,
    thinking_levels: Option<std::result::Result<Vec<String>, String>>,
    scoped_models: Vec<RpcScopedModel>,
    startup_scoped_models: Vec<ScopedModel>,
    model_scope_defaults: Option<Arc<ScopedModelDefaults>>,
}

impl RpcModelSnapshot {
    pub(super) fn new(agent: &AgentSession, user_dir: &Path) -> Self {
        Self {
            startup_scoped_models: agent.scoped_models().to_vec(),
            model_scope_defaults: user_dir.parent().map(|directory| {
                Arc::new(ScopedModelDefaults::new(directory.join("settings.json")))
            }),
            ..Self::default()
        }
    }

    pub(super) async fn refresh(&mut self, agent: &AgentSession) {
        self.models = Some(
            agent
                .available_models()
                .await
                .map_err(|error| format!("{error:#}")),
        );
        self.refresh_active(agent);
    }

    pub(super) fn refresh_active(&mut self, agent: &AgentSession) {
        self.scoped_models = agent.scoped_models().iter().map(Into::into).collect();
        self.remember_model(agent.model_info().ok());
        self.thinking_levels = Some(
            agent
                .available_thinking_levels()
                .map_err(|error| format!("{error:#}")),
        );
    }

    pub(super) fn default_scoped_models(&self) -> Vec<ScopedModel> {
        self.model_scope_defaults
            .as_deref()
            .and_then(ScopedModelDefaults::saved)
            .unwrap_or_else(|| self.startup_scoped_models.clone())
    }

    pub(super) fn remember_model(&self, model: Option<serde_json::Value>) {
        *lock(&self.active_model) = model;
    }

    pub(super) fn active_model(&self) -> Option<serde_json::Value> {
        lock(&self.active_model).clone()
    }
}

pub(super) struct PendingModelScope {
    pub(super) id: Option<String>,
    pub(super) models: Vec<RpcScopedModel>,
    pub(super) save_default: bool,
}

pub(super) fn defer_model_scope_update(
    output: &Output,
    pending: &mut VecDeque<PendingModelScope>,
    update: PendingModelScope,
) -> Result<()> {
    if pending.len() == 32 {
        return write_failure(
            output,
            update.id,
            vanora_protocol::COMMAND_SET_SCOPED_MODELS,
            "too many queued session requests",
        );
    }
    pending.push_back(update);
    Ok(())
}

pub(super) async fn apply_model_scope_update(
    agent: &mut AgentSession,
    model_snapshot: &mut RpcModelSnapshot,
    output: &Output,
    update: PendingModelScope,
) -> Result<()> {
    let command = vanora_protocol::COMMAND_SET_SCOPED_MODELS;
    let PendingModelScope {
        id,
        models,
        save_default,
    } = update;
    let result = replace_session_model_scope(
        agent,
        model_snapshot.models.as_ref(),
        &models,
        save_default,
        model_snapshot.model_scope_defaults.as_ref(),
    )
    .await;
    match result {
        Ok(changed) => {
            if changed {
                model_snapshot.scoped_models = models;
                write_record(
                    output,
                    &RpcOutputRecord::Event(model_scope_changed_event(
                        &model_snapshot.scoped_models,
                    )),
                )?;
            }
            write_response(output, RpcResponse::success(id, command, None))
        }
        Err(error) => write_failure(output, id, command, format!("{error:#}")),
    }
}

pub(super) async fn flush_model_scope_updates(
    agent: &mut AgentSession,
    model_snapshot: &mut RpcModelSnapshot,
    output: &Output,
    pending: &mut VecDeque<PendingModelScope>,
) -> Result<()> {
    while let Some(update) = pending.pop_front() {
        apply_model_scope_update(agent, model_snapshot, output, update).await?;
    }
    Ok(())
}

pub(super) fn model_read_response(
    command: &RpcCommand,
    snapshot: &RpcModelSnapshot,
) -> Option<RpcResponse> {
    match command {
        RpcCommand::GetScopedModels { id } => Some(model_scope_read_response(
            id.clone(),
            &snapshot.scoped_models,
            snapshot.models.as_ref(),
        )),
        RpcCommand::GetAvailableModels { id } => Some(match snapshot.models.as_ref() {
            Some(Ok(models)) => RpcResponse::success(
                id.clone(),
                "get_available_models",
                Some(json!({ "models": models })),
            ),
            Some(Err(error)) => {
                RpcResponse::failure(id.clone(), "get_available_models", error.clone())
            }
            None => RpcResponse::failure(
                id.clone(),
                "get_available_models",
                "model availability has not been initialized",
            ),
        }),
        RpcCommand::GetAvailableThinkingLevels { id } => {
            Some(match snapshot.thinking_levels.as_ref() {
                Some(Ok(levels)) => RpcResponse::success(
                    id.clone(),
                    "get_available_thinking_levels",
                    Some(json!({ "levels": levels })),
                ),
                Some(Err(error)) => {
                    RpcResponse::failure(id.clone(), "get_available_thinking_levels", error.clone())
                }
                None => RpcResponse::failure(
                    id.clone(),
                    "get_available_thinking_levels",
                    "thinking levels have not been initialized",
                ),
            })
        }
        _ => None,
    }
}
