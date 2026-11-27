//! Parsing for the built-in subagent tool's invocation shapes.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::subagents::AgentScope;

const MAX_SUBAGENT_TASKS: usize = 8;

/// A request to run one or more named subagents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubagentInvocation {
    /// Run one agent.
    Single(SubagentTask),
    /// Run tasks concurrently.
    Parallel(Vec<SubagentTask>),
    /// Run tasks sequentially, passing each result along to the next task.
    Chain(Vec<SubagentTask>),
}

/// An invocation together with options that apply to every requested task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSubagentInvocation {
    pub invocation: SubagentInvocation,
    pub agent_scope: AgentScope,
}

/// Whether a child starts from the parent conversation or from scratch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentContext {
    #[default]
    Fresh,
    Fork,
}

/// Directory execution requested by the caller. An omitted mode uses the entry point's default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentExecutionMode {
    Direct,
    Worktree,
}

/// One requested subagent task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentTask {
    pub agent: String,
    pub task: String,
    pub cwd: Option<PathBuf>,
    pub isolation: Option<SubagentExecutionMode>,
    /// Repository-relative paths this lane expects to own. Advisory only.
    pub owns: Vec<String>,
    pub context: SubagentContext,
    /// Optional JSON schema for the final output.
    pub schema: Option<Value>,
}

/// Parse a single, parallel, or chained subagent invocation.
///
/// Accepted shapes are `{ "agent", "task", "cwd?" }`,
/// `{ "tasks": [...] }`, and `{ "chain": [...] }`. Invocation-level scope
/// and confirmation options are retained in [`ParsedSubagentInvocation`].
pub fn parse_subagent_invocation(input: &Value) -> Result<ParsedSubagentInvocation> {
    let object = input
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("subagent invocation must be a JSON object"))?;
    allow_fields(
        object,
        &[
            "agent",
            "task",
            "cwd",
            "isolation",
            "owns",
            "context",
            "schema",
            "tasks",
            "chain",
            "agentScope",
            "background",
        ],
    )?;

    let agent_scope = parse_scope(object.get("agentScope"))?.unwrap_or(AgentScope::User);

    let single_present = object.contains_key("agent")
        || object.contains_key("task")
        || object.contains_key("cwd")
        || object.contains_key("isolation")
        || object.contains_key("owns")
        || object.contains_key("context")
        || object.contains_key("schema");
    let parallel_present = object.contains_key("tasks");
    let chain_present = object.contains_key("chain");
    let mode_count = single_present as usize + parallel_present as usize + chain_present as usize;

    if mode_count == 0 {
        bail!("subagent invocation must specify `agent` and `task`, `tasks`, or `chain`");
    }
    if mode_count > 1 {
        bail!("subagent invocation must use exactly one mode: single, `tasks`, or `chain`");
    }

    if single_present {
        let task = parse_task(object, "subagent invocation")?;
        return Ok(ParsedSubagentInvocation {
            invocation: SubagentInvocation::Single(task),
            agent_scope,
        });
    }

    if parallel_present {
        let tasks = parse_task_list(object.get("tasks").expect("presence checked"), "`tasks`")?;
        return Ok(ParsedSubagentInvocation {
            invocation: SubagentInvocation::Parallel(tasks),
            agent_scope,
        });
    }

    let tasks = parse_task_list(object.get("chain").expect("presence checked"), "`chain`")?;
    Ok(ParsedSubagentInvocation {
        invocation: SubagentInvocation::Chain(tasks),
        agent_scope,
    })
}

fn parse_task_list(value: &Value, field: &str) -> Result<Vec<SubagentTask>> {
    let values = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("{field} must be an array of subagent tasks"))?;
    if values.is_empty() {
        bail!("{field} must contain at least one subagent task");
    }
    if values.len() > MAX_SUBAGENT_TASKS {
        bail!("{field} supports at most {MAX_SUBAGENT_TASKS} subagent tasks");
    }

    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let context = format!("{field}[{index}]");
            let object = value
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("{context} must be a JSON object"))?;
            allow_fields(
                object,
                &[
                    "agent",
                    "task",
                    "cwd",
                    "isolation",
                    "owns",
                    "context",
                    "schema",
                ],
            )
            .map_err(|error| anyhow::anyhow!("{context}: {error}"))?;
            parse_task(object, &context)
        })
        .collect()
}

fn parse_task(object: &Map<String, Value>, context: &str) -> Result<SubagentTask> {
    let agent = required_nonempty_string(object, "agent", context)?;
    let task = required_nonempty_string(object, "task", context)?;
    let cwd = match object.get("cwd") {
        None => None,
        Some(Value::String(cwd)) if !cwd.trim().is_empty() => Some(PathBuf::from(cwd)),
        Some(Value::String(_)) => bail!("{context}.cwd must not be empty"),
        Some(_) => bail!("{context}.cwd must be a string"),
    };
    let isolation = match object.get("isolation") {
        None => None,
        Some(value) => match value.as_str() {
            Some("direct") => Some(SubagentExecutionMode::Direct),
            Some("worktree") => Some(SubagentExecutionMode::Worktree),
            _ => bail!("{context}.isolation must be `direct` or `worktree`"),
        },
    };
    let owns = match object.get("owns") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(path) if !path.trim().is_empty() => Ok(path.trim().to_owned()),
                Value::String(_) => bail!("{context}.owns must contain non-empty strings"),
                _ => bail!("{context}.owns must be an array of strings"),
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => bail!("{context}.owns must be an array of strings"),
    };

    let agent_context = match object.get("context") {
        None => SubagentContext::Fresh,
        Some(Value::String(context)) => match context.as_str() {
            "fresh" => SubagentContext::Fresh,
            "fork" => SubagentContext::Fork,
            _ => bail!("{context}.context must be `fresh` or `fork`"),
        },
        Some(_) => bail!("{context}.context must be `fresh` or `fork`"),
    };

    let schema = match object.get("schema") {
        None => None,
        Some(Value::Object(_)) => object.get("schema").cloned(),
        Some(_) => bail!("{context}.schema must be a JSON object"),
    };

    Ok(SubagentTask {
        agent,
        task,
        cwd,
        isolation,
        owns,
        context: agent_context,
        schema,
    })
}

