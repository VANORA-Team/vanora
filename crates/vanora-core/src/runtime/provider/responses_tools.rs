//! Render tool discoveries at their original positions in a Responses transcript.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde_json::{Value, json};

use super::MidConvoUpdate;
use super::openai::{
    ResponsesToolOptions, ResponsesToolSupport, append_mid_convo_items, normalize_responses_id,
    responses_tool_definitions, responses_tool_support, split_response_replay_tool_call_id,
};
use crate::runtime::model::{Message, ToolSpec};

/// The same projection is used for a full replay and for the prefix retained by a WebSocket.
pub(super) fn native_search_call(item: &mut Value) -> bool {
    if item["type"] != "function_call" || item["name"] != "tool_search" {
        return false;
    }
    let Some(arguments) = item["arguments"]
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    else {
        return false;
    };
    *item = json!({
        "type": "tool_search_call", "execution": "client", "status": "completed",
        "call_id": item["call_id"], "arguments": arguments
    });
    true
}

pub(super) struct ToolReplay<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub compat: Option<&'a Value>,
    pub instruction_role: &'a str,
    pub options: ResponsesToolOptions,
}

impl ToolReplay<'_> {
    pub fn render(
        &self,
        input: &mut Vec<Value>,
        initial_index: usize,
        messages: &[Message],
        tools: &[ToolSpec],
        updates: Option<&[MidConvoUpdate]>,
    ) -> Result<Vec<Value>> {
        let support = responses_tool_support(self.compat);
        // The agent can select local dispatch even when the connection supports
        // native search. Its ordinary function result carries the complete schemas.
        let local = tools.iter().any(|tool| tool.name == "tool_call");
        let native = !local
            && self
                .compat
                .is_some_and(|c| c["supportsNativeToolSearch"] == true)
            && tools.iter().any(|tool| tool.name == "tool_search");
        let mut updates = updates.unwrap_or_default().to_vec();
        let mut discovered = BTreeSet::new();
        let mut batches = BTreeMap::new();
        if !local && support != ResponsesToolSupport::None {
            // Correlate with the repaired wire history. A pruned search or a revoked
            // tool must never reintroduce a declaration from the saved transcript.
            let results = messages
                .iter()
                .filter_map(|message| {
                    let Message::ToolResult { id, .. } = message else {
                        return None;
                    };
                    let loaded = message.loaded_tools()?;
                    let (id, _) = split_response_replay_tool_call_id(self.provider, id);
                    Some((normalize_responses_id(id), loaded))
                })
                .collect::<BTreeMap<_, _>>();
            let mut pending = BTreeSet::new();
            for (index, item) in input.iter_mut().enumerate().skip(initial_index) {
                if item["type"] == "function_call" && item["name"] == "tool_search" {
                    if (!native || native_search_call(item))
                        && let Some(id) = item["call_id"].as_str()
                    {
                        pending.insert(id.to_owned());
                    }
                    continue;
                }
                let Some(id) = item["call_id"].as_str() else {
                    continue;
                };
                if item["type"] != "function_call_output" || !pending.remove(id) {
                    continue;
                }
                let loaded = results
                    .get(id)
                    .into_iter()
                    .flat_map(|names| names.iter())
                    .filter_map(Value::as_str)
                    .map(crate::protocol::browser_use::canonical_tool_name)
                    .filter_map(|name| {
                        tools
                            .iter()
                            .find(|t| t.name == name && name != "tool_search")
                    })
                    .filter(|tool| discovered.insert(tool.name.as_str()))
                    .cloned()
                    .collect::<Vec<_>>();
                if native {
                    let mut declarations = self.definitions(&loaded)?;
                    for tool in &mut declarations {
                        tool["defer_loading"] = json!(true);
                    }
                    *item = json!({"type":"tool_search_output", "call_id":id, "execution":"client",
                        "status":"completed", "tools":declarations});
                } else if !loaded.is_empty() {
                    batches.insert(
                        index,
                        MidConvoUpdate {
                            tools_added: loaded.iter().map(super::pi_tool_definition).collect(),
                            ..Default::default()
                        },
                    );
                }
            }
        }
        // On a full replay the only reliable schema is the current one. Declare
        // it once, in the original search, in a supported delta, or at the start.
        let changes = support == ResponsesToolSupport::Changes;
        let allowed = |key: &str| changes && self.compat.is_some_and(|c| c[key] != false);
        let mut deferred = discovered;
        for update in updates.iter_mut().rev() {
            update.tools_added.retain_mut(|declaration| {
                let Some(tool) = tools.iter().find(|t| declaration["name"] == t.name) else {
                    return false;
                };
                if support == ResponsesToolSupport::None
                    || (update.tools_removed.contains(&tool.name)
                        && !allowed("supportsToolRedefinition"))
                    || !deferred.insert(&tool.name)
                {
                    return false;
                }
                *declaration = super::pi_tool_definition(tool);
                true
            });
            update.tools_removed.retain(|name| {
                allowed("supportsToolRemoval") && !tools.iter().any(|tool| tool.name == *name)
            });
        }
        let mut definitions = if deferred.is_empty() {
            self.definitions(tools)?
        } else {
            let initial = tools
                .iter()
                .filter(|t| !deferred.contains(t.name.as_str()))
                .cloned()
                .collect::<Vec<_>>();
            self.definitions(&initial)?
        };
        if native && let Some(search) = definitions.iter_mut().find(|d| d["name"] == "tool_search")
        {
            *search = json!({"type":"tool_search", "execution":"client", "description":search["description"], "parameters":search["parameters"]});
        }
        // Keep original input indices while interleaving the declarations. An
        // initial loadout also tells the renderer to announce later batches.
        if !batches.is_empty() || (changes && !definitions.is_empty()) {
            let history = input.split_off(initial_index);
            if changes && !definitions.is_empty() {
                input.push(
                    json!({"type":"additional_tools", "role":"developer", "tools":definitions}),
                );
                definitions.clear();
            }
            for (index, item) in history.into_iter().enumerate() {
                input.push(item);
                if let Some(batch) = batches.remove(&(initial_index + index)) {
                    self.append(input, &[batch])?;
                }
            }
        }
        self.append(input, &updates)?;
        Ok(definitions)
    }

    fn append(&self, input: &mut Vec<Value>, updates: &[MidConvoUpdate]) -> Result<()> {
        if !updates.is_empty() {
            append_mid_convo_items(
                input,
                self.instruction_role,
                self.model,
                self.compat,
                updates,
                self.options.clone(),
            )?;
        }
        Ok(())
    }

    fn definitions(&self, tools: &[ToolSpec]) -> Result<Vec<Value>> {
        responses_tool_definitions(
            tools,
            self.options.supports_strict_mode,
            self.options.supports_openai_grammar_tools,
            self.options.default_strict_marker.clone(),
        )
    }
}
