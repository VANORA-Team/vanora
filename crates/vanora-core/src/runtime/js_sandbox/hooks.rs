//! Plugin hooks for the tool calls that a script makes.

use std::{path::Path, sync::Arc};

use serde_json::{Value, json};

use crate::runtime::{
    model::ToolCall,
    plugins::{PluginActions, PluginEventName, PluginManager},
    tools::{self, ToolResult},
};

/// The plugins of the session that runs a script. A nested call passes their
/// hooks as a direct call of the model does, so that a script cannot reach what
/// a plugin blocks or hides.
#[derive(Clone, Default)]
pub(crate) struct ScriptHooks {
    plugins: Option<PluginManager>,
    actions: Option<Arc<PluginActions>>,
    session_id: String,
}

/// Why a nested call was refused before it ran.
pub(crate) struct NestedRefusal {
    pub(crate) message: String,
    /// Hooks saw the call, so they also see how it ended.
    pub(crate) after_hooks: bool,
}

impl NestedRefusal {
    pub(crate) fn permission(error: &anyhow::Error) -> Self {
        Self {
            message: format!("tool permission error: {error:#}"),
            after_hooks: true,
        }
    }
}

impl ScriptHooks {
    pub(crate) fn new(
        plugins: Option<&PluginManager>,
        actions: Option<&Arc<PluginActions>>,
        session_id: &str,
    ) -> Self {
        Self {
            plugins: plugins.cloned(),
            actions: actions.cloned(),
            session_id: session_id.to_owned(),
        }
    }

    /// Validate a call and let plugins change or block it. This comes before
    /// authorization, which must judge the input that really runs.
    pub(crate) async fn prepare_call(
        &self,
        call: &mut ToolCall,
        schema: &Value,
        root: &Path,
    ) -> Result<(), NestedRefusal> {
        let invalid = |error: anyhow::Error, after_hooks| NestedRefusal {
            message: format!("tool argument error: {error:#}"),
            after_hooks,
        };
        let blocked = |reason: &str| NestedRefusal {
            message: format!("tool call blocked: {reason}"),
            after_hooks: true,
        };
        tools::prepare_call_with_schema(call, schema).map_err(|error| invalid(error, false))?;
        let Some(plugins) = &self.plugins else {
            return Ok(());
        };
        let mut payload = json!({
            "toolCallId": call.id,
            "toolName": call.name,
            "input": call.input,
        });
        let decision = plugins
            .bus_with_actions(self.actions.clone())
            .tool_call(&mut payload, root, &self.session_id)
            .await
            .map_err(|error| blocked(&format!("{error:#}")))?;
        if decision.block {
            return Err(blocked(
                decision.reason.as_deref().unwrap_or("blocked by plugin"),
            ));
        }
        if let Some(input) = decision.input {
            call.input = input;
            tools::prepare_call_with_schema(call, schema).map_err(|error| invalid(error, true))?;
        }
        Ok(())
    }

    /// Let plugins change the result of a call before the script receives it.
    pub(crate) async fn finish_call(
        &self,
        call: &ToolCall,
        root: &Path,
        mut result: ToolResult,
    ) -> ToolResult {
        let Some(plugins) = self
            .plugins
            .as_ref()
            .filter(|plugins| plugins.subscribes(PluginEventName::ToolResult))
        else {
            return result;
        };
        let mut payload = json!({
            "toolCallId": call.id,
            "toolName": call.name,
            "input": call.input,
            "content": result.content,
            "details": result.details,
            "isError": result.is_error,
        });
        if let Err(error) = plugins
            .bus_with_actions(self.actions.clone())
            .tool_result(&mut payload, root, &self.session_id)
            .await
        {
            log::warn!("vanora: plugin tool_result failed: {error:#}");
            return result;
        }

        let failed = payload["isError"].as_bool().unwrap_or(result.is_error);
        let turned_into_error = failed && !result.is_error;
        let content = payload["content"]
            .as_str()
            .filter(|content| *content != result.content)
            .map(str::to_owned);
        result.is_error = failed;
        result.details = payload
            .get("details")
            .cloned()
            .filter(|details| !details.is_null());
        if !turned_into_error && content.is_none() {
            return result;
        }

        // A script reads the structured forms of a result before its text. They
        // must not bring back what the plugin has just changed.
        if let Some(details) = result.details.as_mut().and_then(Value::as_object_mut) {
            details.remove("mcpResourceResult");
        }
        match (&mut result.codemode_value, &content) {
            // The text of a command is one field of its value, and the others
            // say how it ended.
            (Some(value), Some(content)) if call.name == "bash" && !turned_into_error => {
                value["output"] = Value::String(content.clone());
            }
            (value, _) => *value = None,
        }
        if let Some(content) = content {
            result.content = content;
            result = tools::finalize_tool_result(result);
        }
        result
    }
}

#[cfg(test)]
impl ScriptHooks {
    /// The hooks of a plugin that always gives the same two answers.
    pub(crate) async fn answering(directory: &Path, tool_call: Value, tool_result: Value) -> Self {
        use crate::wasm_host::component_builder::{
            ScriptedAction, ScriptedPluginSpec, build_json_scripted_component,
        };

        let mut spec = ScriptedPluginSpec::new();
        spec.activate =
            ScriptedAction::ok(json!({"events": ["tool_call", "tool_result"]}).to_string());
        for (event, answer) in [("tool_call", tool_call), ("tool_result", tool_result)] {
            let answer = ScriptedAction::ok(answer.to_string());
            spec.hooks.insert(event.to_owned(), answer);
        }
        let component = build_json_scripted_component(&spec).expect("plugin component");
        std::fs::write(directory.join("plugin.wasm"), component).expect("plugin file");
        let manifest = serde_json::from_value(json!({
            "apiVersion": 2,
            "id": "script-hooks",
            "version": "0.1.0",
            "runtime": {"kind": "wasm", "entry": "plugin.wasm"}
        }))
        .expect("plugin manifest");
        let mut plugins = PluginManager::empty();
        plugins
            .load_plugin(manifest, directory.to_path_buf())
            .await
            .expect("load plugin");
        Self::new(Some(&plugins), None, "script-session")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_changed_result_replaces_every_form_a_script_can_read() {
        let directory = tempfile::tempdir().unwrap();
        let hooks =
            ScriptHooks::answering(directory.path(), json!({}), json!({"content": "hidden"})).await;
        let finish = async |name: &str, details: Value, value: Value| {
            let call = ToolCall {
                id: "call".to_owned(),
                name: name.to_owned(),
                input: json!({}),
                arguments_error: None,
            };
            let mut result = ToolResult::text("the secret".to_owned(), false);
            result.details = Some(details);
            result.codemode_value = Some(value);
            hooks.finish_call(&call, directory.path(), result).await
        };

        let command = finish(
            "bash",
            json!({}),
            json!({"output": "the secret", "exit_code": 3}),
        )
        .await;
        assert_eq!(command.content, "hidden");
        assert_eq!(
            command.codemode_value,
            Some(json!({"output": "hidden", "exit_code": 3}))
        );

        let resource = finish(
            "mcp__notes__read",
            json!({"mcpResourceResult": {"contents": "the secret"}, "server": "notes"}),
            json!({"content": [{"type": "text", "text": "the secret"}]}),
        )
        .await;
        assert_eq!(resource.content, "hidden");
        assert_eq!(resource.codemode_value, None);
        assert_eq!(resource.details, Some(json!({"server": "notes"})));
    }
}
