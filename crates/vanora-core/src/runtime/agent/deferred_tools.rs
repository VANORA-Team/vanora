//! Local discovery for providers that cannot append declarations to conversation history.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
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

/// Show the argument shape without repeating descriptions or inventing executable values.
fn call_signature(tool: &ToolSpec) -> String {
    let schema = &tool.input_schema;
    let mut fields = Vec::new();
    if let Some(properties) = schema["properties"].as_object() {
        for (name, property) in properties {
            let required = schema["required"]
                .as_array()
                .is_some_and(|keys| keys.iter().any(|key| key == name));
            let optional = if required { "" } else { "?" };
            let kind = property["type"].as_str().unwrap_or("value");
            fields.push(format!("{}{optional}: {kind}", json!(name)));
        }
    }
    let shape = if fields.is_empty()
        && schema["additionalProperties"] == false
        && schema["properties"].is_object()
    {
        "{}".to_owned()
    } else if fields.is_empty()
        || schema.get("oneOf").is_some()
        || schema.get("anyOf").is_some()
        || fields.iter().map(String::len).sum::<usize>() > 180
    {
        "<see parameters>".to_owned()
    } else {
        format!("{{{}}}", fields.join(", "))
    };
    format!(
        "tool_call({{\"name\": {}, \"arguments\": {shape}}})",
        json!(tool.name)
    )
}

/// A bridge rejection happens before the target is authorized or scheduled. Only
/// catalog names and schema paths may be carried into events and durable results.
#[derive(Debug, thiserror::Error)]
#[error("{message}. Target not executed.{guidance}")]
pub(crate) struct Rejection {
    code: &'static str,
    message: String,
    target: Option<String>,
    guidance: String,
    repeated: bool,
}

impl Rejection {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            target: None,
            guidance: String::new(),
            repeated: false,
        }
    }

    fn for_tool(mut self, tool: &ToolSpec) -> Self {
        self.target = Some(tool.name.clone());
        self.guidance = format!(" Expected {}", call_signature(tool));
        self
    }

    // Compare the diagnosis, never the model's potentially sensitive argument text.
    fn key(&self) -> String {
        crate::runtime::sha256_hex(
            json!([self.code, self.target, self.message])
                .to_string()
                .as_bytes(),
        )
    }

    pub(crate) fn details(&self) -> Value {
        json!({
            "errorCode": self.code, "execution": "not_started", "target": self.target,
            "stage": "validation", "failureKey": self.key(), "repeated": self.repeated,
        })
    }
}

/// Only successful search results in the projected request count. A subsequent
/// search in the same response cannot extend this snapshot.
#[derive(Default)]
pub(crate) struct Discovery {
    reviewed: HashMap<String, String>,
    last_failures: HashSet<String>,
}

impl Discovery {
    pub(crate) fn names(&self) -> Vec<&str> {
        self.reviewed.keys().map(String::as_str).collect()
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
        // A model can only act on feedback from a previous request. A new user
        // message or an intervening successful turn ends the run of failures.
        let last_failures = messages
            .iter()
            .rev()
            .take_while(|message| matches!(message, Message::ToolResult { .. }))
            .filter_map(|message| {
                let Message::ToolResult {
                    replay: Some(result),
                    is_error: true,
                    ..
                } = message
                else {
                    return None;
                };
                if result.tool_name != "tool_call" {
                    return None;
                }
                result.details.as_ref()?["failureKey"]
                    .as_str()
                    .map(str::to_owned)
            })
            .collect();
        Self {
            reviewed,
            last_failures,
        }
    }

    /// Bind the task to the declaration the model saw. The model cannot supply
    /// this field: resolution accepts exactly the two public arguments.
    pub(crate) fn seal(
        &self,
        call: &mut ToolCall,
        catalog: &ModelToolCatalog,
        mcp: &McpClientManager,
    ) -> Result<(), Rejection> {
        let target = self.resolve(call, catalog, mcp)?;
        call.input["reviewed"] = json!(self.reviewed[&target.name]);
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
        Self {
            reviewed: HashMap::from([(name.to_owned(), hash.to_owned())]),
            ..Self::default()
        }
        .resolve(&call, catalog, mcp)
        .map_err(Into::into)
    }

    pub(crate) fn resolve(
        &self,
        call: &ToolCall,
        catalog: &ModelToolCatalog,
        mcp: &McpClientManager,
    ) -> Result<ToolCall, Rejection> {
        self.resolve_once(call, catalog, mcp).map_err(|mut error| {
            if self.last_failures.contains(&error.key()) {
                error.repeated = true;
                error.guidance = match &error.target {
                    Some(name) => format!(" Repeated error. Refresh the schema with tool_search select:{name} before correcting the call."),
                    None => " Repeated error. Use tool_search to check the target and its parameters before trying again.".into(),
                };
            }
            error
        })
    }

