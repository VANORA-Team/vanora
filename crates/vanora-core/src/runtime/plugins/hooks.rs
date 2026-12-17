//! Cross-plugin hook composition over Tenon's topological [`CatalogSnapshot`](tenon::CatalogSnapshot).

use std::{collections::HashSet, path::Path, sync::Arc};

use crate::wasm_host::{BoxFuture, ContextItemMeta, ContextProjectionPatch};
use serde_json::{Value, json};

use super::{PluginActions, PluginEventName, PluginManager, PluginResult};

#[derive(Clone, Debug, Default)]
pub(crate) struct ToolCallDecision {
    pub block: bool,
    pub reason: Option<String>,
    pub input: Option<Value>,
}

/// Narrowing per-turn tool filter produced by `before_turn` hooks.
///
/// Only restricts the already-authorized `tool_specs` for the turn; never adds tools.
#[derive(Clone, Debug, Default)]
pub(crate) struct ToolMask {
    pub allow_tools: Option<HashSet<String>>,
    pub hide_tools: HashSet<String>,
}

impl ToolMask {
    pub(crate) fn is_noop(&self) -> bool {
        self.allow_tools.is_none() && self.hide_tools.is_empty()
    }

    pub(crate) fn apply(&self, specs: &mut Vec<crate::runtime::model::ToolSpec>) {
        if let Some(allow) = &self.allow_tools {
            specs.retain(|spec| allow.contains(&spec.name));
        }
        if !self.hide_tools.is_empty() {
            specs.retain(|spec| !self.hide_tools.contains(&spec.name));
        }
    }
}

/// Result of dispatching `before_compact` across subscribed plugins.
#[derive(Clone, Debug, Default)]
pub(crate) struct BeforeCompactDecision {
    pub summary: Option<String>,
    pub instructions: Vec<String>,
}

pub(crate) struct HookBus<'a> {
    manager: &'a PluginManager,
    actions: Option<Arc<PluginActions>>,
}

impl<'a> HookBus<'a> {
    pub(crate) fn new(manager: &'a PluginManager, actions: Option<Arc<PluginActions>>) -> Self {
        Self { manager, actions }
    }

