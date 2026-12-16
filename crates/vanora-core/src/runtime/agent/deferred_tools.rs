//! Local discovery for providers that cannot append declarations to conversation history.

use std::collections::HashMap;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::ModelToolCatalog;
use crate::runtime::{
    mcp::McpClientManager,
    model::{Message, ToolCall, ToolSpec},
    provider::estimate::estimate_text_tokens,
};

/// A broad query never waits for a connection. Fully qualified names identify
/// the namespaces to wait for, including when a durable call is replayed.
pub(crate) fn lookup_names(call: &ToolCall) -> Vec<&str> {
    match call.name.as_str() {
        "tool_search" => {
            let query = call.input["query"].as_str().unwrap_or_default().trim();
            query
                .strip_prefix("select:")
                .unwrap_or(query)
                .split(',')
                .map(str::trim)
                .collect()
        }
        "tool_call" => call.input["name"].as_str().into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Providers can encode the forwarded object as JSON text inside the envelope.
pub(crate) fn forwarded_arguments(input: &Value) -> Option<Value> {
    match input.get("arguments")? {
        Value::String(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object),
        object @ Value::Object(_) => Some(object.clone()),
        _ => None,
    }
}

/// Descriptions can vary without changing a tool's calling convention.
fn fingerprint(tool: &ToolSpec, mcp: &McpClientManager) -> String {
    let mut schema = tool.input_schema.clone();
    schema.sort_all_objects();
    let contract = json!([tool.name, mcp.tool_origin(&tool.name), schema]);
    crate::runtime::sha256_hex(contract.to_string().as_bytes())
}

/// Only successful search results in the projected request count. A subsequent
/// search in the same response cannot extend this snapshot.
#[derive(Default)]
pub(crate) struct Discovery(HashMap<String, String>);

impl Discovery {
    pub(crate) fn names(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }

    pub(crate) fn from_messages(messages: &[Message]) -> Self {
        let mut reviewed = HashMap::new();
        for message in messages {
            let Some(loaded) = message.loaded_tools() else {
                continue;
            };
            let Message::ToolResult {
                replay: Some(result),
                ..
            } = message
            else {
                continue;
            };
            let Some(details) = &result.details else {
                continue;
            };
            let discovery = &details["discovery"];
            if discovery["version"] != 1 {
                continue;
            }
            for name in loaded.iter().filter_map(Value::as_str) {
                if let Some(hash) = discovery["tools"][name].as_str() {
                    reviewed.insert(name.to_owned(), hash.to_owned());
                }
            }
        }
        Self(reviewed)
    }

    /// Bind the task to the declaration the model saw. The model cannot supply
    /// this field: resolution accepts exactly the two public arguments.
    pub(crate) fn seal(
        &self,
        call: &mut ToolCall,
        catalog: &ModelToolCatalog,
        mcp: &McpClientManager,
    ) -> Result<()> {
        let target = self.resolve(call, catalog, mcp)?;
        call.input["reviewed"] = json!(self.0[&target.name]);
        Ok(())
    }

    pub(crate) fn unseal(
        call: &ToolCall,
        catalog: &ModelToolCatalog,
        mcp: &McpClientManager,
    ) -> Result<ToolCall> {
        let mut call = call.clone();
        let hash = call
            .input
            .as_object_mut()
            .and_then(|input| input.remove("reviewed"))
            .context("Missing reviewed declaration")?;
        let name = call.input["name"].as_str().context("Missing tool name")?;
        let hash = hash.as_str().context("Invalid reviewed declaration")?;
        Self(HashMap::from([(name.to_owned(), hash.to_owned())])).resolve(&call, catalog, mcp)
    }

    pub(crate) fn resolve(
        &self,
        call: &ToolCall,
        catalog: &ModelToolCatalog,
        mcp: &McpClientManager,
    ) -> Result<ToolCall> {
        ensure!(
            call.arguments_error.is_none(),
            "Invalid tool_call arguments"
        );
        let fields = call
            .input
            .as_object()
            .context("tool_call expects a JSON object with name and arguments")?;
        // Name what the call left out. A model that sent an empty or partial envelope can fix it
        // on the next attempt, while "expected only name and arguments" reads as a surplus.
        let missing: Vec<&str> = ["name", "arguments"]
            .into_iter()
            .filter(|field| !fields.contains_key(*field))
            .collect();
        if !missing.is_empty() {
            bail!("tool_call needs {}", missing.join(" and "));
        }
        ensure!(fields.len() == 2, "tool_call takes only name and arguments");
        let name = fields
            .get("name")
            .and_then(Value::as_str)
            .context("Expected an exact tool name")?;
        let name = crate::protocol::browser_use::canonical_tool_name(name);
        ensure!(
            !matches!(name, "tool_search" | "tool_call"),
            "Cannot nest discovery tools"
        );
        if catalog.direct.iter().any(|tool| tool.name == name) {
            bail!("Call this directly declared tool by its own name");
        }
        let tool = catalog
            .deferred
            .iter()
            .find(|tool| tool.name == name)
            .context("Tool not found in this request's deferred catalog")?;
        ensure!(
            self.0.get(name) == Some(&fingerprint(tool, mcp)),
            "No current schema for {name}. Run tool_search with select:{name} first"
        );
        let input =
            forwarded_arguments(&call.input).context("Expected arguments to be a JSON object")?;
        Ok(ToolCall {
            id: call.id.clone(),
            name: name.to_owned(),
            input,
            arguments_error: None,
        })
    }

    pub(crate) fn search(&self, input: &Value, scope: SearchScope<'_>) -> Result<(String, Value)> {
        let SearchScope {
            catalog,
            mcp,
            direct,
            budget,
            base_prompt,
            inline_budget,
        } = scope;
        let matches = super::tool_catalog::search_matches(input, direct, &catalog.deferred)?;
        let mut schemas = Vec::new();
        let mut loaded = Vec::new();
        let mut hashes = serde_json::Map::new();
        let mut skipped = Vec::new();
        let mut available = Vec::new();
        // Broad queries must not flood a small context with schemas. An exact
        // lookup can still retrieve a single large definition in its entirety.
        let exact = input["query"].as_str().is_some_and(|q| {
            let q = q.trim();
            q.starts_with("select:")
                || matches
                    .iter()
                    .any(|tool| tool.name == crate::protocol::browser_use::canonical_tool_name(q))
        });
        let mut remaining = if exact && matches.len() == 1 {
            budget
        } else {
            budget.min(4096)
        };
        let mut include_roles = true;
        for tool in matches {
            if direct.iter().any(|spec| spec.name == tool.name) {
                available.push(&tool.name);
                continue;
            }
            let mut spec = tool.clone();
            let roles = matches!(spec.name.as_str(), "agent" | "workflow" | "list_agents");
            if include_roles && roles {
                super::system_prompt::append_roles(&mut spec.description, base_prompt);
            }
            let offers = |name| {
                direct
                    .iter()
                    .chain(&catalog.deferred)
                    .any(|s| s.name == name)
            };
            super::system_prompt::append_coordination(
                &mut spec,
                offers("team_task_create"),
                offers("team_task_update"),
            );
            if spec.name == "codemode" {
                let prompt = catalog.deferred_codemode_prompt(mcp, inline_budget);
                super::system_prompt::append_tool_guidance(
                    &spec.name,
                    &mut spec.description,
                    &prompt,
                );
            } else if spec.name == crate::runtime::html_preview::TOOL_NAME {
                super::system_prompt::append_tool_guidance(&spec.name, &mut spec.description, "");
            }
            let hash = fingerprint(tool, mcp);
            let mut schema = json!({"name":spec.name, "description":spec.description, "parameters":spec.input_schema});
            if self.0.get(&spec.name) == Some(&hash) {
                schema["alreadyAvailable"] = json!(true);
            }
            let cost = estimate_text_tokens(&schema.to_string());
            if cost > remaining {
                skipped.push(json!({"name":spec.name, "summary":tool.description.lines().next().unwrap_or_default().chars().take(100).collect::<String>()}));
                continue;
            }
            include_roles &= !roles;
            remaining -= cost;
            loaded.push(&tool.name);
            hashes.insert(tool.name.clone(), Value::String(hash));
            schemas.push(schema);
        }
        let mut content = json!({"tools":schemas});
        if !available.is_empty() {
            content["callDirectly"] = json!(available);
        }
        if !skipped.is_empty() {
            content["omitted"] = json!(skipped);
            content["hint"] =
                json!("Schema budget exceeded. Try select:<name> alone or free up context.");
        } else if loaded.is_empty() && available.is_empty() {
            content["hint"] = json!(
                "No matches. Try an exact name or short English keywords from the available capabilities."
            );
        }
        let details = json!({"loaded":loaded,"discovery":{"version":1,"tools":hashes}});
        Ok((content.to_string(), details))
    }
}

pub(crate) struct SearchScope<'a> {
    pub catalog: &'a ModelToolCatalog,
    pub mcp: &'a McpClientManager,
    pub direct: &'a [ToolSpec],
    pub budget: u64,
    pub base_prompt: &'a str,
    pub inline_budget: Option<usize>,
}
