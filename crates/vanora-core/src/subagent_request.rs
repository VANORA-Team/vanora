//! Parsing for the built-in subagent tool's invocation shapes.

use std::path::PathBuf;

use anyhow::{Result, bail};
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

/// One requested subagent task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentTask {
    pub agent: String,
    pub task: String,
    pub cwd: Option<PathBuf>,
    /// Repository-relative paths this lane expects to own. Advisory only.
    pub owns: Vec<String>,
    pub context: SubagentContext,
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
            "owns",
            "context",
            "tasks",
            "chain",
            "agentScope",
        ],
    )?;

    let agent_scope = parse_scope(object.get("agentScope"))?.unwrap_or(AgentScope::User);

    let single_present = object.contains_key("agent")
        || object.contains_key("task")
        || object.contains_key("cwd")
        || object.contains_key("owns")
        || object.contains_key("context");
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
            allow_fields(object, &["agent", "task", "cwd", "owns", "context"])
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

    let context = match object.get("context") {
        None => SubagentContext::Fresh,
        Some(Value::String(context)) => match context.as_str() {
            "fresh" => SubagentContext::Fresh,
            "fork" => SubagentContext::Fork,
            _ => bail!("{context}.context must be `fresh` or `fork`"),
        },
        Some(_) => bail!("{context}.context must be `fresh` or `fork`"),
    };

    Ok(SubagentTask {
        agent,
        task,
        cwd,
        owns,
        context,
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
