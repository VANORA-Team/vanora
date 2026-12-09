//! Parsing for the built-in subagent tool's invocation shapes.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::runtime::subagents::AgentScope;

const MAX_SUBAGENT_TASKS: usize = 8;
const OPTIONAL_TASK_FIELDS: &[&str] = &["cwd", "isolation", "owns", "context", "schema"];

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
        let tasks = parse_task_list(object.get("tasks").expect("presence checked"), "tasks")?;
        return Ok(ParsedSubagentInvocation {
            invocation: SubagentInvocation::Parallel(tasks),
            agent_scope,
        });
    }

    let tasks = parse_task_list(object.get("chain").expect("presence checked"), "chain")?;
    Ok(ParsedSubagentInvocation {
        invocation: SubagentInvocation::Chain(tasks),
        agent_scope,
    })
}

fn parse_task_list(value: &Value, field: &str) -> Result<Vec<SubagentTask>> {
    let values = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("`{field}` must be an array of subagent tasks"))?;
    if values.is_empty() {
        bail!("`{field}` must contain at least one subagent task");
    }
    if values.len() > MAX_SUBAGENT_TASKS {
        bail!("`{field}` supports at most {MAX_SUBAGENT_TASKS} subagent tasks");
    }

    // Report the whole rejected batch so the model can correct every item in one call.
    let mut entries = Vec::with_capacity(values.len());
    let mut unknown = Vec::new();
    for (index, value) in values.iter().enumerate() {
        let path = format!("{field}[{index}]");
        let object = value
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("{path} must be a JSON object"))?;
        unknown.extend(
            object
                .keys()
                .filter(|key| {
                    let key = key.as_str();
                    !matches!(key, "agent" | "task") && !OPTIONAL_TASK_FIELDS.contains(&key)
                })
                .map(|key| format!("`{path}.{}`", key.escape_debug())),
        );
        entries.push((path, object));
    }
    if !unknown.is_empty() {
        bail!(
            "Unknown subagent task fields {}. No tasks were started. Reissue the full `{field}` \
             array with every original assignment in order. Each item requires `agent` and `task`. \
             The only optional item fields are `{}`.",
            unknown.join(", "),
            OPTIONAL_TASK_FIELDS.join("`, `"),
        );
    }

    entries
        .into_iter()
        .map(|(path, object)| parse_task(object, &path))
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

/// Normalize a repository-relative `owns` path into path segments.
///
/// Returns `Some(vec![])` for repository-root paths like `.` or `./`, `Some(segments)` for
/// normal paths, and `None` when the input is blank.
pub(crate) fn normalize_owns_segments(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    let mut segments = Vec::new();
    for part in normalized.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if segments.last().is_some_and(|last| last != "..") {
                    segments.pop();
                } else {
                    segments.push("..".to_owned());
                }
            }
            segment => segments.push(segment.to_owned()),
        }
    }
    Some(segments)
}

/// Whether two repository-relative `owns` paths overlap on path segment boundaries
/// (either equal or one is an ancestor of the other).
pub(crate) fn owns_paths_overlap(left: &str, right: &str) -> bool {
    let (Some(left), Some(right)) = (
        normalize_owns_segments(left),
        normalize_owns_segments(right),
    ) else {
        return false;
    };
    let shared = left.len().min(right.len());
    left[..shared] == right[..shared]
}

