//! Cross-plugin hook composition.

use std::path::Path;

use serde_json::{Value, json};

use std::sync::Arc;

use super::{PluginActions, PluginEventName, PluginManager, PluginResult};

#[derive(Clone, Debug, Default)]
pub(crate) struct ToolCallDecision {
    pub block: bool,
    pub reason: Option<String>,
    pub input: Option<Value>,
}

pub(crate) struct HookBus<'a> {
    manager: &'a PluginManager,
    actions: Option<Arc<PluginActions>>,
}

impl<'a> HookBus<'a> {
    pub(crate) fn new(manager: &'a PluginManager, actions: Option<Arc<PluginActions>>) -> Self {
        Self { manager, actions }
    }

    /// Run `tool_call` handlers in load order. The first block wins; input
    /// patches chain through the remaining plugins.
    pub(crate) async fn tool_call(
        &self,
        payload: &mut Value,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<ToolCallDecision> {
        let mut decision = ToolCallDecision::default();
        for plugin in self.manager.entries() {
            let Some(host) = plugin.host.as_ref() else {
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
                    plugin.manifest.permissions.clone(),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    decision.block = true;
                    decision.reason = Some(format!("plugin {}: {error}", plugin.manifest.name));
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

    /// Merge `tool_result` patches in load order.
    pub(crate) async fn tool_result(
        &self,
        payload: &mut Value,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<()> {
        for plugin in self.manager.entries() {
            let Some(host) = plugin.host.as_ref() else {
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
                    plugin.manifest.permissions.clone(),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    eprintln!(
                        "vanora: plugin {} tool_result failed: {error}",
                        plugin.manifest.name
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
        for plugin in self.manager.entries() {
            let Some(host) = plugin.host.as_ref() else {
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
                    plugin.manifest.permissions.clone(),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    eprintln!(
                        "vanora: plugin {} input failed: {error}",
                        plugin.manifest.name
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

    /// Collect `appendSystemPrompt` fragments in load order.
    pub(crate) async fn before_agent_start(
        &self,
        prompt: &str,
        system_prompt: &str,
        cwd: &Path,
        session_id: &str,
    ) -> PluginResult<String> {
        let payload = json!({
            "prompt": prompt,
            "systemPrompt": system_prompt,
        });
        let mut appended = String::new();
        for plugin in self.manager.entries() {
            let Some(host) = plugin.host.as_ref() else {
                continue;
            };
            if !host.events().contains(&PluginEventName::BeforeAgentStart) {
                continue;
            }
            let response = match host
                .dispatch_with_actions(
                    PluginEventName::BeforeAgentStart,
                    payload.clone(),
                    cwd,
                    session_id,
                    self.actions.clone(),
                    plugin.manifest.permissions.clone(),
                )
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    eprintln!(
                        "vanora: plugin {} before_agent_start failed: {error}",
                        plugin.manifest.name
                    );
                    continue;
                }
            };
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
        Ok(appended)
    }

    /// Fire-and-forget session notifications.
    pub(crate) async fn session_event(
        &self,
        event: PluginEventName,
        payload: Value,
        cwd: &Path,
        session_id: &str,
    ) {
        for plugin in self.manager.entries() {
            let Some(host) = plugin.host.as_ref() else {
                continue;
            };
            if !host.events().contains(&event) {
                continue;
            }
            if let Err(error) = host
                .dispatch_with_actions(
                    event,
                    payload.clone(),
                    cwd,
                    session_id,
                    self.actions.clone(),
                    plugin.manifest.permissions.clone(),
                )
                .await
            {
                eprintln!(
                    "vanora: plugin {} {:?} failed: {error}",
                    plugin.manifest.name, event
                );
            }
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