    /// Run `tool_call` handlers in topological load order. The first block wins;
    /// input patches chain through the remaining plugins.
    pub(crate) async fn tool_call(
        &self,
        payload: &mut Value,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<ToolCallDecision> {
        let mut decision = ToolCallDecision::default();
        let snapshot = self.manager.snapshot();
        for (_, entry) in &snapshot.active_plugins {
            let contrib = &entry.contributions;
            let Some(host) = contrib.host.as_ref() else {
                continue;
            };
            if !host.events().contains(&PluginEventName::ToolCall) {
                continue;
            }
            let response = match host
                .dispatch_with_actions(
                    PluginEventName::ToolCall,
                    payload.clone(),
                    cwd,
                    session_id,
                    self.actions.clone(),
                    contrib.manifest.permissions.clone(),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    decision.block = true;
                    decision.reason = Some(format!("plugin {}: {error}", contrib.manifest.id));
                    return Ok(decision);
                }
            };
            if response
                .get("block")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                decision.block = true;
                decision.reason = response
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                return Ok(decision);
            }
            if let Some(input) = response.get("input").filter(|value| value.is_object()) {
                if let Some(object) = payload.as_object_mut() {
                    object.insert("input".to_owned(), input.clone());
                }
                decision.input = Some(input.clone());
            }
        }
        Ok(decision)
    }

    /// Merge `tool_result` patches in topological load order.
    pub(crate) async fn tool_result(
        &self,
        payload: &mut Value,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<()> {
        let snapshot = self.manager.snapshot();
        for (_, entry) in &snapshot.active_plugins {
            let contrib = &entry.contributions;
            let Some(host) = contrib.host.as_ref() else {
                continue;
            };
            if !host.events().contains(&PluginEventName::ToolResult) {
                continue;
            }
            let response = match host
                .dispatch_with_actions(
                    PluginEventName::ToolResult,
                    payload.clone(),
                    cwd,
                    session_id,
                    self.actions.clone(),
                    contrib.manifest.permissions.clone(),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    log::warn!(
                        "vanora: plugin {} tool_result failed: {error}",
                        contrib.manifest.id
                    );
                    continue;
                }
            };
            let Some(object) = response.as_object() else {
                continue;
            };
            if let Some(content) = object.get("content") {
                let content = content_to_string(content);
                payload["content"] = Value::String(content);
            }
            if let Some(details) = object.get("details") {
                if details.is_null() {
                    if let Some(payload) = payload.as_object_mut() {
                        payload.remove("details");
                    }
                } else {
                    payload["details"] = details.clone();
                }
            }
            if let Some(is_error) = object.get("isError").and_then(Value::as_bool) {
                payload["isError"] = Value::Bool(is_error);
            }
        }
        Ok(())
    }

    /// Apply `input` handlers. `handled` wins; `transform` text chains.
    pub(crate) async fn input(
        &self,
        payload: &mut Value,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<()> {
        let snapshot = self.manager.snapshot();
        for (_, entry) in &snapshot.active_plugins {
            let contrib = &entry.contributions;
            let Some(host) = contrib.host.as_ref() else {
                continue;
            };
            if !host.events().contains(&PluginEventName::Input) {
                continue;
            }
            let response = match host
                .dispatch_with_actions(
                    PluginEventName::Input,
                    payload.clone(),
                    cwd,
                    session_id,
                    self.actions.clone(),
                    contrib.manifest.permissions.clone(),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    log::warn!(
                        "vanora: plugin {} input failed: {error}",
                        contrib.manifest.id
                    );
                    continue;
                }
            };
            let Some(object) = response.as_object() else {
                continue;
            };
            match object.get("action").and_then(Value::as_str) {
                Some("handled") => {
                    payload["action"] = Value::String("handled".to_owned());
                    return Ok(());
                }
                Some("transform") => {
                    if let Some(text) = object.get("text").and_then(Value::as_str) {
                        payload["text"] = Value::String(text.to_owned());
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Collect system prompt fragments until the first authorized plugin takes the turn.
    pub(crate) async fn before_agent_start(
        &self,
        input: Option<&crate::runtime::model::UserInput>,
        system_prompt: &str,
        submission_ref: Option<&str>,
        allow_takeover: bool,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<(String, Option<crate::runtime::agent::PluginReply>)> {
        let mut payload = json!({
            "prompt": input.map_or("", |input| input.text.as_str()),
            "systemPrompt": system_prompt,
            "submissionRef": submission_ref,
            "notification": input.is_some_and(|input| input.kind == crate::runtime::model::UserInputKind::Notification),
        });
        let mut appended = String::new();
        let snapshot = self.manager.snapshot();
        for (_, entry) in &snapshot.active_plugins {
            let contrib = &entry.contributions;
            let Some(host) = contrib.host.as_ref() else {
                continue;
            };
            if !host.events().contains(&PluginEventName::BeforeAgentStart) {
                continue;
            };
            let can_take_over =
                allow_takeover && contrib.manifest.permissions.loop_control.takeover;
            payload["canTakeOver"] = Value::Bool(can_take_over);
            let response = match host
                .dispatch_with_actions(
                    PluginEventName::BeforeAgentStart,
                    payload.clone(),
                    cwd,
                    session_id,
                    self.actions.clone(),
                    contrib.manifest.permissions.clone(),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    log::warn!(
                        "vanora: plugin {} before_agent_start failed: {error}",
                        contrib.manifest.id
                    );
                    continue;
                }
            };
            if response["action"] == "takeover" {
                if can_take_over
                    && let Some(text) = response["text"].as_str().filter(|s| !s.trim().is_empty())
                {
                    return Ok((
                        appended,
                        Some(crate::runtime::agent::PluginReply {
                            plugin: contrib.manifest.id.clone(),
                            text: text.to_owned(),
                        }),
                    ));
                }
                log::warn!(
                    "vanora: plugin {} returned an ineligible or invalid loop takeover",
                    contrib.manifest.id
                );
            }
            if let Some(text) = response
                .get("appendSystemPrompt")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                if !appended.is_empty() {
                    appended.push_str("\n\n");
                }
                appended.push_str(text);
            }
        }
        Ok((appended, None))
    }

    /// Dispatch `before_turn` and compute a narrowing [`ToolMask`] across plugins that
    /// hold `permissions.loop_control.tool_mask`.
    pub(crate) async fn before_turn(
        &self,
        turn: usize,
        available_tools: &[String],
        cwd: &Path,
        session_id: &str,
    ) -> ToolMask {
        let payload = json!({
            "turn": turn,
            "tools": available_tools,
        });
        let mut mask = ToolMask::default();
        let snapshot = self.manager.snapshot();
        for (_, entry) in &snapshot.active_plugins {
            let contrib = &entry.contributions;
            let Some(host) = contrib.host.as_ref() else {
                continue;
            };
            if !host.events().contains(&PluginEventName::BeforeTurn) {
                continue;
            }
            let response = match host
                .dispatch_with_actions(
                    PluginEventName::BeforeTurn,
                    payload.clone(),
                    cwd,
                    session_id,
                    self.actions.clone(),
                    contrib.manifest.permissions.clone(),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    log::warn!(
                        "vanora: plugin {} before_turn failed: {error}",
                        contrib.manifest.id
                    );
                    continue;
                }
            };
            let Some(obj) = response.as_object() else {
                continue;
            };

            let allow_field = obj.get("allowTools").or_else(|| obj.get("allow_tools"));
            let hide_field = obj
                .get("hideTools")
                .or_else(|| obj.get("hide_tools"))
                .or_else(|| obj.get("denyTools"));

            if (allow_field.is_some() || hide_field.is_some())
                && !contrib.manifest.permissions.loop_control.tool_mask
            {
                log::warn!(
                    "vanora: plugin {} attempted tool masking without loop.toolMask permission",
                    contrib.manifest.id
                );
                continue;
            }

            if let Some(Value::Array(items)) = allow_field {
                let plugin_allow: HashSet<String> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(crate::protocol::browser_use::canonical_tool_name)
                    .map(str::to_owned)
                    .collect();
                match &mut mask.allow_tools {
                    Some(existing) => existing.retain(|name| plugin_allow.contains(name)),
                    None => mask.allow_tools = Some(plugin_allow),
                }
            }
            if let Some(Value::Array(items)) = hide_field {
                for name in items.iter().filter_map(Value::as_str) {
                    mask.hide_tools
                        .insert(crate::protocol::browser_use::canonical_tool_name(name).to_owned());
                }
            }
        }
        mask
    }

    /// Dispatch `before_compact` across active plugins with `permissions.loop_control.before_compact`.
    pub(crate) async fn before_compact(
        &self,
        payload: Value,
        cwd: &Path,
        session_id: &str,
    ) -> BeforeCompactDecision {
        let mut decision = BeforeCompactDecision::default();
        let snapshot = self.manager.snapshot();
        for (_, entry) in &snapshot.active_plugins {
            let contrib = &entry.contributions;
            let Some(host) = contrib.host.as_ref() else {
                continue;
            };
            if !host.events().contains(&PluginEventName::BeforeCompact) {
                continue;
            }
            if !contrib.manifest.permissions.loop_control.before_compact {
                log::warn!(
                    "vanora: plugin {} subscribed to before_compact without loop.beforeCompact permission",
                    contrib.manifest.id
                );
                continue;
            }
            let response = match host
                .dispatch_with_actions(
                    PluginEventName::BeforeCompact,
                    payload.clone(),
                    cwd,
                    session_id,
                    self.actions.clone(),
                    contrib.manifest.permissions.clone(),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    log::warn!(
                        "vanora: plugin {} before_compact failed: {error}",
                        contrib.manifest.id
                    );
                    continue;
                }
            };
            let Some(obj) = response.as_object() else {
                continue;
            };
            if decision.summary.is_none()
                && let Some(summary) = obj
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                decision.summary = Some(summary.to_owned());
            }
            if let Some(instructions) = obj
                .get("instructions")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                decision.instructions.push(instructions.to_owned());
            }
        }
        decision
    }

    /// Dispatch `on-context-build` across active Wasm plugins with `permissions.loop_control.context_rewrite`.
    pub(crate) async fn context_build(
        &self,
        items: &[ContextItemMeta],
        cwd: &Path,
        session_id: &str,
    ) -> ContextProjectionPatch {
        let mut merged = ContextProjectionPatch::default();
        let snapshot = self.manager.snapshot();
        for (_, entry) in &snapshot.active_plugins {
            let contrib = &entry.contributions;
            let Some(host) = contrib.host.as_ref() else {
                continue;
            };
            let explicitly_subscribed = host.events().contains(&PluginEventName::ContextBuild);
            if !explicitly_subscribed && !contrib.manifest.permissions.loop_control.context_rewrite
            {
                continue;
            }
            if !contrib.manifest.permissions.loop_control.context_rewrite {
                log::warn!(
                    "vanora: plugin {} subscribed to context_build without loop.contextRewrite permission",
                    contrib.manifest.id
                );
                continue;
            }
            let patch = match host
                .context_build_with_actions(
                    items,
                    cwd,
                    session_id,
                    self.actions.clone(),
                    contrib.manifest.permissions.clone(),
                )
                .await
            {
                Ok(patch) => patch,
                Err(error) => {
                    log::warn!(
                        "vanora: plugin {} on_context_build failed: {error}",
                        contrib.manifest.id
                    );
                    continue;
                }
            };

            for idx in patch.omit_indices {
                if !merged.omit_indices.contains(&idx) {
                    merged.omit_indices.push(idx);
                }
            }
            for (idx, summary) in patch.replace_summaries {
                if let Some(existing) = merged
                    .replace_summaries
                    .iter_mut()
                    .find(|(existing_idx, _)| *existing_idx == idx)
                {
                    existing.1 = summary;
                } else {
                    merged.replace_summaries.push((idx, summary));
                }
            }
            if let Some(prepend) = patch
                .prepend_system
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                match &mut merged.prepend_system {
                    Some(existing) => {
                        existing.push_str("\n\n");
                        existing.push_str(&prepend);
                    }
                    None => merged.prepend_system = Some(prepend),
                }
            }
            for tail in patch.ephemeral_tail_messages {
                if !tail.trim().is_empty() {
                    merged.ephemeral_tail_messages.push(tail);
                }
            }
        }
        merged
    }

    /// Queue observers in emission order and return the registered hook work.
    ///
    /// Only a registered hook needs an await point or a task, for example a
    /// `turn_end` handler that enqueues a follow-up. Named observers are
    /// queued here without waiting, so a slow plugin cannot hold the loop.
    pub(crate) fn session_notifications(
        &self,
        event: PluginEventName,
        payload: Value,
        cwd: &Path,
        session_id: &str,
    ) -> Option<BoxFuture<'static, ()>> {
        let snapshot = self.manager.snapshot();
        if let Some(name) = event.notification_name() {
            super::events::notify(&snapshot, name, &payload, session_id, None);
        }
        let hooks: Vec<_> = snapshot
            .active_plugins
            .values()
            .filter_map(|entry| {
                let contrib = &entry.contributions;
                let host = contrib.host.as_ref()?;
                host.events()
                    .contains(&event)
                    .then(|| (host.clone(), contrib.manifest.clone()))
            })
            .collect();
        if hooks.is_empty() {
            return None;
        }
        let actions = self.actions.clone();
        let cwd = cwd.to_owned();
        let session_id = session_id.to_owned();
        Some(Box::pin(async move {
            for (host, manifest) in hooks {
                let result = host
                    .dispatch_with_actions(
                        event,
                        payload.clone(),
                        &cwd,
                        &session_id,
                        actions.clone(),
                        manifest.permissions,
                    )
                    .await;
                if let Err(error) = result {
                    log::warn!("vanora: plugin {} {:?} failed: {error}", manifest.id, event);
                }
            }
        }))
    }

    pub(crate) async fn session_event(
        &self,
        event: PluginEventName,
        payload: Value,
        cwd: &Path,
        session_id: &str,
    ) {
        if let Some(hooks) = self.session_notifications(event, payload, cwd, session_id) {
            hooks.await;
        }
    }
}

fn content_to_string(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}