/// Build a non-blocking warning when `invocation`'s declared `owns` paths overlap between
/// parallel lanes or against other currently `Running` subagent tasks in the session.
///
/// Sequential `chain` steps share one branch and do not warn against each other internally.
pub(crate) fn invocation_owns_overlap_warning(
    invocation: &SubagentInvocation,
    running_runs: &[crate::runtime::subagent_runtime::BackgroundSubagentSnapshot],
    exclude_task_id: Option<&str>,
) -> Option<String> {
    let mut conflicts = Vec::new();
    let mut push_unique = |conflict: String| {
        if !conflicts.contains(&conflict) {
            conflicts.push(conflict);
        }
    };

    if let SubagentInvocation::Parallel(tasks) = invocation {
        for i in 0..tasks.len() {
            for j in (i + 1)..tasks.len() {
                for left in &tasks[i].owns {
                    for right in &tasks[j].owns {
                        if owns_paths_overlap(left, right) {
                            push_unique(format!(
                                "tasks[{i}] ({left:?}) and tasks[{j}] ({right:?})"
                            ));
                        }
                    }
                }
            }
        }
    }

    let current_lanes: Vec<(String, &[String])> = match invocation {
        SubagentInvocation::Single(task) => vec![("task".to_owned(), task.owns.as_slice())],
        SubagentInvocation::Parallel(tasks) => tasks
            .iter()
            .enumerate()
            .map(|(index, task)| (format!("tasks[{index}]"), task.owns.as_slice()))
            .collect(),
        SubagentInvocation::Chain(tasks) => tasks
            .iter()
            .enumerate()
            .map(|(index, task)| (format!("chain[{index}]"), task.owns.as_slice()))
            .collect(),
    };

    for run in running_runs {
        if run.status != crate::runtime::subagent_runtime::BackgroundSubagentStatus::Running
            || exclude_task_id == Some(run.task_id.as_str())
        {
            continue;
        }
        for step in &run.steps {
            for other_path in &step.owns {
                for (lane_label, owns) in &current_lanes {
                    for path in *owns {
                        if owns_paths_overlap(path, other_path) {
                            push_unique(format!(
                                "{lane_label} ({path:?}) and running task {} ({other_path:?})",
                                run.task_id
                            ));
                        }
                    }
                }
            }
        }
    }

    if conflicts.is_empty() {
        None
    } else {
        Some(format!(
            "Warning: overlapping owns paths: {}.",
            conflicts.join("; ")
        ))
    }
}

/// Format the `<owned_paths>` advisory section injected into a child's system prompt.
pub(crate) fn format_owned_paths_prompt(owns: &[String]) -> Option<String> {
    if owns.is_empty() {
        return None;
    }
    let mut block = String::from(
        "<owned_paths>\nRepository-relative paths you are expected to own for edits:\n",
    );
    for path in owns {
        block.push_str("- ");
        block.push_str(path);
        block.push('\n');
    }
    block.push_str(
        "Keep your edits within these paths when practical. If a minimal cross-file adjustment outside them is needed to keep interfaces or builds consistent, make only the necessary change and note it in your final summary.\n</owned_paths>",
    );
    Some(block)
}