    fn resolve_once(
        &self,
        call: &ToolCall,
        catalog: &ModelToolCatalog,
        mcp: &McpClientManager,
    ) -> Result<ToolCall, Rejection> {
        let name = call
            .input
            .get("name")
            .and_then(Value::as_str)
            .map(crate::protocol::browser_use::canonical_tool_name);
        let reviewed = |tool: &ToolSpec| {
            self.reviewed
                .get(&tool.name)
                .is_some_and(|hash| *hash == fingerprint(tool, mcp))
        };
        // Do not guess a missing name or suggest a stale or revoked capability.
        let envelope_error = |code, reason: String| {
            let mut error = Rejection::new(code, reason);
            let hints = catalog
                .deferred
                .iter()
                .filter(|tool| name.is_none_or(|n| tool.name == n) && reviewed(tool))
                .take(3)
                .collect::<Vec<_>>();
            if let (Some(_), [tool]) = (name, hints.as_slice()) {
                return error.for_tool(tool);
            }
            error.guidance = if hints.is_empty() {
                " Run tool_search for the target's call signature.".into()
            } else {
                let signatures = hints.into_iter().map(call_signature).collect::<Vec<_>>();
                format!(" Available signatures: {}", signatures.join(" or "))
            };
            error
        };
        if let Some(error) = &call.arguments_error {
            // Provider parse errors can contain the full, unredacted input.
            return Err(
                if error == crate::runtime::model::MISSING_BRIDGE_ARGUMENTS {
                    envelope_error("missing_arguments", error.clone())
                } else {
                    envelope_error(
                        "invalid_arguments",
                        "Send a complete tool_call JSON object with name and arguments".into(),
                    )
                },
            );
        }
        let fields = call.input.as_object().ok_or_else(|| {
            envelope_error(
                "invalid_envelope",
                "tool_call expects an object with name and arguments".into(),
            )
        })?;
        let missing = ["name", "arguments"]
            .into_iter()
            .filter(|key| !fields.contains_key(*key))
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(envelope_error(
                "invalid_envelope",
                format!("tool_call needs {}", missing.join(" and ")),
            ));
        }
        if fields.len() != 2 {
            return Err(envelope_error(
                "invalid_envelope",
                "tool_call takes only name and arguments. Put target fields inside arguments"
                    .into(),
            ));
        }
        let name = name.filter(|n| !n.trim().is_empty()).ok_or_else(|| {
            envelope_error("invalid_envelope", "Expected an exact tool name".into())
        })?;
        if matches!(name, "tool_search" | "tool_call") {
            return Err(Rejection::new(
                "nested_discovery",
                "Cannot nest discovery tools",
            ));
        }
        if catalog.direct.iter().any(|tool| tool.name == name) {
            return Err(Rejection::new(
                "direct_tool",
                "Call this directly declared tool by its own name",
            ));
        }
        let tool = catalog
            .deferred
            .iter()
            .find(|tool| tool.name == name)
            .ok_or_else(|| {
                Rejection::new(
                    "unavailable_tool",
                    "Tool unavailable. Use tool_search to find a current tool",
                )
            })?;
        if !reviewed(tool) {
            return Err(Rejection::new(
                "discovery_required",
                format!("No current schema for {name}. Run tool_search with select:{name} first"),
            ));
        }
        let input = forwarded_arguments(&call.input).ok_or_else(|| {
            Rejection::new(
                "invalid_arguments",
                "Expected arguments to be a complete JSON object",
            )
            .for_tool(tool)
        })?;
        crate::runtime::schema::validate(&input, &tool.input_schema, "arguments")
            .map_err(|err| Rejection::new("schema_mismatch", err.to_string()).for_tool(tool))?;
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
            if self.reviewed.get(&spec.name) == Some(&hash) {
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
            schemas.push((schema, call_signature(tool)));
        }
        // Prioritize complete schemas across the entire batch. Optional signatures
        // must never crowd a later match out of a bounded search result.
        let schemas = schemas
            .into_iter()
            .map(|(mut schema, signature)| {
                let hint = json!({"callSignature":signature});
                let cost = estimate_text_tokens(&hint.to_string());
                if cost <= remaining {
                    remaining -= cost;
                    schema["callSignature"] = json!(signature);
                }
                schema
            })
            .collect::<Vec<_>>();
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