fn required_nonempty_string(
    object: &Map<String, Value>,
    field: &str,
    context: &str,
) -> Result<String> {
    match object.get(field) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.clone()),
        Some(Value::String(_)) => bail!("{context}.{field} must not be empty"),
        Some(_) => bail!("{context}.{field} must be a string"),
        None => bail!("{context} is missing required field `{field}`"),
    }
}

fn parse_scope(value: Option<&Value>) -> Result<Option<AgentScope>> {
    match value {
        None => Ok(None),
        Some(Value::String(scope)) => match scope.as_str() {
            "user" => Ok(Some(AgentScope::User)),
            "project" => Ok(Some(AgentScope::Project)),
            "both" => Ok(Some(AgentScope::Both)),
            _ => bail!("`agentScope` must be `user`, `project`, or `both`"),
        },
        Some(_) => bail!("`agentScope` must be a string"),
    }
}

fn allow_fields(object: &Map<String, Value>, allowed: &[&str]) -> Result<()> {
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        bail!("unknown subagent invocation field `{key}`");
    }
    Ok(())
}

/// Validate a child's final text against the subset of JSON Schema used by
/// the `schema` task option.
pub(crate) fn validate_structured_output(text: &str, schema: &Value) -> Result<()> {
    let value: Value = serde_json::from_str(text).context("subagent output is not valid JSON")?;
    validate_schema_value(&value, schema)
        .context("subagent output does not match the requested schema")
}

fn validate_schema_value(value: &Value, schema: &Value) -> Result<()> {
    if let Some(types) = schema.get("type") {
        let matches = |kind: &str| match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => false,
        };
        let accepted = match types {
            Value::String(kind) => matches(kind),
            Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).any(matches),
            _ => true,
        };
        if !accepted {
            bail!("expected type {types}");
        }
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array)
        && !options.contains(value)
    {
        bail!("value is not one of the allowed enum values");
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array)
        && let Some(object) = value.as_object()
    {
        for key in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(key) {
                bail!("missing required property {key:?}");
            }
        }
    }
    if let (Some(properties), Some(object)) = (
        schema.get("properties").and_then(Value::as_object),
        value.as_object(),
    ) {
        for (key, child) in properties {
            if let Some(value) = object.get(key) {
                validate_schema_value(value, child)?;
            }
        }
    }
    if let (Some(items), Some(array)) = (schema.get("items"), value.as_array()) {
        for item in array {
            validate_schema_value(item, items)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_lane_ownership_for_tasks() {
        let parsed = parse_subagent_invocation(&json!({
            "tasks": [
                {"agent": "worker", "task": "core", "owns": ["crates/vanora-core"]},
                {"agent": "worker", "task": "tui", "owns": ["crates/vanora-tui"]}
            ]
        }))
        .expect("parse");
        match parsed.invocation {
            SubagentInvocation::Parallel(tasks) => {
                assert_eq!(tasks[0].owns, vec!["crates/vanora-core".to_owned()]);
                assert_eq!(tasks[1].owns, vec!["crates/vanora-tui".to_owned()]);
            }
            _ => panic!("expected parallel"),
        }
    }

    #[test]
    fn parses_task_schema() {
        let parsed = parse_subagent_invocation(&json!({
            "agent": "worker",
            "task": "return json",
            "schema": {"type": "object", "required": ["status"]}
        }))
        .expect("parse");
        match parsed.invocation {
            SubagentInvocation::Single(task) => {
                assert!(task.schema.is_some());
            }
            _ => panic!("expected a single task"),
        }
        let error = parse_subagent_invocation(&json!({
            "agent": "worker",
            "task": "return json",
            "schema": "not an object"
        }))
        .expect_err("invalid schema");
        assert!(error.to_string().contains("schema"));
    }

    #[test]
    fn validates_structured_output_against_the_schema() {
        let schema = json!({
            "type": "object",
            "required": ["status"],
            "properties": {
                "status": {"type": "string"},
                "count": {"type": "integer"}
            }
        });
        assert!(validate_structured_output(r#"{"status":"ok","count":2}"#, &schema).is_ok());
        assert!(validate_structured_output("plain text", &schema).is_err());
        assert!(validate_structured_output(r#"{"count":2}"#, &schema).is_err());
        assert!(validate_structured_output(r#"{"status":2}"#, &schema).is_err());
    }

    #[test]
    fn parses_fork_context() {
        let parsed = parse_subagent_invocation(&json!({
            "agent": "worker",
            "task": "continue",
            "context": "fork"
        }))
        .expect("parse");
        match parsed.invocation {
            SubagentInvocation::Single(task) => {
                assert_eq!(task.context, SubagentContext::Fork);
            }
            _ => panic!("expected a single task"),
        }
        let error = parse_subagent_invocation(&json!({
            "agent": "worker",
            "task": "continue",
            "context": "other"
        }))
        .expect_err("invalid context");
        assert!(error.to_string().contains("context"));
    }

    #[test]
    fn rejects_non_string_lane_ownership() {
        let error = parse_subagent_invocation(&json!({
            "agent": "worker",
            "task": "core",
            "owns": [1]
        }))
        .expect_err("owns must be strings");
        assert!(error.to_string().contains("owns"));
    }
}