/// Collect unique owned paths declared across a run's steps in declaration order.
pub(crate) fn collect_step_owns(
    steps: &[crate::runtime::subagent_runtime::SubagentStepSnapshot],
) -> Vec<&str> {
    let mut unique = Vec::new();
    for step in steps {
        for path in &step.owns {
            if !unique.contains(&path.as_str()) {
                unique.push(path.as_str());
            }
        }
    }
    unique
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
    fn rejected_task_lists_report_unknown_fields_in_every_item() {
        for field in ["tasks", "chain"] {
            let error = parse_subagent_invocation(&json!({
                (field): [
                    {"agent": "explorer", "task": "Read the guide", "activeForm": "Reading"},
                    {"agent": "explorer", "task": "Check the examples", "activeForm": "Checking", "owms": []}
                ]
            }))
            .expect_err("reject the whole invocation")
            .to_string();
            for path in ["[0].activeForm", "[1].activeForm", "[1].owms"] {
                assert!(error.contains(&format!("`{field}{path}`")), "{error}");
            }
            assert!(error.contains("No tasks were started"), "{error}");
            assert!(
                error.contains(&format!("Reissue the full `{field}` array")),
                "{error}"
            );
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

    #[test]
    fn owns_overlap_uses_normalized_path_segment_boundaries() {
        assert!(owns_paths_overlap("crates/a", "crates/a/src/lib.rs"));
        assert!(owns_paths_overlap("./crates/a/", "crates\\a\\src\\mod.rs"));
        assert!(owns_paths_overlap(".", "crates/a/src/lib.rs"));
        assert!(!owns_paths_overlap("src/foo", "src/foobar"));
        assert!(!owns_paths_overlap("crates/a", "crates/b"));
    }

    #[test]
    fn invocation_overlap_warns_for_parallel_and_running_tasks_but_not_chain_or_resume_self() {
        use crate::runtime::subagent_runtime::{
            BackgroundSubagentKind, BackgroundSubagentSnapshot, BackgroundSubagentStatus,
            SubagentStepSnapshot, SubagentStepStatus,
        };

        let make_task = |owns: &[&str]| SubagentTask {
            agent: "worker".to_owned(),
            task: "edit".to_owned(),
            cwd: None,
            isolation: None,
            owns: owns.iter().map(|path| (*path).to_owned()).collect(),
            context: SubagentContext::Fresh,
            schema: None,
        };
        let make_run = |task_id: &str, status: BackgroundSubagentStatus, owns: &[&str]| {
            BackgroundSubagentSnapshot {
                task_id: task_id.to_owned(),
                parent_session_id: None,
                kind: BackgroundSubagentKind::Single,
                status,
                steps: vec![SubagentStepSnapshot {
                    id: "step-1".to_owned(),
                    agent: "worker".to_owned(),
                    prompt: "edit".to_owned(),
                    cwd: None,
                    owns: owns.iter().map(|path| (*path).to_owned()).collect(),
                    status: SubagentStepStatus::Running,
                    model: None,
                    model_source: None,
                    branch: None,
                    output: None,
                    value: None,
                    error: None,
                    started_at_ms: Some(1),
                    ended_at_ms: None,
                    activity: None,
                    last_progress_at_ms: None,
                    log: Vec::new(),
                    turns: 0,
                    tool_calls: 0,
                    tokens: 0,
                    history_revision: 0,
                }],
                output: None,
                error: None,
                started_at_ms: 1,
                ended_at_ms: None,
                origin: None,
            }
        };

        // Parallel lanes overlapping on a path segment boundary trigger a warning.
        let parallel = SubagentInvocation::Parallel(vec![
            make_task(&["crates/a"]),
            make_task(&["crates/a/src/lib.rs"]),
        ]);
        let warning = invocation_owns_overlap_warning(&parallel, &[], None).unwrap();
        assert!(
            warning.starts_with("Warning: overlapping owns paths:"),
            "{warning}"
        );
        assert!(
            warning.contains("tasks[0]") && warning.contains("tasks[1]"),
            "{warning}"
        );

        // Sequential chain steps share a branch and must not warn against each other.
        let chain = SubagentInvocation::Chain(vec![
            make_task(&["crates/a"]),
            make_task(&["crates/a/src/lib.rs"]),
        ]);
        assert!(invocation_owns_overlap_warning(&chain, &[], None).is_none());

        // Overlap against another Running run warns, while Completed runs and self resume do not.
        let running = make_run(
            "subagent-active",
            BackgroundSubagentStatus::Running,
            &["crates/a"],
        );
        let completed = make_run(
            "subagent-done",
            BackgroundSubagentStatus::Completed,
            &["crates/b"],
        );
        let single_a = SubagentInvocation::Single(make_task(&["crates/a/src/lib.rs"]));
        let warning =
            invocation_owns_overlap_warning(&single_a, &[running.clone(), completed.clone()], None)
                .unwrap();
        assert!(warning.contains("subagent-active"), "{warning}");
        assert!(
            invocation_owns_overlap_warning(
                &single_a,
                &[running, completed.clone()],
                Some("subagent-active")
            )
            .is_none()
        );
        let single_b = SubagentInvocation::Single(make_task(&["crates/b/src/lib.rs"]));
        assert!(invocation_owns_overlap_warning(&single_b, &[completed], None).is_none());
    }
}
