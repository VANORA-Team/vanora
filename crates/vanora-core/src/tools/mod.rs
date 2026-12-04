//! Fixed built-in tool set used by the headless agent runtime.

mod ask;
mod bash;
mod edit;
mod find;
mod grep;
pub(crate) mod host_coordination;
mod ls;
mod read;
mod schema_coerce;
mod session_search;
mod subagent_dispatch;
mod web;

use self::subagent_dispatch::dispatch_subagent_work;
mod write;
mod write_stdin;

pub(crate) use web::{SearchSession, search_disabled_by_env};

use self::{
    bash::run_shell, edit::edit_file, find::find_files, grep::grep_files, ls::list_directory,
    read::read_file, write::write_file, write_stdin::run_write_stdin,
};
#[cfg(test)]
use crate::subagents::discover_agent_catalog;
use crate::{
    AgentEvent, AgentQueueHandle, AgentScope, CancellationToken, ConstrainedSampling, GoalState,
    InteractionClient, InteractionKind, InteractionResponse, PermissionDecision, PermissionMode,
    PlanDecision, PromptBehavior, StrictSampling, SubagentConfig, TodoState,
    action_review::{ActionReview, Origin, PendingRead},
    html_preview::{self, PreviewPublisher},
    mcp::McpClientManager,
    model::{PiInputContent, ToolCall, ToolSpec},
    permissions::{
        AutoReviewer, Boundary, DecisionAction, PermissionCall, PermissionRules, PlanState,
        ReviewDecision, ReviewRequest, SessionPermissions, ToolCapability, classify_tool, decide,
        is_protected_path,
    },
    plugins::{PluginActions, PluginManager},
    provider::ThinkingLevel,
    subagent_request::{SubagentInvocation, SubagentTask, parse_subagent_invocation},
    subagent_runtime::{
        BackgroundSubagentManager, BackgroundSubagentMessageOutcome, BackgroundSubagentResult,
        BackgroundSubagentSnapshot, BackgroundSubagentStart, BackgroundSubagentStatus, RunHandle,
        StepProgress, execute_indexed_subagent_invocation,
    },
    subagent_workspace::IsolatedSubagentWorkspace,
    subagents::{SubagentDefinition, discover_agent_catalog_with_extras, strip_subagent_catalog},
    tool_command::{SandboxPermissions, ToolCommandCompletion, ToolCommandExecutor},
    tool_fs::{ToolWorkspace, task_path_within_checkout, workspace_relative_absolute_path},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::Builder as TempFileBuilder;

pub(crate) use self::bash::{bash_desktop_session_id, run_rpc_bash};
pub(crate) use self::schema_coerce::coerce_tool_arguments;
pub(crate) use self::session_search::SESSION_SEARCH_TOOL_NAME;

pub(crate) fn coerce_call_for_known_tool(
    call: &mut ToolCall,
    mcp: &McpClientManager,
    plugins: Option<&PluginManager>,
) {
    if call.arguments_error.is_some() {
        return;
    }
    let schema = if call.name == SESSION_SEARCH_TOOL_NAME {
        Some(session_search::definition().input_schema)
    } else if call.name == html_preview::TOOL_NAME {
        Some(html_preview::tool_spec().input_schema)
    } else if call.name == host_coordination::TOOL_NAME {
        Some(host_coordination::definition().input_schema)
    } else {
        definitions()
            .into_iter()
            .find(|tool| tool.name == call.name)
            .map(|tool| tool.input_schema)
            .or_else(|| {
                mcp.definitions()
                    .iter()
                    .find(|tool| tool.name == call.name)
                    .map(|tool| tool.input_schema.clone())
            })
            .or_else(|| {
                plugins.and_then(|plugins| {
                    plugins
                        .tools()
                        .find(|tool| tool.name == call.name)
                        .map(|tool| tool.parameters.clone())
                })
            })
    };
    if let Some(schema) = schema {
        call.input = coerce_tool_arguments(&schema, &call.input);
    }
}

const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;

pub(crate) const BACKGROUND_COMPLETION_GUIDANCE: &str = "When a tool confirms that it will send a completion notification, continue independent work. If the remaining work depends on that result, end the current turn. The notification can start the next turn. Do not use shell sleep or repeated polling to wait for the notification.";

const TOOL_OUTPUT_EVENT_MAX_DELTA_BYTES: usize = 8 * 1024;

const TOOL_OUTPUT_EVENT_INTERVAL: Duration = Duration::from_millis(100);

const MAX_SEARCH_OUTPUT_BYTES: usize = 50 * 1024;

const MAX_SEARCH_WALK_ENTRIES: usize = 100_000;

const MAX_BACKGROUND_SUBAGENT_WAIT: Duration = Duration::from_secs(30);

const PROJECT_SUBAGENT_GRANT_PREFIX: &str = "project-subagent:";

/// Result returned to the model after a built-in tool call.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct ToolResult {
    pub content: String,
    pub is_error: bool,
    /// Extra structured blocks appended after the legacy text projection.
    pub content_blocks: Vec<PiInputContent>,
    pub details: Option<Value>,
    /// Usage reported by model calls made by this tool, when any.
    pub usage: Option<crate::ProviderUsage>,
    /// Ordered model-visible content, when the legacy text projection loses order.
    pub ordered_content: Option<Vec<PiInputContent>>,
    /// Structured value exposed only to CodeMode nested calls.
    pub codemode_value: Option<Value>,
}

impl ToolResult {
    pub(crate) fn text(content: String, is_error: bool) -> Self {
        Self {
            content,
            is_error,
            content_blocks: Vec::new(),
            details: None,
            usage: None,
            ordered_content: None,
            codemode_value: None,
        }
    }
}

pub(crate) fn finalize_tool_result(mut result: ToolResult) -> ToolResult {
    let (content, truncation) = limit_output_with_details(result.content);
    result.content = content;
    result.details = merge_tool_details(result.details, truncation);
    result
}

fn merge_tool_details(base: Option<Value>, extra: Option<Value>) -> Option<Value> {
    match (base, extra) {
        (None, details) | (details, None) => details,
        (Some(mut base), Some(extra)) => {
            if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
                for (key, value) in extra {
                    base.insert(key.clone(), value.clone());
                }
            } else {
                return Some(extra);
            }
            Some(base)
        }
    }
}

pub(crate) fn truncation_details(
    omitted_bytes: usize,
    omitted_lines: Option<usize>,
    reason: &str,
) -> Option<Value> {
    if omitted_bytes == 0 && omitted_lines.unwrap_or_default() == 0 {
        return None;
    }
    let mut details = json!({
        "truncation": {
            "truncated": true,
            "omittedBytes": omitted_bytes,
            "fullOutput": {
                "available": false,
                "reason": reason,
            }
        }
    });
    if let Some(omitted_lines) = omitted_lines {
        details["truncation"]["omittedLines"] = json!(omitted_lines);
    }
    Some(details)
}

fn limit_output_with_details(output: String) -> (String, Option<Value>) {
    if output.len() <= MAX_TOOL_OUTPUT_BYTES {
        return (output, None);
    }
    let original_len = output.len();
    let mut end = MAX_TOOL_OUTPUT_BYTES;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    let omitted_bytes = original_len.saturating_sub(end);
    let omitted_lines = output[end..].lines().count();
    (
        format!("{}\n[tool output truncated]", &output[..end]),
        truncation_details(
            omitted_bytes,
            Some(omitted_lines),
            "The tool result exceeded its output limit; the full output was not saved.",
        ),
    )
}

pub(crate) fn definitions() -> Vec<ToolSpec> {
    let shell = crate::tool_shell::tool_shell();
    let subagent_task = json!({
        "type":"object",
        "properties":{
            "agent":{"type":"string"},
            "task":{"type":"string"},
            "cwd":{"type":"string"},
                    "isolation":{"type":"string","enum":["direct","worktree"]},
            "owns":{"type":"array","items":{"type":"string"}},
            "context":{"type":"string","enum":["fresh","fork"]},
            "schema":{"type":"object"}
        },
        "required":["agent","task"],
        "additionalProperties":false
    });
    vec![
        ToolSpec {
            name: crate::action_review::TOOL_NAME.to_owned(),
            description: "Independently review a proposed tool action without executing it. Omit tool and arguments to list recent reviews.".to_owned(),
            input_schema: json!({"type":"object","properties":{"tool":{"type":"string"},"arguments":{"type":"object","additionalProperties":true}},"additionalProperties":false}),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema { strict: StrictSampling::Prefer }),
            execution_mode: None,
        },
        ToolSpec {
            name: "read".to_owned(),
            description: "Read a text file or image (jpg, png, gif, webp, bmp). Images are sent as attachments. Text output is truncated to 2000 lines or 50KB (whichever is hit first); use offset and limit to continue through large files. Paths are subject to the current file access policy.".to_owned(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string","description":"Path to the file to read (relative or absolute)."},"offset":{"type":"number","description":"Line number to start reading from (1-indexed)."},"limit":{"type":"number","description":"Maximum number of lines to read."}},"required":["path"],"additionalProperties":false}),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema {
                strict: StrictSampling::Prefer,
            }),
            execution_mode: None,
        },
        ToolSpec {
            name: "grep".to_owned(),
            description: "Search file contents with a regular expression or literal string. Returns matching lines with file paths and line numbers. Respects ignore rules and includes hidden files. Output is capped at 100 matches or 50KB; a directory walk examines at most 100000 entries. Context is capped at 10000 lines on each side. Lines longer than 1 MiB are skipped with a notice; shorter output lines are shortened.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Search pattern (regex or literal string)."},
                    "path": {"type": "string", "description": "File or directory to search; defaults to the working directory."},
                    "glob": {"type": "string", "description": "Filter files by glob relative to path. A pattern without `/` matches file names at any depth."},
                    "ignoreCase": {"type": "boolean", "description": "Search without case sensitivity; defaults to false."},
                    "literal": {"type": "boolean", "description": "Treat pattern as literal text instead of a regular expression; defaults to false."},
                    "context": {"type": "number", "description": "Number of lines before and after each match; defaults to 0."},
                    "limit": {"type": "number", "description": "Maximum number of matches to return; defaults to 100."}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "find".to_owned(),
            description: "Find files and directories by a glob pattern relative to the search directory. Respects ignore rules and includes hidden files. Output is capped at 1000 results or 50KB; a directory walk examines at most 100000 entries.".to_owned(),
            input_schema: json!({"type":"object","properties":{"pattern":{"type":"string","description":"Glob pattern relative to the search directory, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth."},"path":{"type":"string","description":"Directory to search in (default: current directory)."},"limit":{"type":"number","description":"Maximum number of results (default: 1000)."}},"required":["pattern"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "ls".to_owned(),
            description: "List directory contents in case-insensitive alphabetical order. Includes dotfiles and marks directories with a trailing slash. Output is capped at 500 entries or 50KB; metadata is read only for the entries that will be shown.".to_owned(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string","description":"Directory to list (default: current directory)."},"limit":{"type":"number","description":"Maximum number of entries to return (default: 500)."}},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "bash".to_owned(),
            description: format!("{} It waits up to `yieldMs` for the command to finish, and returns a session ID when the command is still running. Use write_stdin with that ID to collect output, send stdin, or terminate the process group. If a running command will send an exit notification, continue independent work instead of polling. Set `tty: true` for terminal-oriented programs; the default uses separate pipes. Optionally set a timeout in seconds; the process group is terminated when it expires. Output is limited to the last 2000 lines or 50KB; when a completed command's output is truncated, the complete output is saved in a temporary file and its path is returned.", shell.bash_tool_summary()),
            input_schema: json!({"type":"object","properties":{"command":{"type":"string"},"desktopSessionId":{"anyOf":[{"type":"string","minLength":1},{"type":"null"}],"description":"Only for launching in an active, launch-enabled computer_use test desktop. Omit or use null for an ordinary shell command."},"timeout":{"type":"number","description":"Optional timeout in seconds; the process group is terminated when it expires. Defaults to no timeout."},"yieldMs":{"type":"integer","minimum":250,"maximum":30000,"description":"Wait before yielding a running session ID. Defaults to 10000 ms (250 to 30000 ms)."},"tty":{"type":"boolean","description":"Allocate a PTY for the command. Defaults to false (separate stdout/stderr pipes)."},"sandboxPermissions":{"type":"string","enum":["use_default","require_escalated"],"description":"use_default runs inside the current sandbox when one is active; otherwise the call is evaluated as outside it. require_escalated asks to leave the sandbox: approval (or automatic review) is required, and justification must be non-empty."},"justification":{"type":"string","description":"Why this command must leave the sandbox; required for escalation."},"prefixRule":{"type":"array","items":{"type":"string"},"minItems":2,"maxItems":8,"description":"Optional literal command words the user can approve for reuse in this session. Include the executable and a narrow subcommand or option."}},"required":["command"],"additionalProperties":false}),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema {
                strict: StrictSampling::Prefer,
            }),
            execution_mode: None,
        },
        ToolSpec {
            name: "write_stdin".to_owned(),
            description: "Continue a running bash session by ID. Pass chars to write exact input, including a newline when the program expects Enter. Omit chars or pass an empty string to collect output without writing. Use terminate to stop the process group.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "sessionId": {"type": "string", "description": "Session ID returned by bash."},
                    "chars": {"type": "string", "description": "Exact input to send. Empty or omitted reads without writing."},
                    "yieldMs": {"type": "integer", "minimum": 0, "maximum": 300000, "description": "Time to wait for output (capped at 30000 ms). Defaults to 250 ms when sending chars and 1000 ms when polling."},
                    "terminate": {"type": "boolean", "description": "Stop the process group. Omit chars and yieldMs when terminating."}
                },
                "required": ["sessionId"],
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "lsp".to_owned(),
            description: "Query a language server for code intelligence: definition, references, hover, document symbols, or workspace symbols. `path` selects the language server by file extension and must stay inside the workspace. `line` and `character` are 1-based; `character` counts Unicode characters, not bytes. Definitions and references return at most `limit` locations (default 100). `workspace_symbols` searches every file handled by that server and needs `query`. Servers come from ~/.vanora/lsp.json; built-in presets cover Rust, C/C++, TypeScript/JavaScript, Python, Go, and Lua. This tool only reads: it never edits files.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "operation": {"type": "string", "enum": ["definition", "references", "hover", "document_symbols", "workspace_symbols"]},
                    "path": {"type": "string", "description": "Workspace file whose language server handles the request."},
                    "line": {"type": "integer", "minimum": 1, "description": "1-based line for definition, references, and hover."},
                    "character": {"type": "integer", "minimum": 1, "description": "1-based Unicode character column for definition, references, and hover."},
                    "query": {"type": "string", "description": "Symbol name fragment for workspace_symbols."},
                    "includeDeclaration": {"type": "boolean", "description": "Include the declaration in references; defaults to false."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum results (default 100)."},
                    "timeoutMs": {"type": "integer", "minimum": 1000, "maximum": 120000, "description": "Request timeout in milliseconds; defaults to the configured timeout."}
                },
                "required": ["operation", "path"],
                "oneOf": [
                    {"properties": {"operation": {"enum": ["definition", "references", "hover"]}}, "required": ["line", "character"]},
                    {"properties": {"operation": {"const": "document_symbols"}}},
                    {"properties": {"operation": {"const": "workspace_symbols"}, "query": {"minLength": 1}}, "required": ["query"]}
                ],
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "lsp_diagnostics".to_owned(),
            description: "Report compiler and analyzer diagnostics for one file (`path`) or up to 50 files (`paths`). Uses pull diagnostics when the server supports them, otherwise waits for published diagnostics; the first call can take as long as the server needs to start. `severity` is errors, warnings (errors and warnings), or all. This tool only runs when called; edits do not trigger it automatically.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File to check; provide either path or paths."},
                    "paths": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 50, "description": "Files to check; provide either path or paths."},
                    "severity": {"type": "string", "enum": ["errors", "warnings", "all"], "description": "Diagnostics to include; defaults to warnings (errors and warnings)."},
                    "timeoutMs": {"type": "integer", "minimum": 1000, "maximum": 120000, "description": "Timeout per file in milliseconds; defaults to the configured timeout."}
                },
                "oneOf": [{"required": ["path"]}, {"required": ["paths"]}],
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "edit".to_owned(),
            description: "Edit a file using one or more exact, unique text replacements. Each replacement is matched against the original file; replacements must not overlap. Paths are subject to the current file access policy.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "edits": {
                        "anyOf": [
                            {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "oldText": {"type": "string"},
                                        "newText": {"type": "string"}
                                    },
                                    "required": ["oldText", "newText"],
                                    "additionalProperties": false
                                }
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "oldText": {"type": "string"},
                                    "newText": {"type": "string"}
                                },
                                "required": ["oldText", "newText"],
                                "additionalProperties": false
                            },
                            {
                                "type": "string",
                                "minLength": 1,
                                "description": "JSON string containing an edit object or an array of edit objects"
                            }
                        ]
                    },
                    "oldText": {"type": "string"},
                    "newText": {"type": "string"},
                    "old_text": {"type": "string"},
                    "new_text": {"type": "string"}
                },
                "required": ["path"],
                "anyOf": [
                    {"required": ["edits"]},
                    {"required": ["oldText", "newText"]},
                    {"required": ["old_text", "new_text"]}
                ],
                "allOf": [
                    {
                        "not": {
                            "anyOf": [
                                {"required": ["oldText"], "not": {"required": ["newText"]}},
                                {"required": ["newText"], "not": {"required": ["oldText"]}},
                                {"required": ["old_text"], "not": {"required": ["new_text"]}},
                                {"required": ["new_text"], "not": {"required": ["old_text"]}}
                            ]
                        }
                    },
                    {
                        "not": {
                            "anyOf": [
                                {"required": ["oldText", "old_text"]},
                                {"required": ["oldText", "new_text"]},
                                {"required": ["newText", "old_text"]},
                                {"required": ["newText", "new_text"]}
                            ]
                        }
                    },
                    {
                        "not": {
                            "required": ["edits"],
                            "properties": {"edits": {"type": "array", "maxItems": 0}},
                            "not": {
                                "anyOf": [
                                    {"required": ["oldText", "newText"]},
                                    {"required": ["old_text", "new_text"]}
                                ]
                            }
                        }
                    }
                ],
                "additionalProperties": false
            }),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema {
                strict: StrictSampling::Prefer,
            }),
            execution_mode: None,
        },
        ToolSpec {
            name: "write".to_owned(),
            description: "Create or overwrite a text file. Relative paths are resolved from the working directory. Automatically creates missing parent directories. Paths are subject to the current file access policy.".to_owned(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"],"additionalProperties":false}),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema {
                strict: StrictSampling::Prefer,
            }),
            execution_mode: None,
        },
        ToolSpec {
            name: "ask".to_owned(),
            description: ask::description(),
            input_schema: ask::input_schema(),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "goal".to_owned(),
            description: "Create a persistent goal only when explicitly requested. Set a token budget only when the user specifies one. The runtime continues an active goal automatically. Record progress, read the current goal, and mark it complete only when concrete evidence verifies the full objective. Include final token usage when reporting a budgeted goal complete. Block after the same impasse on three consecutive goal turns. An explicit user request is required to pause. Only the user can resume, replace or clear an unfinished goal.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["set", "update", "complete", "get", "pause", "block"]},
                    "title": {"type": "string"},
                    "description": {"type": ["string", "null"]},
                    "success_criteria": {"type": ["string", "null"]},
                    "verification": {"type": ["string", "null"]},
                    "constraints": {"type": ["string", "null"]},
                    "token_budget": {"type": "integer", "minimum": 1},
                    "progress": {"type": "string"},
                    "evidence": {"type": "string"},
                    "summary": {"type": ["string", "null"]},
                    "reason": {"type": "string"}
                },
                "required": ["action"],
                "oneOf": [
                    {"properties": {"action": {"const": "set"}}, "required": ["title"], "not": {"anyOf": [{"required": ["progress"]}, {"required": ["evidence"]}, {"required": ["summary"]}, {"required": ["reason"]}]}},
                    {"properties": {"action": {"const": "update"}}, "required": ["progress"], "not": {"anyOf": [{"required": ["title"]}, {"required": ["evidence"]}, {"required": ["summary"]}]}},
                    {"properties": {"action": {"const": "complete"}}, "required": ["evidence"], "not": {"anyOf": [{"required": ["title"]}, {"required": ["description"]}, {"required": ["success_criteria"]}, {"required": ["verification"]}, {"required": ["constraints"]}, {"required": ["progress"]}]}},
                    {"properties": {"action": {"const": "get"}}, "not": {"anyOf": [{"required": ["title"]}, {"required": ["description"]}, {"required": ["success_criteria"]}, {"required": ["verification"]}, {"required": ["constraints"]}, {"required": ["progress"]}, {"required": ["evidence"]}, {"required": ["summary"]}] }},
                    {"properties": {"action": {"const": "pause"}}, "not": {"anyOf": [{"required": ["title"]}, {"required": ["description"]}, {"required": ["success_criteria"]}, {"required": ["verification"]}, {"required": ["constraints"]}, {"required": ["progress"]}, {"required": ["evidence"]}, {"required": ["summary"]}] }},
                    {"properties": {"action": {"const": "block"}}, "not": {"anyOf": [{"required": ["title"]}, {"required": ["description"]}, {"required": ["success_criteria"]}, {"required": ["verification"]}, {"required": ["constraints"]}, {"required": ["progress"]}, {"required": ["evidence"]}, {"required": ["summary"]}] }}
                ],
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "todo".to_owned(),
            description: "Replace the session's TODO checklist with the full list of concrete steps. Include completed and pending steps along with the current step. Use at most one in_progress item. Pass an empty list to clear the checklist.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": {"type": "string", "minLength": 1},
                                "activeForm": {"type": ["string", "null"], "description": "Optional text to show while this step is active."},
                                "details": {"type": ["string", "null"]},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "blocked"]}
                            },
                            "required": ["title", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["todos"],
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "agent".to_owned(),
            description: concat!(
                "Delegate a bounded task to a subagent, or resume a cancelled, interrupted, failed, or completed subagent run by passing resume with its taskId. Match the role to the task: explorer for read-only investigation, worker for scoped edits once target files and interfaces are known, reviewer for read-only review, or call list_agents to inspect configured roles. ",
                "Explore unknown code paths before dispatching workers; do not use worker for read-only exploration or bundle open-ended investigation into a worker task. ",
                "For substantial work, pass ready independent assignments together in one tasks batch with separate write scopes. Use agent and task for a single assignment, or chain when each assignment needs the previous result. ",
                "When a subagent run is cancelled or interrupted, prefer calling agent with resume and its taskId (with an optional task instruction) so the subagent itself continues from its saved conversation and Git worktree instead of redoing its work in the parent session or starting from scratch. ",
                "Give each task its own deliverable and verification criteria. Set owns for edits. ",
                "When you need the result before you can proceed, pass background: false. ",
                "Background runs return a taskId for task_get, send_message, task_stop, and agent resume. Find a missing control by exact name with tool_search. When a completion notification is available, keep doing independent work and collect the result after it arrives. ",
                "Keep working on independent steps while they run, then review and integrate the results. ",
                "explorer runs read-only in place by default (and follows cwd, including outside Git); pass isolation: worktree when read-only work needs an isolated Git snapshot away from concurrent edits. Writable roles isolate in a Git worktree by default; set cwd and isolation: direct only for intentional in-place work. ",
                "Project-defined roles require confirmation. Child agents cannot spawn agents."
            ).to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "agent":{"type":"string"},
                    "task":{"type":"string"},
                    "resume":{"type":"string","minLength":1,"description":"Task ID of a cancelled, interrupted, failed, or completed subagent run to resume from its saved conversation and worktree."},
                    "tasks":{"type":"array","minItems":1,"maxItems":8,"items":subagent_task},
                    "chain":{"type":"array","minItems":1,"maxItems":8,"items":subagent_task},
                    "cwd":{"type":"string"},
                    "isolation":{"type":"string","enum":["direct","worktree"]},
                    "owns":{"type":"array","items":{"type":"string","minLength":1}},
                    "context":{"type":"string","enum":["fresh","fork"]},
                    "schema":{"type":"object"},
                    "agentScope":{"type":"string","enum":["user","project","both"]},
                    "background":{"type":"boolean","description":"Keep running after this tool returns. Defaults to true; pass false to wait for the result."}
                },
                "oneOf":[
                    {"required":["agent","task"],"not":{"anyOf":[{"required":["resume"]},{"required":["tasks"]},{"required":["chain"]}]}},
                    {"required":["tasks"],"not":{"anyOf":[{"required":["resume"]},{"required":["agent"]},{"required":["task"]},{"required":["chain"]},{"required":["cwd"]},{"required":["isolation"]},{"required":["owns"]},{"required":["context"]},{"required":["schema"]}]}},
                    {"required":["chain"],"not":{"anyOf":[{"required":["resume"]},{"required":["agent"]},{"required":["task"]},{"required":["tasks"]},{"required":["cwd"]},{"required":["isolation"]},{"required":["owns"]},{"required":["context"]},{"required":["schema"]}]}},
                    {"required":["resume"],"not":{"anyOf":[{"required":["agent"]},{"required":["tasks"]},{"required":["chain"]},{"required":["cwd"]},{"required":["isolation"]},{"required":["owns"]},{"required":["context"]},{"required":["schema"]}]}}
                ],
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "task_list".to_owned(),
            description: "List runs started in this session and their status. Use task_get with the taskId when you need a particular result.".to_owned(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "task_get".to_owned(),
            description: "Read a subagent by taskId, including its progress and available results. An optional timeoutMs waits briefly for the result without cancelling the task.".to_owned(),
            input_schema: json!({"type":"object","properties":{"taskId":{"type":"string","minLength":1},"timeoutMs":{"type":"integer","minimum":0,"maximum":30000}},"required":["taskId"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "task_stop".to_owned(),
            description: "Request cancellation of a running subagent task.".to_owned(),
            input_schema: json!({"type":"object","properties":{"taskId":{"type":"string","minLength":1}},"required":["taskId"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "send_message".to_owned(),
            description: "Queue input for a running subagent (taskId) or an independent Team session (session from team_session_list). Steer redirects at a turn boundary and is the default; use follow_up to start another turn when the target would otherwise stop. Keep subagent messages within that agent's role and assigned scope—do not append new exploration work to a worker. Parallel tasks runs share one inbox (whichever running child reaches a turn boundary next consumes queued input), so start tasks separately when they may need individual steering. An idle Team session wakes automatically when a message arrives (or reads queued messages on its next run when background delivery is unavailable).".to_owned(),
            input_schema: json!({"type":"object","properties":{"taskId":{"type":"string","minLength":1},"session":{"type":"string","minLength":1},"message":{"type":"string","minLength":1},"mode":{"type":"string","enum":["steer","follow_up"],"default":"steer"}},"required":["message"],"oneOf":[{"required":["taskId"]},{"required":["session"]}],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "list_agents".to_owned(),
            description: "List configured subagent definitions. Call this before agent when you do not know which role fits the task.".to_owned(),
            input_schema: json!({"type":"object","properties":{"agentScope":{"type":"string","enum":["user","project","both"]}},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "agent_workspaces".to_owned(),
            description: "List persisted isolated subagent worktrees.".to_owned(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "exit_plan_mode".to_owned(),
            description: "Leave plan mode by presenting the complete implementation plan for approval. Only available while plan mode is active. The user can approve and run, approve with automatic workspace edits, keep planning, or reject the plan. Do not call this tool before the plan is complete.".to_owned(),
            input_schema: json!({"type":"object","properties":{"plan":{"type":"string","minLength":1,"description":"The complete plan to execute, including the steps and files involved."}},"required":["plan"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "web_fetch".to_owned(),
            description: "Fetch an http(s) URL and return bounded text. HTML is converted to plain text, responses are cached for 15 minutes, and private or local addresses are refused. Read-only.".to_owned(),
            input_schema: json!({"type":"object","properties":{"url":{"type":"string","minLength":1}},"required":["url"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "web_search".to_owned(),
            description: "Search the web and return titles, URLs, and snippets. Sends the query to the configured search service; do not include secrets or private content.".to_owned(),
            input_schema: json!({"type":"object","properties":{"query":{"type":"string","minLength":1},"limit":{"type":"integer","minimum":1,"maximum":20}},"required":["query"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_session_list".to_owned(),
            description: "List the registered independent sessions in the local Team mailbox, including their session IDs, names, status, and workspace paths so teammates can see whether they share a checkout or work in separate Git worktrees. Linked Git worktrees of the same repository share the default repository team automatically.".to_owned(),
            input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_create".to_owned(),
            description: "Create a shared task for coordination across independent Team sessions. Use depends_on for prerequisite task IDs. Find teammates and their workspaces with team_session_list and coordinate through send_message with session. For parallel editing work, keep each teammate in an independent Git worktree and branch instead of editing the same checkout concurrently, and record owned files, branch, or worktree expectations in details. Teammates can claim ready tasks with team_task_claim and report completion with team_task_update.".to_owned(),
            input_schema: json!({"type":"object","properties":{"title":{"type":"string","minLength":1},"details":{"type":"string"},"depends_on":{"type":"array","items":{"type":"string"}}},"required":["title"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_update".to_owned(),
            description: "Update a shared team task's status, owner, title, or details. When completing an editing task from an independent Git worktree, include the branch name, worktree path, and verification summary in details or a handoff message.".to_owned(),
            input_schema: json!({"type":"object","properties":{"id":{"type":"string","minLength":1},"status":{"type":"string","enum":["pending","in_progress","completed","blocked"]},"owner":{"type":"string","minLength":1},"title":{"type":"string","minLength":1},"details":{"type":"string"}},"required":["id"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_claim".to_owned(),
            description: "Claim a pending, unowned shared team task whose dependencies are complete.".to_owned(),
            input_schema: json!({"type":"object","properties":{"id":{"type":"string","minLength":1}},"required":["id"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_list".to_owned(),
            description: "List shared team tasks, their owners, status, and dependencies.".to_owned(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "workflow".to_owned(),
            description: concat!(
                "Run a multi-stage subagent workflow. The script can read files and coordinate explorer, worker, and reviewer stages under their permissions. When target files or interfaces are not yet known, run explorer agents first and pass their findings to later stages; give worker agents only bounded code changes with disjoint file scopes in task and owns, not open-ended exploration. Start all ready independent steps in a stage together. ",
                "In a Git repository, single agent() steps honor their role's default isolation: explorer runs read-only in place (direct), while writable roles (worker, default) isolate in independent Git worktrees by default and deliver branches, worktree paths, and diffs without modifying the parent checkout (non-Git directories fall back to direct). Pass isolation: 'worktree' explicitly to require isolation, or isolation: 'direct' only for intentional in-place edits or when a reviewer inspects a worker's delivered worktree via cwd. ",
                "For example, map unknown context with await parallel([agent({agent: 'explorer', task: 'Trace validation callers'}), agent({agent: 'explorer', task: 'Inspect config fallback tests'})]), then delegate isolated edits with await parallel([agent({agent: 'worker', isolation: 'worktree', owns: ['src/validation.rs'], task: 'Implement validation in src/validation.rs using its existing interface'}), agent({agent: 'worker', isolation: 'worktree', owns: ['src/config.rs'], task: 'Implement the fallback in src/config.rs using its existing interface'})]). ",
                "Pass the promises from agent() to parallel before awaiting their results. Use sequential awaits or pipeline for steps that need earlier results. Use phase to label stages, and pass a short title so the workflow has a readable name. ",
                "When review may require changes, give the reviewer a schema for actionable findings. Branch on the findings inside the script, repair the affected worker worktree with cwd and isolation: 'direct', and re-review before returning. Bound the repair rounds and report any remaining findings. ",
                "For a single independent batch, use the top-level agent tool with tasks. For a simple ordered handoff, use chain. ",
                "Set cwd for each step that targets another directory or project, and schema for a JSON result (when a worktree step changes files and returns a JSON object, _worktree is attached with branch, path, patch, source_snapshot, and changed_paths). The script receives args. ",
                "Start yields a run_id. A run reports queued until it gets a worker. Use status for subagent progress, result to collect outputs, cancel to stop the run, or resume with run_id to continue a cancelled, failed, or interrupted workflow from its saved progress (reusing completed steps and resuming stopped child subagents)."
            ).to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "action":{"type":"string","enum":["start","status","result","cancel","resume"],"default":"start"},
                    "title":{"type":"string","minLength":1},
                    "script":{"type":"string","minLength":1},
                    "args":{"type":"object"},
                    "run_id":{"type":"string","minLength":1},
                    "yield_time_ms":{"type":"integer","minimum":0,"maximum":120000}
                },
                "oneOf":[
                    {"properties":{"action":{"const":"start"}},"required":["script"],"not":{"required":["run_id"]}},
                    {"properties":{"action":{"const":"result"}},"required":["action","run_id"],"not":{"anyOf":[{"required":["title"]},{"required":["script"]},{"required":["args"]}]}},
                    {"properties":{"action":{"const":"resume"}},"required":["action","run_id"],"not":{"anyOf":[{"required":["title"]},{"required":["script"]},{"required":["args"]}]}},
                    {"properties":{"action":{"enum":["status","cancel"]}},"required":["action","run_id"],"not":{"anyOf":[{"required":["title"]},{"required":["script"]},{"required":["args"]},{"required":["yield_time_ms"]}]}}
                ],
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "codemode".to_owned(),
            description: crate::codemode::create_description(&[], None, None),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "code":{"type":"string","minLength":1}
                },
                "required":["code"],
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "tool_search".to_owned(),
            description: "Find tools by exact name or the action you need. Results include tools already available and load deferred matches for the next model request. Search only for capabilities relevant to the task.".to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "query":{"type":"string","description":"Tool name or action to search for."},
                    "limit":{"type":"integer","minimum":1,"description":"Maximum number of matching tools to return. Defaults to 8."}
                },
                "required":["query"],
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        html_preview::tool_spec(),
    ]
}

/// Tools only the top-level coordinator may call. Messaging and run inspection
/// stay available to children so sibling agents can coordinate.
pub(crate) const PARENT_ONLY_TOOL_NAMES: &[&str] = &[
    "agent",
    "task_stop",
    "agent_workspaces",
    "workflow",
    "subagent",
    "team_session_list",
    "team_task_create",
    "team_task_update",
    "team_task_claim",
    "team_task_list",
    vanora_protocol::browser::TOOL_NAME,
];

/// Resolve the legacy `process` entry in tool lists to the current shell tools.
pub(crate) fn normalize_shell_tool_names(mut tools: HashSet<String>) -> HashSet<String> {
    if tools.remove("process") {
        tools.extend(["bash".to_owned(), "write_stdin".to_owned()]);
    }
    tools
}

pub(crate) fn definitions_for(allowed_tools: Option<&HashSet<String>>) -> Result<Vec<ToolSpec>> {
    let definitions = definitions();
    let Some(allowed_tools) = allowed_tools else {
        return Ok(definitions);
    };

    for name in allowed_tools {
        if PARENT_ONLY_TOOL_NAMES.contains(&name.as_str()) {
            bail!("child agents cannot invoke orchestration tool {name:?}");
        }
        if name != crate::computer_use::TOOL_NAME
            && !definitions.iter().any(|tool| tool.name == name.as_str())
        {
            bail!("subagent definition names an unsupported tool {name:?}");
        }
    }

    Ok(definitions
        .into_iter()
        .filter(|tool| allowed_tools.contains(&tool.name))
        .collect())
}

/// Whether `name` belongs to Vanora's built-in or reserved tool namespace
/// and therefore cannot be registered or shadowed by a plugin.
pub(crate) fn is_reserved_builtin_tool_name(name: &str) -> bool {
    let normalized = name.trim();
    let lower = normalized.to_ascii_lowercase();
    normalized.eq_ignore_ascii_case(SESSION_SEARCH_TOOL_NAME)
        || normalized.eq_ignore_ascii_case(host_coordination::TOOL_NAME)
        || normalized.eq_ignore_ascii_case(crate::computer_use::TOOL_NAME)
        || normalized.eq_ignore_ascii_case(vanora_protocol::browser::TOOL_NAME)
        || matches!(
            lower.as_str(),
            "glob" | "process" | "subagent" | "history" | "workflow_directory"
        )
        || is_mcp_resource_tool(&lower)
        || lower.starts_with("mcp__")
        || definitions()
            .iter()
            .any(|tool| tool.name.eq_ignore_ascii_case(normalized))
}

/// Combine the built-in catalog with tools available only in the current session.
///
/// Plugin tools are model-visible only in the top-level session; callers that
/// run codemode or a subagent pass `None` (ADR-024).
pub(crate) fn definitions_for_with_plugins(
    allowed_tools: Option<&HashSet<String>>,
    plugins: Option<&PluginManager>,
    session_search_enabled: bool,
) -> Result<Vec<ToolSpec>> {
    if plugins.is_none() && !session_search_enabled {
        return definitions_for(allowed_tools);
    }

    let mut definitions = definitions();
    if session_search_enabled {
        definitions.push(session_search::definition());
    }
    for tool in plugins.into_iter().flat_map(PluginManager::tools) {
        if is_reserved_builtin_tool_name(&tool.name)
            || definitions
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(tool.name.trim()))
        {
            bail!("plugin tool {:?} conflicts with a built-in tool", tool.name);
        }
        definitions.push(ToolSpec {
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: tool.parameters.clone(),
            constrained_sampling: None,
            execution_mode: Some(tool.execution_mode),
        });
    }

    let Some(allowed_tools) = allowed_tools else {
        return Ok(definitions);
    };
    for name in allowed_tools {
        if PARENT_ONLY_TOOL_NAMES.contains(&name.as_str()) {
            bail!("child agents cannot invoke the parent-only tool {name:?}");
        }
        if name != crate::computer_use::TOOL_NAME
            && !definitions.iter().any(|tool| tool.name == *name)
        {
            bail!("subagent definition names an unsupported tool {name:?}");
        }
    }
    Ok(definitions
        .into_iter()
        .filter(|tool| allowed_tools.contains(&tool.name))
        .collect())
}

#[allow(clippy::too_many_arguments)]
pub(crate) struct ToolExecuteContext<'a, 'publisher, PG, PT, PP, EE, PC> {
    pub call: &'a ToolCall,
    pub root: &'a Path,
    pub workspace: &'a ToolWorkspace,
    pub command_executor: &'a Arc<dyn ToolCommandExecutor>,
    pub desktop: Option<&'a crate::computer_use::DesktopTool>,
    pub permissions: &'a mut SessionPermissions,
    /// Foreground automatic reviewer; `None` falls back to human approval.
    pub reviewer: Option<&'a dyn AutoReviewer>,
    pub interaction: Option<&'a InteractionClient>,
    pub queue: Option<&'a AgentQueueHandle>,
    pub session_allowed_tools: &'a mut HashSet<String>,
    pub mcp: &'a mut McpClientManager,
    pub goal: &'a mut GoalState,
    pub todos: &'a mut TodoState,
    pub persist_goal: &'a mut PG,
    pub persist_todos: &'a mut PT,
    pub publish_preview: Option<&'a mut PreviewPublisher<'publisher>>,
    pub persist_plan: &'a mut PP,
    pub emit_event: &'a mut EE,
    pub codemode_store: &'a mut crate::codemode::CodeModeStore,
    pub workflows: &'a mut crate::workflow::WorkflowRegistry,
    pub persist_codemode_store: &'a mut PC,
    pub subagent_config: &'a SubagentConfig,
    pub background_subagents: Option<&'a BackgroundSubagentManager>,
    pub cancellation: &'a CancellationToken,
    pub allowed_tools: Option<&'a HashSet<String>>,
    pub model_image_resize: Option<&'a crate::ModelImageResizeOptions>,
    pub execution_started_at: &'a mut Option<Instant>,
    pub plugins: Option<&'a PluginManager>,
    pub session_id: &'a str,
    pub session_search: Option<(&'a crate::SessionStore, crate::SessionId)>,
    pub plugin_actions: Option<Arc<PluginActions>>,
    pub multi_user_mode: crate::multi_user::SuperAgentTurnMode,
}

pub(crate) async fn execute<PG, PT, PP, EE, PC>(
    context: ToolExecuteContext<'_, '_, PG, PT, PP, EE, PC>,
) -> ToolResult
where
    PG: FnMut(&GoalState) -> Result<()>,
    PT: FnMut(&TodoState) -> Result<()>,
    PP: FnMut(&PlanState) -> Result<()>,
    EE: FnMut(AgentEvent) -> Result<()>,
    PC: FnMut(&crate::codemode::StoreWrites) -> Result<()>,
{
    let ToolExecuteContext {
        call,
        root,
        workspace,
        command_executor,
        desktop,
        permissions,
        reviewer,
        interaction,
        queue,
        session_allowed_tools,
        mcp,
        goal,
        todos,
        persist_goal,
        persist_todos,
        publish_preview,
        persist_plan,
        emit_event,
        codemode_store,
        workflows,
        persist_codemode_store,
        subagent_config,
        background_subagents,
        cancellation,
        allowed_tools,
        model_image_resize,
        execution_started_at,
        plugins,
        session_id,
        session_search,
        plugin_actions,
        multi_user_mode,
    } = context;

    let interaction = interaction.map(|client| client.for_tool_call(&call.id));
    let interaction = interaction.as_ref();
    *execution_started_at = None;
    if let Some(message) = call.arguments_error_message() {
        return error_result(message);
    }

    if let Some(allowed_tools) = allowed_tools
        && !allowed_tools.contains(&call.name)
    {
        return error_result(format!(
            "tool error: subagent definition does not allow tool {:?}",
            call.name
        ));
    }

    let mut call = call.clone();
    coerce_call_for_known_tool(&mut call, mcp, plugins);

    let is_known_tool = (call.name == host_coordination::TOOL_NAME
        && interaction.is_some_and(InteractionClient::host_coordination_available))
        || (call.name == SESSION_SEARCH_TOOL_NAME && session_search.is_some())
        || definitions()
            .iter()
            .any(|tool| tool.name.as_str() == call.name)
        || mcp
            .definitions()
            .iter()
            .any(|tool| tool.name.as_str() == call.name)
        || plugins.is_some_and(|plugins| {
            plugins.tools().any(|tool| {
                !is_reserved_builtin_tool_name(&tool.name) && tool.name.as_str() == call.name
            })
        });
    if !is_known_tool {
        return error_result(format!("tool error: unknown tool: {}", call.name));
    }

    if let Some(plugins) = plugins {
        let mut payload = json!({
            "toolCallId": call.id,
            "toolName": call.name,
            "input": call.input,
        });
        match plugins
            .bus_with_actions(plugin_actions.clone())
            .tool_call(&mut payload, root, session_id)
            .await
        {
            Ok(decision) => {
                if decision.block {
                    return error_result(format!(
                        "tool call blocked: {}",
                        decision
                            .reason
                            .unwrap_or_else(|| "blocked by plugin".to_owned())
                    ));
                }
                if let Some(input) = decision.input {
                    call.input = input;
                    coerce_call_for_known_tool(&mut call, mcp, Some(plugins));
                }
            }
            Err(error) => {
                return error_result(format!("tool call blocked: {error:#}"));
            }
        }
    }

    let authorized = match authorize(
        &call,
        root,
        permissions,
        interaction,
        session_allowed_tools,
        cancellation,
        reviewer,
    )
    .await
    {
        Ok(authorized) => authorized,
        Err(error) => return error_result(format!("tool permission error: {error:#}")),
    };
    let call = authorized.call();
    let review = match authorized
        .review_action(workspace, background_subagents, cancellation)
        .await
    {
        Ok(review) => review,
        Err(result) => return *result,
    };
    *execution_started_at = Some(Instant::now());

    if call.name == "bash"
        && let Ok(Some(desktop_session)) = bash_desktop_session_id(&call.input)
    {
        // Keep the desktop transport and launch state off the shared tool dispatch future.
        return Box::pin(async {
            let desktop_launch = match desktop {
                Some(desktop) => desktop.process_launch(desktop_session, cancellation).await,
                None => None,
            };
            match run_shell(
                &call.input,
                root,
                command_executor.as_ref(),
                desktop_launch,
                cancellation,
                &call.id,
                emit_event,
            )
            .await
            {
                Ok(mut result) => {
                    authorized.record_bash_session(&result);
                    register_process_completion(&mut result, command_executor.as_ref(), queue)
                        .await;
                    finalize_tool_result(result)
                }
                Err(error) => error_result(format!("tool error: {error:#}")),
            }
        })
        .await;
    }

    if let Some(result) = dispatch_stateless(
        &authorized,
        root,
        workspace,
        command_executor,
        interaction,
        queue,
        mcp,
        cancellation,
        model_image_resize,
        emit_event,
    )
    .await
    {
        if let Some(read) = review.filter(|_| !result.is_error) {
            read.complete().await;
        }
        return result;
    }

    let result = match call.name.as_str() {
        host_coordination::TOOL_NAME => {
            return host_coordination::execute(
                &call.input,
                interaction,
                !permissions.plan.is_active()
                    && permissions.effective_sandbox_mode()
                        != crate::permissions::SandboxMode::ReadOnly,
            )
            .await;
        }
        SESSION_SEARCH_TOOL_NAME => {
            let Some((store, current_session)) = session_search else {
                return error_result(
                    "tool error: session_search is unavailable in this session".to_owned(),
                );
            };
            session_search::execute(&call.input, store, root, current_session).await
        }
        html_preview::TOOL_NAME => {
            return match html_preview::publish(&call.input, publish_preview) {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "exit_plan_mode" => {
            let plan = match string_arg(&call.input, "plan") {
                Ok(plan) => plan,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            permissions.plan.set_plan(plan.to_owned());
            if let Err(error) = persist_plan(&permissions.plan) {
                return error_result(format!(
                    "tool error: could not persist plan state: {error:#}"
                ));
            }
            let Some(interaction) = interaction else {
                return error_result(
                    "tool error: plan approval requires an interaction frontend".to_owned(),
                );
            };
            let request = interaction.request(InteractionKind::PlanApproval {
                plan: plan.to_owned(),
            });
            let response = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    return error_result("tool error: Operation aborted".to_owned());
                }
                response = request => response,
            };
            let decision = match response {
                Ok(InteractionResponse::Plan(decision)) => decision,
                Ok(_) => {
                    return error_result(
                        "tool error: plan approval received a response of the wrong kind"
                            .to_owned(),
                    );
                }
                Err(error) => {
                    return error_result(format!("tool error: plan approval failed: {error:#}"));
                }
            };
            match decision {
                PlanDecision::Execute => {
                    let previous = permissions.clone();
                    permissions.leave_plan_on_host();
                    if let Err(error) = persist_plan(&permissions.plan) {
                        *permissions = previous;
                        return error_result(format!(
                            "tool error: could not persist plan state: {error:#}"
                        ));
                    }
                    permissions.revoke_session_grants(session_allowed_tools);
                    return finalize_tool_result(ToolResult::text(
                        "Plan approved. Plan mode is off; continue with the work.".to_owned(),
                        false,
                    ));
                }
                PlanDecision::KeepPlanning => {
                    return finalize_tool_result(ToolResult::text(
                        "Plan kept. Continue planning; call exit_plan_mode again when the plan is ready.".to_owned(),
                        false,
                    ));
                }
                PlanDecision::Deny => {
                    return error_result(
                        "tool error: the user rejected the plan; keep planning and revise it"
                            .to_owned(),
                    );
                }
            }
        }
        "goal" => execute_goal_action(goal, &call.input),
        "todo" => todos.execute(&call.input),
        "workflow" => {
            let action = call
                .input
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("start");
            match action {
                "start" => {
                    let Some(script) = call.input.get("script").and_then(Value::as_str) else {
                        return error_result(
                            "workflow start requires a string field `script`".to_owned(),
                        );
                    };
                    let args = call.input.get("args").cloned().unwrap_or_else(|| json!({}));
                    let mut input = json!({"script": script, "args": args, "yield_time_ms": 0});
                    if let Some(title) = call.input.get("title") {
                        input["title"] = title.clone();
                    }
                    if let Some(yield_time) = call.input.get("yield_time_ms") {
                        input["yield_time_ms"] = yield_time.clone();
                    }
                    return Box::pin(crate::workflow::start(
                        workflows,
                        &call.id,
                        &input,
                        root,
                        workspace,
                        command_executor,
                        permissions,
                        interaction,
                        queue,
                        session_allowed_tools,
                        mcp,
                        emit_event,
                        subagent_config,
                        background_subagents,
                        cancellation,
                        allowed_tools,
                        model_image_resize,
                        reviewer,
                    ))
                    .await;
                }
                "status" => return crate::workflow::status(workflows, &call.input),
                "result" => {
                    return Box::pin(crate::workflow::result(
                        workflows,
                        &call.input,
                        session_allowed_tools,
                        emit_event,
                    ))
                    .await;
                }
                "cancel" => {
                    return Box::pin(crate::workflow::cancel(
                        workflows,
                        &call.input,
                        session_allowed_tools,
                        emit_event,
                    ))
                    .await;
                }
                "resume" => {
                    return Box::pin(crate::workflow::resume(
                        workflows,
                        &call.id,
                        &call.input,
                        root,
                        workspace,
                        command_executor,
                        permissions,
                        interaction,
                        queue,
                        session_allowed_tools,
                        mcp,
                        emit_event,
                        subagent_config,
                        background_subagents,
                        cancellation,
                        allowed_tools,
                        model_image_resize,
                        reviewer,
                    ))
                    .await;
                }
                other => return error_result(format!("unknown workflow action {other:?}")),
            }
        }
        "codemode" => {
            return Box::pin(crate::codemode::execute(
                &call.id,
                &call.input,
                root,
                workspace,
                command_executor,
                permissions,
                interaction,
                queue,
                session_allowed_tools,
                mcp,
                goal,
                todos,
                persist_goal,
                persist_todos,
                persist_plan,
                emit_event,
                codemode_store,
                persist_codemode_store,
                subagent_config,
                cancellation,
                allowed_tools,
                model_image_resize,
                reviewer,
            ))
            .await;
        }
        "web_fetch" => {
            return match Box::pin(web::fetch(&call.input, cancellation)).await {
                Ok(text) => finalize_tool_result(ToolResult::text(text, false)),
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "agent" => {
            return match Box::pin(run_task_tool(
                "start",
                &call.input,
                root,
                workspace,
                command_executor,
                ChildPermission::inherit_for_mode(permissions, multi_user_mode),
                interaction,
                session_allowed_tools,
                subagent_config,
                background_subagents,
                queue,
                cancellation,
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "task_get" => {
            return match Box::pin(run_task_tool(
                "result",
                &call.input,
                root,
                workspace,
                command_executor,
                ChildPermission::inherit(permissions),
                interaction,
                session_allowed_tools,
                subagent_config,
                background_subagents,
                queue,
                cancellation,
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "task_stop" => {
            return match Box::pin(run_task_tool(
                "cancel",
                &call.input,
                root,
                workspace,
                command_executor,
                ChildPermission::inherit(permissions),
                interaction,
                session_allowed_tools,
                subagent_config,
                background_subagents,
                queue,
                cancellation,
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "send_message" => {
            if let Some(target) = call.input.get("session").and_then(Value::as_str) {
                if session_id.is_empty() {
                    return error_result(
                        "Team messaging requires an identified session.".to_owned(),
                    );
                }
                // Messaging another session makes this one a member of the team, so the reply
                // has somewhere to arrive.
                let root = match subagent_config.team.ensure_joined(session_id) {
                    Ok(root) => root,
                    Err(error) => return error_result(format!("team message failed: {error:#}")),
                };
                if call.input.get("taskId").is_some() {
                    return error_result(
                        "send_message accepts either taskId or session.".to_owned(),
                    );
                }
                let Some(message) = call
                    .input
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|message| !message.trim().is_empty())
                else {
                    return error_result("send_message requires a non-empty message".to_owned());
                };
                let mode = match background_message_behavior(&call.input) {
                    Ok(PromptBehavior::Steer) => "steer",
                    Ok(PromptBehavior::FollowUp) => "follow_up",
                    Err(error) => return error_result(format!("team message failed: {error:#}")),
                };
                return match crate::team::send(&root, session_id, target, message, mode) {
                    Ok(()) => finalize_tool_result(ToolResult::text(
                        format!("Queued a message for team session {target}."),
                        false,
                    )),
                    Err(error) => error_result(format!("team message failed: {error:#}")),
                };
            }
            return match Box::pin(run_task_tool(
                "message",
                &call.input,
                root,
                workspace,
                command_executor,
                ChildPermission::inherit(permissions),
                interaction,
                session_allowed_tools,
                subagent_config,
                background_subagents,
                queue,
                cancellation,
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "list_agents" => {
            return match Box::pin(run_task_tool(
                "list",
                &call.input,
                root,
                workspace,
                command_executor,
                ChildPermission::inherit(permissions),
                interaction,
                session_allowed_tools,
                subagent_config,
                background_subagents,
                queue,
                cancellation,
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "agent_workspaces" => {
            return match Box::pin(run_task_tool(
                "workspaces",
                &call.input,
                root,
                workspace,
                command_executor,
                ChildPermission::inherit(permissions),
                interaction,
                session_allowed_tools,
                subagent_config,
                background_subagents,
                queue,
                cancellation,
            ))
            .await
            {
                Ok(result) => result,
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        "team_session_list" => {
            // Listing joins nothing: a session in no team reads the workspace's team.
            let Some(root) = subagent_config
                .team
                .current(session_id)
                .map(|(_, root)| root)
                .or_else(|| subagent_config.team.workspace_root())
            else {
                return error_result("team messaging has no data directory".to_owned());
            };
            crate::team::list(&root).map(|sessions| {
                let others = sessions
                    .into_iter()
                    .filter(|session| session.id != session_id)
                    .collect::<Vec<_>>();
                let mut output = format!("Team sessions ({})", others.len());
                for session in others {
                    output.push_str(&format!(
                        "\n- {}  {}  {}",
                        session.id,
                        session.label(),
                        match session.status {
                            crate::team::TeamSessionStatus::Working => "working",
                            crate::team::TeamSessionStatus::Idle => "idle",
                        }
                    ));
                    if let Some(workspace) = session.workspace.as_deref() {
                        output.push_str(&format!("  workspace={workspace}"));
                    }
                }
                output
            })
        }
        "team_task_create" | "team_task_update" | "team_task_claim" | "team_task_list" => {
            // Working the board makes the session a member of the team; reading it does not.
            let root = if call.name == "team_task_list" {
                subagent_config
                    .team
                    .current(session_id)
                    .map(|(_, root)| root)
                    .or_else(|| subagent_config.team.workspace_root())
                    .context("team tasks have no data directory")
            } else if session_id.is_empty() {
                Err(anyhow::anyhow!("team tasks require an identified session"))
            } else {
                subagent_config.team.ensure_joined(session_id)
            };
            let root = match root {
                Ok(root) => root,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            let result = match call.name.as_str() {
                "team_task_create" => {
                    let Some(title) = call.input.get("title").and_then(Value::as_str) else {
                        return error_result("team_task_create requires a title".to_owned());
                    };
                    let details = call
                        .input
                        .get("details")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let depends_on = call
                        .input
                        .get("depends_on")
                        .and_then(Value::as_array)
                        .map(|values| {
                            values
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    crate::team::create_task(&root, session_id, title, details, &depends_on)
                        .map(|task| format!("Created {}: {}", task.id, task.title))
                }
                "team_task_update" => {
                    let Some(id) = call.input.get("id").and_then(Value::as_str) else {
                        return error_result("team_task_update requires an id".to_owned());
                    };
                    let status = call.input.get("status").and_then(Value::as_str);
                    let owner = call.input.get("owner").and_then(Value::as_str);
                    let title = call.input.get("title").and_then(Value::as_str);
                    let details = call.input.get("details").and_then(Value::as_str);
                    crate::team::update_task(&root, id, status, owner, title, details).map(|task| {
                        if task.status == "completed" && task.created_by != session_id {
                            let _ = crate::team::send(
                                &root,
                                session_id,
                                &task.created_by,
                                &format!("Team task {} ({}) is complete.", task.id, task.title),
                                "follow_up",
                            );
                        }
                        format!("Updated {}: {} ({})", task.id, task.title, task.status)
                    })
                }
                "team_task_claim" => {
                    let Some(id) = call.input.get("id").and_then(Value::as_str) else {
                        return error_result("team_task_claim requires an id".to_owned());
                    };
                    crate::team::claim_task(&root, id, session_id)
                        .map(|task| format!("Claimed {}: {}", task.id, task.title))
                }
                _ => crate::team::list_tasks(&root).map(|tasks| {
                    let mut output = format!("Team tasks ({})", tasks.len());
                    for task in tasks {
                        output.push_str(&format!(
                            "\n- {}  {}  {}  owner={}  depends={}",
                            task.id,
                            task.status,
                            task.title,
                            task.owner.as_deref().unwrap_or("-"),
                            if task.depends_on.is_empty() {
                                "-".to_owned()
                            } else {
                                task.depends_on.join(",")
                            }
                        ));
                    }
                    output
                }),
            };
            return match result {
                Ok(content) => finalize_tool_result(ToolResult::text(content, false)),
                Err(error) => error_result(format!("team task failed: {error:#}")),
            };
        }
        "task_list" => {
            return match list_subagent_runs(
                background_subagents,
                subagent_config.request_options.session_id.as_deref(),
            ) {
                Ok((content, is_error)) => {
                    finalize_tool_result(ToolResult::text(content, is_error))
                }
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        name => {
            if !is_reserved_builtin_tool_name(name)
                && let Some(plugins) = plugins
                && plugins.tools().any(|tool| tool.name.as_str() == name)
            {
                return match plugins
                    .execute_tool_with_actions(
                        name,
                        call.input.clone(),
                        root,
                        session_id,
                        plugin_actions.clone(),
                    )
                    .await
                {
                    Ok(result) => finalize_tool_result(result),
                    Err(error) => error_result(format!("tool error: {error:#}")),
                };
            }
            Err(anyhow::anyhow!("unknown tool: {name}"))
        }
    };
    match result {
        Ok(content) => finalize_tool_result(ToolResult::text(content, false)),
        Err(error) => error_result(format!("tool error: {error:#}")),
    }
}

/// Whether a tool can run through [`execute_parallel_tool`] without borrowing
/// mutable agent-session state.
pub(crate) fn is_stateless_tool(name: &str) -> bool {
    is_mcp_resource_tool(name)
        || name.starts_with("mcp__")
        || matches!(
            name,
            "read"
                | "grep"
                | "find"
                | "ls"
                | "write"
                | "edit"
                | "bash"
                | "write_stdin"
                | "ask"
                | "lsp"
                | "lsp_diagnostics"
                | "web_fetch"
                | "web_search"
                | crate::action_review::TOOL_NAME
        )
}

/// Tools that CodeMode JavaScript snippets can dispatch.
pub(crate) fn is_codemode_tool(name: &str) -> bool {
    is_stateless_tool(name) || matches!(name, "goal" | "todo")
}

/// Execute an independent tool after the agent loop has completed its permission
/// check. The [`AuthorizedCall`] token makes the permission boundary explicit:
/// this entry point cannot dispatch a call that never passed [`authorize`].
/// Tools that borrow mutable agent-session state are rejected here.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_parallel_tool(
    authorized: AuthorizedCall,
    root: &Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    interaction: Option<&InteractionClient>,
    queue: Option<&AgentQueueHandle>,
    mcp: &McpClientManager,
    cancellation: &CancellationToken,
    model_image_resize: Option<&crate::ModelImageResizeOptions>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> ToolResult {
    if authorized.approval_lifetime.is_cancelled() {
        return error_result(
            "tool permission error: the session's permission settings changed".to_owned(),
        );
    }
    let call = authorized.call();
    if let Some(message) = call.arguments_error_message() {
        return error_result(message);
    }

    let interaction = interaction.map(|client| client.for_tool_call(&call.id));
    let review = match authorized
        .review_action(workspace, None, cancellation)
        .await
    {
        Ok(review) => review,
        Err(result) => return *result,
    };
    let result = dispatch_stateless(
        &authorized,
        root,
        workspace,
        command_executor,
        interaction.as_ref(),
        queue,
        mcp,
        cancellation,
        model_image_resize,
        emit_event,
    )
    .await
    .unwrap_or_else(|| {
        error_result(format!(
            "tool error: unsupported parallel tool: {}",
            call.name
        ))
    });
    if let Some(read) = review.filter(|_| !result.is_error) {
        read.complete().await;
    }
    result
}

/// Stack for the dedicated thread of a CodeMode `agent` call. It runs the
/// subagent machinery plus a whole nested agent loop, and an unoptimized
/// build already needs about 1.3 MiB for an agent loop on a Tokio worker,
/// close to the 2 MiB Rust gives a spawned thread by default. This matches
/// the 8 MiB the CLI gives its own threads.
const SUBAGENT_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Run one CodeMode `agent` call on a dedicated thread so its foreground
/// agent future, which is intentionally not `Send`, can run alongside other
/// nested calls.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_subagent_nested(
    call: ToolCall,
    root: PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    permission: ChildPermission,
    interaction: Option<InteractionClient>,
    session_allowed_tools: HashSet<String>,
    config: SubagentConfig,
    background_subagents: Option<BackgroundSubagentManager>,
    queue: Option<AgentQueueHandle>,
    cancellation: CancellationToken,
) -> (ToolResult, HashSet<String>) {
    let call_cancellation = CancellationToken::new();
    let call_cancellation_for_thread = call_cancellation.clone();
    let guard = CancelOnDrop(call_cancellation.clone());
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("vanora-subagent".to_owned())
        .stack_size(SUBAGENT_THREAD_STACK_BYTES);
    let spawned = thread.spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = sender.send((
                    Err(anyhow::anyhow!("create subagent runtime: {error}")),
                    HashSet::new(),
                ));
                return;
            }
        };
        let result = runtime.block_on(async move {
            let mut allowed = session_allowed_tools;
            let result = run_task_tool(
                "start",
                &call.input,
                &root,
                &workspace,
                &command_executor,
                permission,
                interaction.as_ref(),
                &mut allowed,
                &config,
                background_subagents.as_ref(),
                queue.as_ref(),
                &call_cancellation_for_thread,
            )
            .await;
            (result, allowed)
        });
        let _ = sender.send(result);
    });
    if let Err(error) = spawned {
        return (
            error_result(format!("tool error: start subagent thread: {error}")),
            HashSet::new(),
        );
    }
    let (result, allowed) = tokio::select! {
        result = receiver => result.unwrap_or_else(|_| {
            (
                Err(anyhow::anyhow!("subagent worker stopped")),
                HashSet::new(),
            )
        }),
        _ = cancellation.cancelled() => {
            call_cancellation.cancel();
            (
                Err(anyhow::anyhow!("subagent execution cancelled")),
                HashSet::new(),
            )
        }
    };
    drop(guard);
    let result = match result {
        Ok(result) => result,
        Err(error) => error_result(format!("tool error: {error:#}")),
    };
    (result, allowed)
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn register_process_completion(
    result: &mut ToolResult,
    executor: &dyn ToolCommandExecutor,
    queue: Option<&AgentQueueHandle>,
) {
    let Some(details) = result
        .details
        .as_mut()
        .filter(|details| details["status"] == "running")
    else {
        return;
    };
    let Some((id, target)) = details["sessionId"]
        .as_str()
        .zip(queue.and_then(AgentQueueHandle::background_sender))
    else {
        return;
    };
    let registered = executor
        .watch_session_completion(id, ToolCommandCompletion(target))
        .await
        .unwrap_or(false);
    if registered {
        details["completionNotification"] = json!(true);
        result
            .content
            .push_str("\nAn exit notification will arrive in this session. ");
        result.content.push_str(BACKGROUND_COMPLETION_GUIDANCE);
    }
}

/// Execute the tools that do not borrow mutable agent-session state.
///
/// Both the direct and parallel dispatch paths call this function, so
/// permission-adjacent behavior, cancellation, output limits, and error
/// formatting cannot diverge between them. Returns `None` for tools that need
/// the direct path's mutable session state.
#[allow(clippy::too_many_arguments)]
async fn dispatch_stateless(
    authorized: &AuthorizedCall,
    root: &Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    interaction: Option<&InteractionClient>,
    queue: Option<&AgentQueueHandle>,
    mcp: &McpClientManager,
    cancellation: &CancellationToken,
    model_image_resize: Option<&crate::ModelImageResizeOptions>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Option<ToolResult> {
    let call = authorized.call();
    if is_mcp_resource_tool(&call.name) {
        return Some(finalize_tool_result(
            execute_mcp_resource_tool(
                &call.name,
                &call.input,
                mcp,
                cancellation,
                call.id.starts_with("codemode-"),
            )
            .await,
        ));
    }

    let result = match call.name.as_str() {
        crate::action_review::TOOL_NAME => {
            return Some(
                authorized
                    .explicit_action_review(workspace, cancellation)
                    .await,
            );
        }
        "read" => {
            return Some(
                match read_file(&call.input, workspace, model_image_resize, cancellation).await {
                    Ok(output) => finalize_tool_result(ToolResult {
                        content: output.content,
                        is_error: false,
                        content_blocks: output.content_blocks,
                        details: output.details,
                        usage: None,
                        ordered_content: None,
                        codemode_value: None,
                    }),
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        "grep" => {
            return Some(
                match grep_files(&call.input, workspace, cancellation).await {
                    Ok((content, details)) => finalize_tool_result(ToolResult {
                        content,
                        is_error: false,
                        content_blocks: Vec::new(),
                        details,
                        usage: None,
                        ordered_content: None,
                        codemode_value: None,
                    }),
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        "find" => find_files(&call.input, workspace, cancellation).await,
        "ls" => list_directory(&call.input, workspace, cancellation).await,
        "write" => {
            if authorized.boundary == Boundary::InsideSandbox
                && let Ok(path_arg) = string_arg(&call.input, "path")
                && let Ok(resolved) = workspace
                    .file_system
                    .resolve_for_write(&workspace.root, path_arg)
                    .await
                && let Err(error) = ensure_write_target_not_protected(
                    &resolved,
                    root,
                    &authorized.additional_workspace_roots,
                    authorized.host_task_checkout.as_deref(),
                    authorized.boundary,
                )
            {
                return Some(error_result(format!("tool error: {error:#}")));
            }
            return Some(
                match write_file(&call.input, workspace, cancellation).await {
                    Ok(output) => {
                        let mut result = ToolResult::text(output.content, false);
                        result.details = output.details;
                        finalize_tool_result(result)
                    }
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        "edit" => {
            if authorized.boundary == Boundary::InsideSandbox
                && let Ok(path_arg) = string_arg(&call.input, "path")
                && let Ok(resolved) = workspace
                    .file_system
                    .resolve_for_write(&workspace.root, path_arg)
                    .await
                && let Err(error) = ensure_write_target_not_protected(
                    &resolved,
                    root,
                    &authorized.additional_workspace_roots,
                    authorized.host_task_checkout.as_deref(),
                    authorized.boundary,
                )
            {
                return Some(error_result(format!("tool error: {error:#}")));
            }
            return Some(
                match edit_file(&call.input, &call.id, workspace, cancellation, emit_event).await {
                    Ok(output) => finalize_tool_result(ToolResult {
                        content: output.content,
                        is_error: false,
                        content_blocks: Vec::new(),
                        details: Some(output.details),
                        usage: None,
                        ordered_content: None,
                        codemode_value: None,
                    }),
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        "bash" => {
            return Some(
                match run_shell(
                    &call.input,
                    root,
                    command_executor.as_ref(),
                    None,
                    cancellation,
                    &call.id,
                    emit_event,
                )
                .await
                {
                    Ok(mut result) => {
                        authorized.record_bash_session(&result);
                        register_process_completion(&mut result, command_executor.as_ref(), queue)
                            .await;
                        finalize_tool_result(result)
                    }
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        "write_stdin" => {
            return Some(
                match run_write_stdin(
                    &call.input,
                    command_executor.as_ref(),
                    cancellation,
                    &call.id,
                    emit_event,
                )
                .await
                {
                    Ok(result) => finalize_tool_result(result),
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        "web_search" => match authorized.web_search.as_ref() {
            Some(session) => Box::pin(web::search(&call.input, cancellation, session)).await,
            None => Err(anyhow::anyhow!(
                "web_search needs a session permission context"
            )),
        },
        "lsp" | "lsp_diagnostics" => {
            let Some(permissions) = authorized.language_server_permissions.as_deref() else {
                return Some(error_result(
                    "tool error: the language server tools need the permissions they were authorized under"
                        .to_owned(),
                ));
            };
            let gate = crate::lsp::StartGate::new(permissions, interaction);
            let result = if call.name == "lsp" {
                crate::lsp::execute_navigation(&call.input, workspace, cancellation, &gate).await
            } else {
                crate::lsp::execute_diagnostics(&call.input, workspace, cancellation, &gate).await
            };
            return Some(match result {
                Ok(content) => finalize_tool_result(ToolResult::text(content, false)),
                Err(error) => error_result(format!("tool error: {error:#}")),
            });
        }
        "ask" => {
            return Some(
                match ask::run(
                    &call.input,
                    interaction,
                    authorized.host_task_checkout.is_some(),
                )
                .await
                {
                    Ok(result) => finalize_tool_result(result),
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        name if name.starts_with("mcp__") => {
            return Some(finalize_tool_result(
                mcp.call_tool(name, &call.input, cancellation).await,
            ));
        }
        _ => return None,
    };
    Some(match result {
        Ok(content) => finalize_tool_result(ToolResult::text(content, false)),
        Err(error) => error_result(format!("tool error: {error:#}")),
    })
}

/// Proof that a tool call passed the permission boundary.
///
/// Both dispatch entry points require this token before any tool can run.
pub(crate) struct AuthorizedCall {
    call: ToolCall,
    boundary: Boundary,
    approval_lifetime: CancellationToken,
    host_task_checkout: Option<PathBuf>,
    additional_workspace_roots: Arc<[PathBuf]>,
    shell_sessions: crate::permissions::ShellSessionTracker,
    bash_sandbox_mode: crate::permissions::SandboxMode,
    bash_escalated: bool,
    /// The permissions an `lsp` call was authorized under. The call itself
    /// only reads, but a language server it starts runs outside the shell
    /// sandbox, so starting one is decided where the server is chosen.
    language_server_permissions: Option<Box<SessionPermissions>>,
    web_search: Option<SearchSession>,
    action_review: ActionReview,
    proposal_permissions: Option<Box<SessionPermissions>>,
}

impl AuthorizedCall {
    fn new(call: &ToolCall, permissions: &SessionPermissions, boundary: Boundary) -> Self {
        let bash_escalated = !permissions.sandbox_active
            || sandbox_permissions(&call.input) == Some("require_escalated");
        Self {
            call: call.clone(),
            boundary,
            approval_lifetime: permissions.approval_lifetime.clone(),
            host_task_checkout: permissions.host_task_checkout.clone(),
            additional_workspace_roots: Arc::clone(&permissions.additional_workspace_roots),
            shell_sessions: permissions.shell_sessions.clone(),
            bash_sandbox_mode: permissions.effective_sandbox_mode(),
            bash_escalated,
            language_server_permissions: matches!(call.name.as_str(), "lsp" | "lsp_diagnostics")
                .then(|| Box::new(permissions.clone())),
            web_search: (call.name == "web_search").then(|| permissions.web_search.clone()),
            action_review: permissions.action_review.clone(),
            proposal_permissions: (call.name == crate::action_review::TOOL_NAME)
                .then(|| Box::new(permissions.clone())),
        }
    }

    pub(crate) fn with_action_review_origin(mut self, origin: Origin) -> Self {
        self.action_review = self.action_review.with_origin(origin);
        self
    }

    pub(crate) async fn observe_action(&self, cancellation: &CancellationToken) {
        self.action_review
            .preflight(&self.call, None, false, cancellation)
            .await;
    }

    async fn review_action(
        &self,
        workspace: &ToolWorkspace,
        background_subagents: Option<&BackgroundSubagentManager>,
        cancellation: &CancellationToken,
    ) -> std::result::Result<Option<PendingRead>, Box<ToolResult>> {
        if !self.action_review.enabled() {
            return Ok(None);
        }
        let root = workspace.action_review_root();
        let overlapping_delegation = if self.call.name == "agent"
            && let Ok(parsed) = parse_subagent_invocation(&self.call.input)
            && invocation_tasks(&parsed.invocation)
                .iter()
                .any(|task| !task.owns.is_empty())
        {
            let runs = background_subagents
                .map(BackgroundSubagentManager::runs)
                .unwrap_or_default();
            crate::subagent_request::invocation_owns_overlap_warning(
                &parsed.invocation,
                &runs,
                None,
            )
            .is_some()
        } else {
            false
        };
        let review = self
            .action_review
            .preflight(
                &self.call,
                root.as_deref(),
                overlapping_delegation,
                cancellation,
            )
            .await;
        if cancellation.is_cancelled() || self.approval_lifetime.is_cancelled() {
            return Err(Box::new(error_result(
                "Operation aborted before execution.".to_owned(),
            )));
        }
        if let Some(suggestion) = review.suggestion {
            let mut result = ToolResult::text(
                format!(
                    "Action review: {} The action was paused. Reissue the same call once to continue, or skip it.",
                    suggestion.reason,
                ),
                true,
            );
            result.details = Some(json!({"actionReview": suggestion}));
            return Err(Box::new(result));
        }
        Ok(review.read)
    }

    async fn explicit_action_review(
        &self,
        workspace: &ToolWorkspace,
        cancellation: &CancellationToken,
    ) -> ToolResult {
        if !self.action_review.enabled() {
            return error_result("Action review is disabled.".to_owned());
        }
        let input = &self.call.input;
        let details = match input.get("tool") {
            None if input.get("arguments").is_none() => json!(self.action_review.recent()),
            Some(Value::String(name)) if valid_action_review_target(name) => {
                let arguments = input.get("arguments").cloned().unwrap_or_else(|| json!({}));
                if !arguments.is_object() {
                    return error_result("Action review arguments must be an object.".to_owned());
                }
                let proposal = ToolCall {
                    id: self.call.id.clone(),
                    name: name.clone(),
                    input: arguments,
                    arguments_error: None,
                };
                // Reviewing a proposal can identify a useful snapshot only if the
                // proposed tool would already have access without another approval.
                let root = workspace.action_review_root().filter(|root| {
                    self.proposal_permissions
                        .as_ref()
                        .is_some_and(|permissions| {
                            matches!(
                                authorize_without_wait(
                                    &proposal,
                                    root,
                                    permissions,
                                    &HashSet::new()
                                ),
                                Ok(Some(_))
                            )
                        })
                });
                let Some(record) = self
                    .action_review
                    .explicit(&proposal, root.as_deref(), cancellation)
                    .await
                else {
                    return error_result("Action review is busy or was cancelled.".to_owned());
                };
                json!(record)
            }
            _ => {
                return error_result(
                    "Supply a valid tool name and its proposed arguments.".to_owned(),
                );
            }
        };
        let mut result = ToolResult::text(details.to_string(), false);
        result.details = Some(json!({"actionReview": details}));
        finalize_tool_result(result)
    }

    fn record_bash_session(&self, result: &ToolResult) {
        let Some(details) = result.details.as_ref() else {
            return;
        };
        if details["status"] != "running" {
            return;
        }
        let Some(session_id) = details["sessionId"].as_str() else {
            return;
        };
        self.shell_sessions.record(
            session_id,
            crate::permissions::ShellSessionConfinement {
                escalated: self.bash_escalated,
                sandbox_mode: self.bash_sandbox_mode,
            },
        );
    }

    pub(crate) fn call(&self) -> &ToolCall {
        &self.call
    }

    pub(crate) fn into_call(self) -> ToolCall {
        self.call
    }
}

fn valid_action_review_target(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != crate::action_review::TOOL_NAME
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Authorize calls that can proceed without a review or user decision.
pub(crate) fn authorize_without_wait(
    call: &ToolCall,
    root: &Path,
    permissions: &SessionPermissions,
    session_allowed_tools: &HashSet<String>,
) -> Result<Option<AuthorizedCall>> {
    if permissions.approval_lifetime.is_cancelled() {
        bail!("the session's permission settings changed");
    }
    let (boundary, pending) = check_authorization(call, root, permissions, session_allowed_tools)?;
    Ok(pending
        .is_none()
        .then(|| AuthorizedCall::new(call, permissions, boundary)))
}

pub(crate) async fn authorize(
    call: &ToolCall,
    root: &Path,
    permissions: &mut SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    reviewer: Option<&dyn AutoReviewer>,
) -> Result<AuthorizedCall> {
    let boundary = tokio::select! {
        biased;
        _ = permissions.approval_lifetime.cancelled() => bail!("the session's permission settings changed"),
        result = authorize_current(
            call,
            root,
            permissions,
            interaction,
            session_allowed_tools,
            cancellation,
            reviewer,
        ) => result?,
    };
    Ok(AuthorizedCall::new(call, permissions, boundary))
}

async fn authorize_current(
    call: &ToolCall,
    root: &Path,
    permissions: &SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    reviewer: Option<&dyn AutoReviewer>,
) -> Result<Boundary> {
    let (boundary, pending) = check_authorization(call, root, permissions, session_allowed_tools)?;
    let Some(pending) = pending else {
        return Ok(boundary);
    };

    if let (Some(review_boundary), Some(reviewer)) = (pending.review_boundary, reviewer) {
        let permission_call = PermissionCall::new(&call.name, &call.input);
        let request = ReviewRequest::new(
            &permission_call,
            review_boundary,
            permissions.effective_axes(),
        );
        match reviewer.review(&request).await {
            ReviewDecision::Allow => return Ok(boundary),
            ReviewDecision::Ask => {}
            ReviewDecision::Deny => bail!("automatic review denied the tool call"),
        }
    }

    request_permission(
        call,
        interaction,
        &pending.permission_key,
        session_allowed_tools,
        cancellation,
        &pending.reason,
        pending.prefix,
    )
    .await?;
    Ok(boundary)
}

struct PendingAuthorization {
    permission_key: String,
    reason: String,
    prefix: Option<ProposedExecGrant>,
    review_boundary: Option<Boundary>,
}

fn check_authorization(
    call: &ToolCall,
    root: &Path,
    permissions: &SessionPermissions,
    session_allowed_tools: &HashSet<String>,
) -> Result<(Boundary, Option<PendingAuthorization>)> {
    if call.name == "web_search" && !permissions.web_search.enabled() {
        bail!("web_search is disabled");
    }
    if call.name == "write_stdin" && call.input.get("sandboxPermissions").is_some() {
        bail!(
            "write_stdin does not accept sandboxPermissions and uses the existing session permissions"
        );
    }
    if call.name == "bash" {
        bash_desktop_session_id(&call.input)?;
        sandbox_permissions_arg(&call.input)?;
    }
    if call.name == "exit_plan_mode" {
        let permission_call = PermissionCall::new(&call.name, &call.input);
        if let Some(rule) = permissions.rules.deny_match(&permission_call) {
            bail!("denied by permission rule {rule}");
        }
        if !permissions.plan.is_active() {
            bail!("exit_plan_mode is only available while plan mode is active");
        }
        return Ok((Boundary::InsideSandbox, None));
    }
    // CodeMode gates every nested tool, model call, and store write with this
    // same permission state, so the outer script container itself is not a
    // side effect. Deny and ask rules still apply to the container.
    if matches!(call.name.as_str(), "codemode" | "tool_search") {
        let permission_call = PermissionCall::new(&call.name, &call.input);
        if let Some(rule) = permissions.rules.deny_match(&permission_call) {
            bail!("denied by permission rule {rule}");
        }
        if permissions.rules.ask_match(&permission_call).is_some() {
            if let Some(denial) = permissions
                .effective_axes()
                .approval
                .approval_denial(crate::permissions::ApprovalKind::Rule)
            {
                bail!("an ask rule matches this tool ({denial})");
            }
            return Ok((
                Boundary::InsideSandbox,
                Some(PendingAuthorization {
                    permission_key: session_permission_key(
                        call,
                        root,
                        permissions,
                        Boundary::InsideSandbox,
                    ),
                    reason: "an ask rule matches this tool".to_owned(),
                    prefix: None,
                    review_boundary: None,
                }),
            ));
        }
        return Ok((Boundary::InsideSandbox, None));
    }

    let workspace_path = if matches!(call.name.as_str(), "write" | "edit") {
        call.input["path"].as_str().and_then(|path| {
            workspace_relative_absolute_path(root, path).or_else(|| {
                permissions
                    .additional_workspace_roots
                    .iter()
                    .find_map(|root| workspace_relative_absolute_path(root, path))
            })
        })
    } else {
        None
    };
    // Match workspace path rules against the same name for both spellings.
    // Keep the original call for execution and approval details.
    let policy_input = workspace_path.as_ref().map(|path| json!({"path": path}));
    let permission_call =
        PermissionCall::new(&call.name, policy_input.as_ref().unwrap_or(&call.input));
    let mut boundary = permission_boundary(call, permissions);
    if boundary == Boundary::OutsideSandbox
        && workspace_path
            .as_deref()
            .is_some_and(|path| !names_project_config(path))
    {
        boundary = Boundary::InsideSandbox;
    }
    if call.name == "workflow_directory"
        && boundary == Boundary::OutsideSandbox
        && call.input["path"].as_str().is_some_and(|path| {
            let simplified = dunce::simplified(Path::new(path));
            let simplified_root = dunce::simplified(root);
            !is_protected_path(simplified)
                && simplified
                    .strip_prefix(simplified_root)
                    .is_ok_and(|relative| {
                        relative.components().all(|component| {
                            matches!(
                                component,
                                std::path::Component::Normal(_) | std::path::Component::CurDir
                            )
                        }) && !names_project_config(relative)
                    })
        })
    {
        boundary = Boundary::InsideSandbox;
    }
    if boundary == Boundary::OutsideSandbox
        && let Some(checkout) = &permissions.host_task_checkout
        && classify_tool(&call.name, &call.input) == ToolCapability::FileWrite
    {
        if !call
            .input
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| task_path_within_checkout(root, checkout, path))
        {
            bail!("Host task file writes must stay within the task workspace");
        }
        // File tools verify the canonical path against the checkout before writing.
        boundary = Boundary::InsideSandbox;
    }
    let decision = decide(&permission_call, &permissions.context(boundary));
    match decision.action {
        DecisionAction::Allow => return Ok((boundary, None)),
        DecisionAction::Deny => bail!("{}", decision.reason),
        DecisionAction::Ask | DecisionAction::Review => {}
    }

    // A session grant skips the ordinary approval, but never an explicit ask
    // rule: rules are the user's standing policy for this exact call.
    let permission_key = session_permission_key(call, root, permissions, boundary);
    let mut prefix = None;
    if permissions.rules.ask_match(&permission_call).is_none() {
        let scope = ExecApprovalScope::for_call(call, root, permissions, boundary);
        if session_allowed_tools.contains(&permission_key)
            || scope
                .as_ref()
                .is_some_and(|scope| scope.is_granted(session_allowed_tools))
        {
            return Ok((boundary, None));
        }
        prefix = scope.and_then(|scope| scope.proposed_grant(&call.input));
    }

    Ok((
        boundary,
        Some(PendingAuthorization {
            permission_key,
            reason: decision.reason,
            prefix,
            review_boundary: (decision.action == DecisionAction::Review).then_some(boundary),
        }),
    ))
}

struct ProposedExecGrant {
    key: String,
    prefix: Vec<String>,
}

struct ExecApprovalScope<'a> {
    root: &'a Path,
    boundary: Boundary,
    permissions: &'a SessionPermissions,
    escalation: &'a str,
    desktop_session: Option<&'a str>,
    words: Vec<&'a str>,
}

impl<'a> ExecApprovalScope<'a> {
    fn for_call(
        call: &'a ToolCall,
        root: &'a Path,
        permissions: &'a SessionPermissions,
        boundary: Boundary,
    ) -> Option<Self> {
        if call.name != "bash" {
            return None;
        }
        let words = crate::permissions::literal_exec_words(call.input.get("command")?.as_str()?)?;
        Some(Self {
            root,
            boundary,
            permissions,
            escalation: sandbox_permissions(&call.input).unwrap_or("use_default"),
            desktop_session: bash_desktop_session_id(&call.input).ok()?,
            words,
        })
    }

    fn key(&self, prefix: &[&str]) -> String {
        grant_key(
            "exec-prefix",
            "bash",
            self.root,
            self.permissions,
            self.boundary,
            &(self.escalation, self.desktop_session, prefix),
        )
    }

    fn is_granted(&self, grants: &HashSet<String>) -> bool {
        (2..=self.words.len().min(8))
            .any(|length| grants.contains(&self.key(&self.words[..length])))
    }

    fn proposed_grant(&self, input: &Value) -> Option<ProposedExecGrant> {
        let prefix = input
            .get("prefixRule")?
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?;
        if !(2..=8).contains(&prefix.len()) || !self.words.starts_with(&prefix) {
            return None;
        }
        Some(ProposedExecGrant {
            key: self.key(&prefix),
            prefix: prefix.into_iter().map(str::to_owned).collect(),
        })
    }
}

async fn request_permission(
    call: &ToolCall,
    interaction: Option<&InteractionClient>,
    permission_key: &str,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    reason: &str,
    prefix: Option<ProposedExecGrant>,
) -> Result<()> {
    let interaction = interaction.ok_or_else(|| {
        anyhow::anyhow!(
            "tool {:?} requires permission ({reason}), but no interaction frontend is connected",
            call.name
        )
    })?;
    let interaction = interaction.for_tool_call(&call.id);
    let permission_request = interaction.request(InteractionKind::Permission {
        tool_name: call.name.clone(),
        input: crate::browser::approval_input(call),
        reason: Some(reason.to_owned()),
        prefix_rule: prefix.as_ref().map(|grant| grant.prefix.clone()),
        requested_by: None,
        owner_only: false,
    });
    // Every permission prompt is cancellable. write/edit settle after
    // cancellation, so an uncancellable prompt would keep an aborted turn
    // waiting for an answer that can no longer be used.
    let response = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        response = permission_request => response,
    }
    .context("permission request failed; refusing to run the tool")?;

    match response {
        InteractionResponse::Permission(PermissionDecision::AllowOnce) => Ok(()),
        InteractionResponse::Permission(PermissionDecision::AllowSession) => {
            session_allowed_tools.insert(permission_key.to_owned());
            Ok(())
        }
        InteractionResponse::Permission(PermissionDecision::AllowPrefix) => {
            let grant = prefix.context("this approval did not offer a command prefix")?;
            session_allowed_tools.insert(grant.key);
            Ok(())
        }
        InteractionResponse::Permission(PermissionDecision::Deny) => Err(anyhow::Error::msg(
            format!("user denied permission to run tool {:?}", call.name),
        )),
        InteractionResponse::Answer(_) | InteractionResponse::Answers(_) => {
            Err(anyhow::Error::msg(format!(
                "permission request for tool {:?} received an answer",
                call.name
            )))
        }
        InteractionResponse::Plan(_) => Err(anyhow::Error::msg(format!(
            "permission request for tool {:?} received a plan decision",
            call.name
        ))),
        InteractionResponse::HostCoordination(_) => {
            bail!("permission request received a Host coordination response")
        }
    }
}

/// Report how much confinement the caller can enforce for this call.
///
/// The answer describes the confinement this call would leave, not a
/// sandboxed/unsandboxed property of the tool. Shell commands are confined by
/// the OS sandbox when it is running; file writes are confined to the
/// workspace; reads follow the sandbox's read view. MCP, subagent, and CodeMode
/// calls do not run inside the shell sandbox and have nothing to leave.
pub(crate) fn permission_boundary(call: &ToolCall, permissions: &SessionPermissions) -> Boundary {
    if let Some(path) = call.input.get("path").and_then(Value::as_str)
        && is_protected_path(Path::new(path))
    {
        return Boundary::ProtectedPath;
    }

    match classify_tool(&call.name, &call.input) {
        ToolCapability::ReadOnly | ToolCapability::State => Boundary::InsideSandbox,
        ToolCapability::Mcp | ToolCapability::Subagent | ToolCapability::Desktop => {
            Boundary::InsideSandbox
        }
        ToolCapability::FileWrite => match call.input.get("path").and_then(Value::as_str) {
            Some(path)
                if path_stays_in_workspace(Path::new(path))
                    && !names_project_config(Path::new(path)) =>
            {
                Boundary::InsideSandbox
            }
            _ => Boundary::OutsideSandbox,
        },
        ToolCapability::Shell => {
            if sandbox_permissions(&call.input) == Some("require_escalated") {
                return Boundary::OutsideSandbox;
            }
            if !permissions.sandbox_active {
                return Boundary::SandboxUnavailable;
            }
            if call.name == "write_stdin" {
                let session_id = call.input.get("sessionId").and_then(Value::as_str);
                let current_mode = permissions.effective_sandbox_mode();
                if let Some(record) =
                    session_id.and_then(|id| permissions.shell_session_confinement(id))
                {
                    if record.escalated || record.sandbox_mode.is_more_permissive_than(current_mode)
                    {
                        return Boundary::OutsideSandbox;
                    }
                } else if !session_id.is_some_and(|id| id.starts_with("sbx-"))
                    || current_mode == crate::permissions::SandboxMode::ReadOnly
                {
                    return Boundary::OutsideSandbox;
                }
            }
            Boundary::InsideSandbox
        }
        ToolCapability::Other => Boundary::OutsideSandbox,
    }
}

/// A workspace-relative path with no `..` component stays inside the file
/// tools' confinement.
///
/// The file layer strips one leading `@` and expands `~` to the home
/// directory, so those forms are judged after the same normalization: a `~`
/// path segment names a path outside the workspace even though it is not
/// absolute. A bare `~` inside a longer file name (`~notes.txt`) stays a
/// workspace-relative file, matching [`crate::tool_fs`] path expansion.
///
/// Relative means every component is a name or `.`. On Windows a path can
/// leave the workspace without being absolute: `\Users\x` and `/tmp/x` have
/// a root and no drive, and `C:x` has a drive and no root. The file layer
/// joins the first to the workspace's drive root and resolves the second
/// against the process's folder on that drive, so both are outside.
fn path_stays_in_workspace(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let text = text.strip_prefix('@').unwrap_or(&text);
    if text == "~" || text.starts_with("~/") {
        return false;
    }
    #[cfg(windows)]
    if text.starts_with("~\\") {
        return false;
    }
    Path::new(text).components().all(|component| {
        matches!(
            component,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    })
}

/// Whether `path` lies in the project's `.vanora` folder. What is there
/// configures Vanora itself for this project (language servers, MCP servers,
/// agents, permission rules), so a write there needs the same approval as a
/// write outside the workspace, even though it stays inside it.
fn names_project_config(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let text = text.strip_prefix('@').unwrap_or(&text);
    Path::new(text).components().any(|component| {
        matches!(component, std::path::Component::Normal(name)
            if name.to_string_lossy().eq_ignore_ascii_case(".vanora"))
    })
}

/// Refuse a file-tool target that policy protects after path resolution.
///
/// The policy sees only the request string, so an in-workspace symlink such as
/// `evil -> .env` passes the request check and resolves to a protected path.
/// File tools call this with their resolved target before touching the file.
pub(crate) fn ensure_target_not_protected(path: &crate::tool_fs::ToolPath) -> Result<()> {
    if is_protected_path(Path::new(path.as_str())) {
        bail!("path is protected by permission policy (.git or .env)");
    }
    Ok(())
}

/// Refuse a resolved write/edit target that points into `.git`, `.env`, or
/// (when the call was authorized only as `InsideSandbox`) project `.vanora`
/// configuration.
pub(crate) fn ensure_write_target_not_protected(
    path: &crate::tool_fs::ToolPath,
    root: &Path,
    additional_roots: &[PathBuf],
    host_task_checkout: Option<&Path>,
    boundary: Boundary,
) -> Result<()> {
    ensure_target_not_protected(path)?;
    if boundary == Boundary::InsideSandbox
        && target_in_project_config(
            Path::new(path.as_str()),
            root,
            additional_roots,
            host_task_checkout,
        )
    {
        bail!(
            "path resolves into project configuration (.vanora) without outside-sandbox authorization"
        );
    }
    Ok(())
}

fn target_in_project_config(
    target: &Path,
    root: &Path,
    additional_roots: &[PathBuf],
    host_task_checkout: Option<&Path>,
) -> bool {
    let simplified_target = dunce::simplified(target);
    for base in std::iter::once(root)
        .chain(host_task_checkout)
        .chain(additional_roots.iter().map(PathBuf::as_path))
    {
        if let Ok(relative) = simplified_target.strip_prefix(dunce::simplified(base)) {
            return names_project_config(relative);
        }
        if let Ok(canonical_base) = base.canonicalize()
            && let Ok(relative) = simplified_target.strip_prefix(dunce::simplified(&canonical_base))
        {
            return names_project_config(relative);
        }
    }
    names_project_config(simplified_target)
}

fn sandbox_permissions(input: &Value) -> Option<&str> {
    input.get("sandboxPermissions").and_then(Value::as_str)
}

pub(crate) fn permission_mode_for(permissions: &SessionPermissions) -> PermissionMode {
    match permissions.effective_sandbox_mode() {
        crate::permissions::SandboxMode::ReadOnly => PermissionMode::ReadOnly,
        crate::permissions::SandboxMode::DangerFullAccess => PermissionMode::Allow,
        crate::permissions::SandboxMode::WorkspaceWrite => PermissionMode::Ask,
    }
}

#[cfg(test)]
fn is_side_effecting(call: &ToolCall) -> bool {
    match call.name.as_str() {
        // Enumerate the known read-only tools explicitly. Unknown tools,
        // future tools, MCP calls, and unrecognized action variants fail closed
        // through the permission gate instead of being treated as read-only.
        // The control tools only change session-owned goal, TODO, and CodeMode
        // state. CodeMode gates nested tools, store writes, and model calls
        // internally, so the outer call does not need a second prompt.
        "read"
        | "grep"
        | "find"
        | "ls"
        | SESSION_SEARCH_TOOL_NAME
        | "ask"
        | "goal"
        | "todo"
        | "codemode"
        | "lsp"
        | "lsp_diagnostics"
        | "list_mcp_resources"
        | "list_mcp_resource_templates"
        | "read_mcp_resource" => false,
        // Treat only output inspection as read-only. Fail closed for missing
        // or future action variants so adding a process operation cannot
        // accidentally bypass the permission guard.
        "write_stdin" => classify_tool(&call.name, &call.input) != ToolCapability::ReadOnly,
        "subagent" => !matches!(
            call.input.get("action").and_then(Value::as_str),
            Some("list" | "workspaces" | "status" | "wait" | "result")
        ),
        _ => true,
    }
}

fn session_permission_key(
    call: &ToolCall,
    root: &Path,
    permissions: &SessionPermissions,
    boundary: Boundary,
) -> String {
    let mut input = call.input.clone();
    if call.name == "workflow_directory"
        && let Some(args) = input.as_object_mut()
    {
        args.remove("agent");
    }
    if call.name == "bash"
        && let Some(args) = input.as_object_mut()
    {
        // These fields describe the requested approval but do not affect execution.
        args.remove("justification");
        args.remove("prefixRule");
        for field in ["desktopSessionId", "timeout", "yieldMs", "tty"] {
            if args.get(field).is_some_and(Value::is_null) {
                args.remove(field);
            }
        }
        if args
            .get("sandboxPermissions")
            .is_some_and(|value| value.is_null() || value == "use_default")
        {
            args.remove("sandboxPermissions");
        }
    }
    input.sort_all_objects();
    grant_key("exact", &call.name, root, permissions, boundary, &input)
}

pub(crate) fn grant_key(
    kind: &str,
    tool: &str,
    root: &Path,
    permissions: &SessionPermissions,
    boundary: Boundary,
    scope: &impl serde::Serialize,
) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    // Keep full arguments out of the in-memory cache and encode the working
    // directory losslessly, including paths that are not UTF-8.
    let encoded = serde_json::to_vec(&(
        tool,
        root.as_os_str().as_encoded_bytes(),
        permissions.effective_axes(),
        permissions.plan.is_active(),
        permissions.sandbox_active,
        boundary,
        scope,
    ))
    .expect("approval scope can be encoded as JSON");
    let mut key = format!("{kind}:");
    for byte in Sha256::digest(encoded).iter() {
        write!(key, "{byte:02x}").expect("write approval key");
    }
    key
}

fn is_mcp_resource_tool(name: &str) -> bool {
    matches!(
        name,
        "list_mcp_resources" | "list_mcp_resource_templates" | "read_mcp_resource"
    )
}

async fn execute_mcp_resource_tool(
    name: &str,
    input: &Value,
    mcp: &McpClientManager,
    cancellation: &CancellationToken,
    include_structured_result: bool,
) -> ToolResult {
    let result = match name {
        "list_mcp_resources" => {
            let server = match optional_string_arg(input, "server") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            let cursor = match optional_string_arg(input, "cursor") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            mcp.list_resources(server, cursor, cancellation).await
        }
        "list_mcp_resource_templates" => {
            let server = match optional_string_arg(input, "server") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            let cursor = match optional_string_arg(input, "cursor") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            mcp.list_resource_templates(server, cursor, cancellation)
                .await
        }
        "read_mcp_resource" => {
            let server = match string_arg(input, "server") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            let uri = match string_arg(input, "uri") {
                Ok(value) => value,
                Err(error) => return error_result(format!("tool error: {error:#}")),
            };
            match mcp.read_resource(server, uri, cancellation).await {
                Ok(result) => {
                    return mcp_resource_read_result(
                        server,
                        uri,
                        result,
                        include_structured_result,
                    )
                    .await;
                }
                Err(error) => Err(error),
            }
        }
        _ => return error_result(format!("tool error: unknown MCP resource tool {name:?}")),
    };

    match result {
        Ok(value) => {
            let content =
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
            ToolResult {
                content,
                is_error: false,
                content_blocks: Vec::new(),
                details: include_structured_result.then(|| json!({"mcpResourceResult": value})),
                usage: None,
                ordered_content: None,
                codemode_value: None,
            }
        }
        Err(error) => error_result(format!("MCP resource request failed: {error:#}")),
    }
}

async fn mcp_resource_read_result(
    server: &str,
    uri: &str,
    result: Value,
    include_structured_result: bool,
) -> ToolResult {
    let Some(contents) = result.get("contents").and_then(Value::as_array) else {
        return error_result("MCP resources/read result has no contents array".to_owned());
    };

    let mut blocks = Vec::with_capacity(contents.len());
    for resource in contents {
        if resource.get("text").is_some() {
            blocks.push(json!({"type": "resource", "resource": resource}));
            continue;
        }
        let mime_type = resource
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream");
        if mime_type.starts_with("image/") || crate::mcp::mcp_is_text_mime_type(mime_type) {
            blocks.push(json!({"type": "resource", "resource": resource}));
            continue;
        }

        let Some(encoded) = resource.get("blob").and_then(Value::as_str) else {
            blocks.push(json!({"type": "resource", "resource": resource}));
            continue;
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let bytes = match STANDARD.decode(encoded) {
            Ok(bytes) => bytes,
            Err(error) => {
                return error_result(format!(
                    "MCP resource {uri:?} from server {server:?} contains invalid base64 data: {error}"
                ));
            }
        };
        let mut file = match TempFileBuilder::new()
            .prefix("vanora-mcp-resource-")
            .tempfile()
        {
            Ok(file) => file,
            Err(error) => {
                return error_result(format!("could not save MCP binary resource: {error}"));
            }
        };
        if let Err(error) = file.as_file_mut().write_all(&bytes) {
            return error_result(format!("could not save MCP binary resource: {error}"));
        }
        let path = match file.keep() {
            Ok((file, path)) => {
                drop(file);
                path
            }
            Err(error) => {
                return error_result(format!(
                    "could not retain MCP binary resource: {}",
                    error.error
                ));
            }
        };
        let resource_uri = resource.get("uri").and_then(Value::as_str).unwrap_or(uri);
        blocks.push(json!({
            "type": "text",
            "text": format!(
                "[binary resource {resource_uri} ({mime_type}) saved to {}]",
                path.display()
            )
        }));
    }

    let converted = crate::mcp::mcp_result_content(&json!({"content": blocks})).await;
    let content =
        if converted.content.is_empty() || converted.content == "MCP tool returned no content" {
            format!("Read resource {uri:?} from MCP server {server:?}.")
        } else {
            format!(
                "Read resource {uri:?} from MCP server {server:?}:\n{}",
                converted.content
            )
        };
    ToolResult {
        content,
        is_error: converted.is_error,
        content_blocks: converted.content_blocks,
        details: include_structured_result.then(|| {
            json!({
                "mcpResourceResult": {
                    "server": server,
                    "uri": uri,
                    "contents": contents
                }
            })
        }),
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

fn optional_string_arg<'a>(input: &'a Value, name: &str) -> Result<Option<&'a str>> {
    match input.get(name) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => bail!("tool field {name:?} must be a string"),
    }
}

pub(crate) type SubagentStartObserver = Arc<dyn Fn(&str) + Send + Sync>;

/// What a child agent inherits from the session that starts it.
///
/// The axes travel with the rules so a child cannot end up with the parent's
/// sandbox but somebody else's policy.
#[derive(Clone)]
pub(crate) struct ChildPermission {
    axes: crate::permissions::PermissionAxes,
    rules: PermissionRules,
    approval_lifetime: CancellationToken,
    web_search: SearchSession,
    action_review: ActionReview,
    multi_user_privacy: bool,
    read_only_subagents_only: bool,
    pub(crate) workflow: Option<crate::subagent_runtime::WorkflowSubagents>,
    pub(crate) on_task_started: Option<SubagentStartObserver>,
}

impl ChildPermission {
    pub(crate) fn inherit(permissions: &SessionPermissions) -> Self {
        Self::inherit_for_mode(
            permissions,
            crate::multi_user::SuperAgentTurnMode::SingleUser,
        )
    }

    pub(crate) fn inherit_for_mode(
        permissions: &SessionPermissions,
        mode: crate::multi_user::SuperAgentTurnMode,
    ) -> Self {
        Self {
            axes: permissions.effective_axes(),
            rules: permissions.rules.clone(),
            approval_lifetime: permissions.approval_lifetime.clone(),
            web_search: permissions.web_search.clone(),
            action_review: permissions.action_review.with_origin(Origin::Subagent),
            multi_user_privacy: permissions.multi_user_privacy,
            read_only_subagents_only: matches!(mode, crate::multi_user::SuperAgentTurnMode::Advise),
            workflow: None,
            on_task_started: None,
        }
    }
}

/// Saved progress used when resuming a stopped, interrupted, failed, or
/// completed subagent run under its original `task_id`.
#[derive(Clone, Debug)]
pub(super) struct SubagentResumePlan {
    pub shared_worktree_container: Option<PathBuf>,
    pub step_snapshots: Vec<crate::subagent_runtime::SubagentStepSnapshot>,
    pub steps: Vec<crate::subagent_runtime::SubagentStepCheckpoint>,
    pub follow_up_task: Option<String>,
}

impl SubagentResumePlan {
    fn from_checkpoint(
        checkpoint: crate::subagent_runtime::SubagentRunCheckpoint,
        follow_up_task: Option<String>,
    ) -> Self {
        Self {
            shared_worktree_container: checkpoint.shared_worktree_container,
            step_snapshots: checkpoint.step_snapshots,
            steps: checkpoint.steps,
            follow_up_task,
        }
    }

    pub(super) fn completed_step(&self, index: usize) -> Option<(String, Option<Value>)> {
        let step = self.step_snapshots.get(index)?;
        if step.status != crate::subagent_runtime::SubagentStepStatus::Completed {
            return None;
        }
        let saved = self.steps.get(index);
        let output = saved
            .and_then(|saved| saved.completed_output.clone())
            .or_else(|| step.output.clone())
            .unwrap_or_default();
        let value = saved
            .and_then(|saved| saved.completed_value.clone())
            .or_else(|| step.value.clone());
        Some((output, value))
    }

    pub(super) fn step_checkpoint(
        &self,
        index: usize,
    ) -> Option<&crate::subagent_runtime::SubagentStepCheckpoint> {
        self.steps.get(index)
    }

    pub(super) fn prompt_override(&self, index: usize) -> Option<String> {
        let has_messages = self
            .steps
            .get(index)
            .is_some_and(|saved| !saved.messages.is_empty());
        if !has_messages {
            return None;
        }
        Some(self.follow_up_task.clone().unwrap_or_else(|| {
            "Execution was interrupted. Continue your assigned task from your current progress and workspace state without repeating completed work.".to_owned()
        }))
    }
}

fn parse_subagent_resume(
    input: &Value,
) -> Result<(String, Option<String>, crate::subagents::AgentScope)> {
    let object = input
        .as_object()
        .context("subagent resume invocation must be a JSON object")?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "resume" | "task" | "background" | "agentScope"
        ) {
            bail!("field {key:?} cannot be combined with `resume`");
        }
    }
    let task_id = object
        .get("resume")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .context("`resume` must be a non-empty taskId string")?
        .to_owned();
    let follow_up_task = match object.get("task") {
        None => None,
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        Some(_) => bail!("optional `task` on resume must be a non-empty string"),
    };
    let agent_scope = match object.get("agentScope") {
        None => crate::subagents::AgentScope::Both,
        Some(Value::String(scope)) => match scope.as_str() {
            "user" => crate::subagents::AgentScope::User,
            "project" => crate::subagents::AgentScope::Project,
            "both" => crate::subagents::AgentScope::Both,
            other => bail!("unsupported agentScope {other:?}"),
        },
        Some(_) => bail!("`agentScope` must be a string"),
    };
    Ok((task_id, follow_up_task, agent_scope))
}

/// A child's permissions: the parent's axes and rules, with `sandbox_active`
/// taken from the executor that will actually run the child's commands.
fn child_session_permissions(
    permission: &ChildPermission,
    command_executor: &dyn ToolCommandExecutor,
) -> SessionPermissions {
    let mut child = SessionPermissions::from_axes(
        permission.axes,
        permission.rules.clone(),
        command_executor.confinement().is_sandboxed(),
    );
    child.sandbox_refusal = command_executor.sandbox_refusal().map(str::to_owned);
    child.approval_lifetime = permission.approval_lifetime.clone();
    child.web_search = permission.web_search.child();
    child.action_review = permission.action_review.clone();
    child.multi_user_privacy = permission.multi_user_privacy;
    child
}

#[derive(Default)]
struct SubagentToolMetadata {
    task_id: Option<String>,
    value: Option<Value>,
    snapshot: Option<BackgroundSubagentSnapshot>,
}

#[allow(clippy::too_many_arguments)]
async fn run_subagents(
    input: &Value,
    root: &Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permission: ChildPermission,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    queue: Option<&AgentQueueHandle>,
    cancellation: &CancellationToken,
    metadata: &mut SubagentToolMetadata,
) -> Result<(String, bool)> {
    if permission.approval_lifetime.is_cancelled() {
        bail!("the session's permission settings changed");
    }
    let action = input.get("action").and_then(Value::as_str);
    match action {
        Some("list") => return list_subagents(input, config),
        Some("workspaces") => {
            let managed_root = config
                .agent_user_dir
                .parent()
                .context("subagent isolation requires a configured Vanora data directory")?
                .join("subagent-worktrees");
            return Ok((
                crate::subagent_workspace::list_managed_workspaces(&managed_root)?,
                false,
            ));
        }
        Some("status") => {
            validate_background_control_input(input, "status")?;
            let manager = background_subagents
                .context("background subagent lifecycle is unavailable in this agent")?;
            let task_id = background_task_id(input)?;
            let snapshot = manager.snapshot(task_id)?;
            ensure_subagent_belongs_to_session(
                task_id,
                snapshot.parent_session_id.as_deref(),
                config.request_options.session_id.as_deref(),
            )?;
            return Ok((format_background_snapshot(&snapshot, false), false));
        }
        Some("cancel") => {
            validate_background_control_input(input, "cancel")?;
            let manager = background_subagents
                .context("background subagent lifecycle is unavailable in this agent")?;
            let task_id = background_task_id(input)?;
            let existing = manager.snapshot(task_id)?;
            ensure_subagent_belongs_to_session(
                task_id,
                existing.parent_session_id.as_deref(),
                config.request_options.session_id.as_deref(),
            )?;
            let snapshot = manager.cancel(task_id)?;
            let content = if snapshot.status == BackgroundSubagentStatus::Cancelling {
                format!(
                    "Cancellation requested for background subagent task {}.",
                    snapshot.task_id
                )
            } else {
                format_background_snapshot(&snapshot, false)
            };
            return Ok((content, false));
        }
        Some("message") => {
            validate_background_control_input(input, "message")?;
            let manager = background_subagents
                .context("background subagent lifecycle is unavailable in this agent")?;
            let task_id = background_task_id(input)?;
            let existing = manager.snapshot(task_id)?;
            ensure_subagent_belongs_to_session(
                task_id,
                existing.parent_session_id.as_deref(),
                config.request_options.session_id.as_deref(),
            )?;
            let message = input
                .get("message")
                .and_then(Value::as_str)
                .context("subagent message action requires a non-empty message")?;
            let behavior = background_message_behavior(input)?;
            let outcome = manager.message(task_id, message, behavior)?;
            return Ok((
                format_background_message_outcome(task_id, behavior, outcome),
                outcome != BackgroundSubagentMessageOutcome::Accepted,
            ));
        }
        Some(action @ ("result" | "wait")) => {
            validate_background_control_input(input, action)?;
            let manager = background_subagents
                .context("background subagent lifecycle is unavailable in this agent")?;
            let task_id = background_task_id(input)?;
            let existing = manager.snapshot(task_id)?;
            ensure_subagent_belongs_to_session(
                task_id,
                existing.parent_session_id.as_deref(),
                config.request_options.session_id.as_deref(),
            )?;
            let timeout_ms = input
                .get("timeoutMs")
                .map(|value| {
                    value
                        .as_u64()
                        .filter(|timeout| {
                            *timeout <= MAX_BACKGROUND_SUBAGENT_WAIT.as_millis() as u64
                        })
                        .context("subagent wait timeoutMs must be an integer from 0 to 30000")
                })
                .transpose()?
                .unwrap_or_default()
                .min(1_000);
            let snapshot = if timeout_ms == 0 {
                existing
            } else {
                match manager
                    .wait(
                        task_id,
                        cancellation,
                        Some(Duration::from_millis(timeout_ms)),
                    )
                    .await?
                {
                    Some(snapshot) => snapshot,
                    None => manager.snapshot(task_id)?,
                }
            };
            let is_error = matches!(
                snapshot.status,
                BackgroundSubagentStatus::Failed
                    | BackgroundSubagentStatus::Cancelled
                    | BackgroundSubagentStatus::Interrupted
            );
            let content = format_background_snapshot(&snapshot, true);
            metadata.task_id = Some(snapshot.task_id.clone());
            metadata.snapshot = Some(snapshot);
            return Ok((content, is_error));
        }
        Some("start") | None => {}
        Some(other) => bail!("unknown subagent action {other:?}"),
    }

    let mut invocation_input = input.clone();
    let fields = invocation_input
        .as_object_mut()
        .context("subagent invocation must be a JSON object")?;
    fields.remove("action");
    let background = input
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let (parsed, resume_request) = if invocation_input.get("resume").is_some() {
        let (resume_task_id, follow_up_task, agent_scope) =
            parse_subagent_resume(&invocation_input)?;
        let manager =
            background_subagents.context("subagent resume requires an active subagent manager")?;
        let (prior_snapshot, checkpoint) = manager.inspect_for_resume(
            &resume_task_id,
            config.request_options.session_id.as_deref(),
        )?;
        if prior_snapshot.status == BackgroundSubagentStatus::Completed && follow_up_task.is_none()
        {
            metadata.task_id = Some(prior_snapshot.task_id.clone());
            metadata.snapshot = Some(prior_snapshot.clone());
            return Ok((format_background_snapshot(&prior_snapshot, true), false));
        }
        let reopen_completed = prior_snapshot.status == BackgroundSubagentStatus::Completed;
        let parsed = crate::subagent_request::ParsedSubagentInvocation {
            invocation: checkpoint.invocation(),
            agent_scope,
        };
        (
            parsed,
            Some((resume_task_id, follow_up_task, reopen_completed)),
        )
    } else {
        (parse_subagent_invocation(&invocation_input)?, None)
    };
    let (definitions, project_agent_names) = discover_agent_catalog_with_extras(
        &config.agent_user_dir,
        &config.agent_project_dir,
        parsed.agent_scope,
        &config.plugin_subagent_paths,
    )?;
    let tasks = invocation_tasks(&parsed.invocation);
    for task in &tasks {
        if !definitions.contains_key(&task.agent) {
            bail!(
                "subagent {:?} was not found in the selected {:?} agent scope",
                task.agent,
                parsed.agent_scope
            );
        }
    }
    for task in &tasks {
        let definition = definitions
            .get(&task.agent)
            .expect("task definitions were validated");
        let resolved = config.resolve_subagent_model(definition);
        config.validate_subagent_model(&resolved).with_context(|| {
            format!(
                "subagent {:?} model {:?} ({}) is unavailable",
                task.agent,
                resolved.model,
                resolved.source.label()
            )
        })?;
    }

    for task in &tasks {
        if let Some(definition) = definitions.get(&task.agent) {
            crate::subagents::validate_definition_isolation(definition)?;
        }
    }
    let requested_project_agents = tasks
        .iter()
        .filter(|task| project_agent_names.contains(&task.agent))
        .map(|task| task.agent.clone())
        .collect::<std::collections::BTreeSet<_>>();
    if !requested_project_agents.is_empty() {
        confirm_project_agents(
            &requested_project_agents,
            &definitions,
            input,
            &permission,
            interaction,
            session_allowed_tools,
            cancellation,
        )
        .await?;
    }

    if cancellation.is_cancelled() {
        bail!("subagent invocation was cancelled before launch");
    }
    let running_runs = background_subagents
        .map(BackgroundSubagentManager::runs)
        .unwrap_or_default();
    let excluded_task_id = resume_request
        .as_ref()
        .map(|(task_id, _, _)| task_id.as_str());
    let owns_warning = crate::subagent_request::invocation_owns_overlap_warning(
        &parsed.invocation,
        &running_runs,
        excluded_task_id,
    );
    let task_count = tasks.len();
    if action == Some("start") && background {
        let manager = background_subagents
            .context("background subagent lifecycle is unavailable in this agent")?;
        let interaction = interaction.map(InteractionClient::for_background);
        let invocation = parsed.invocation;
        let config_for_job = config.clone();
        let root = root.to_path_buf();
        let workspace = workspace.clone();
        let command_executor = Arc::clone(command_executor);
        let child_manager = manager.clone();
        let mut grants = session_allowed_tools.clone();
        let workflow = permission.workflow.clone();
        let on_task_started = permission.on_task_started.clone();
        let (task_id, verb) =
            if let Some((resume_task_id, follow_up_task, reopen_completed)) = resume_request {
                let task_id = manager.resume_owned(
                    &resume_task_id,
                    reopen_completed,
                    workflow.as_ref(),
                    move |context, checkpoint| async move {
                        let (task_cancellation, inbox, run) = context.into_parts();
                        let resume_plan =
                            SubagentResumePlan::from_checkpoint(checkpoint, follow_up_task);
                        let (output, is_error, _) = Box::pin(dispatch_subagent_work(
                            invocation,
                            definitions,
                            root,
                            workspace,
                            command_executor,
                            config_for_job,
                            permission,
                            interaction,
                            &mut grants,
                            task_cancellation,
                            Some(&inbox),
                            Some(&child_manager),
                            Some(run),
                            Some(&resume_plan),
                        ))
                        .await?;
                        Ok(BackgroundSubagentResult {
                            output: limit_output(output),
                            is_error,
                        })
                    },
                )?;
                (task_id, "Resumed")
            } else {
                let start = subagent_start(
                    &invocation,
                    &invocation_tasks(&invocation),
                    &definitions,
                    config,
                );
                let task_id =
                    manager.start_owned(start, workflow.as_ref(), move |context| async move {
                        let (task_cancellation, inbox, run) = context.into_parts();
                        let (output, is_error, _) = Box::pin(dispatch_subagent_work(
                            invocation,
                            definitions,
                            root,
                            workspace,
                            command_executor,
                            config_for_job,
                            permission,
                            interaction,
                            &mut grants,
                            task_cancellation,
                            Some(&inbox),
                            Some(&child_manager),
                            Some(run),
                            None,
                        ))
                        .await?;
                        Ok(BackgroundSubagentResult {
                            output: limit_output(output),
                            is_error,
                        })
                    })?;
                (task_id, "Started")
            };
        if let Some(observer) = &on_task_started {
            observer(&task_id);
        }
        metadata.task_id = Some(task_id.clone());
        let mut content = format!(
            "{verb} background subagent task {task_id} ({task_count} task(s)). Use `task_get` to collect its result, `send_message` to steer it, or `task_stop` to cancel it. Pass taskId `{task_id}`."
        );
        if let Some(target) = queue.and_then(AgentQueueHandle::background_sender)
            && target.watch(subagent_completion(manager.subscribe(), task_id))
        {
            content.push_str(" A completion notification will arrive in this session. ");
            content.push_str(BACKGROUND_COMPLETION_GUIDANCE);
        }
        if let Some(warning) = &owns_warning {
            content.push_str("\n\n");
            content.push_str(warning);
        }
        return Ok((content, false));
    }

    // A foreground run is registered too, so frontends can follow, steer and
    // stop it while the turn waits on it. Its cancellation follows the turn's,
    // and stopping it from a frontend ends only the run.
    let (registration, resume_plan) =
        if let Some((resume_task_id, follow_up_task, reopen_completed)) = resume_request {
            let manager = background_subagents
                .context("subagent resume requires an active subagent manager")?;
            let mut captured_checkpoint = None;
            let mut begin = || {
                let (registration, checkpoint) = manager.begin_resumed_foreground_run(
                    &resume_task_id,
                    reopen_completed,
                    cancellation,
                )?;
                captured_checkpoint = Some(checkpoint);
                Ok(registration)
            };
            let registration = match &permission.workflow {
                Some(workflow) => workflow.register(begin)?,
                None => begin()?,
            };
            let checkpoint = captured_checkpoint.expect("resumed foreground checkpoint");
            (
                Some(registration),
                Some(SubagentResumePlan::from_checkpoint(
                    checkpoint,
                    follow_up_task,
                )),
            )
        } else {
            let registration = background_subagents
                .map(|manager| {
                    let start = subagent_start(&parsed.invocation, &tasks, &definitions, config);
                    let begin = || manager.begin_foreground_run(start, cancellation);
                    match &permission.workflow {
                        Some(workflow) => workflow.register(begin),
                        None => begin(),
                    }
                })
                .transpose()?;
            (registration, None)
        };
    let run_cancellation = registration.as_ref().map_or_else(
        || cancellation.clone(),
        |registration| registration.cancellation.clone(),
    );
    // The child's whole agent loop runs inside this call. Keep its state on the
    // heap, off the stack of whatever polls the parent's turn.
    let run = registration
        .as_ref()
        .map(|registration| registration.run.clone());
    let inbox = registration
        .as_ref()
        .map(|registration| &registration.inbox);
    metadata.task_id = run.as_ref().map(|run| run.task_id().to_owned());
    if let (Some(observer), Some(task_id)) =
        (&permission.on_task_started, metadata.task_id.as_deref())
    {
        observer(task_id);
    }
    let result = Box::pin(dispatch_subagent_work(
        parsed.invocation,
        definitions,
        root.to_path_buf(),
        workspace.clone(),
        Arc::clone(command_executor),
        config.clone(),
        permission.clone(),
        interaction.cloned(),
        session_allowed_tools,
        run_cancellation.clone(),
        inbox,
        background_subagents,
        run,
        resume_plan.as_ref(),
    ))
    .await;
    let was_cancelled = run_cancellation.is_cancelled();
    let settled = if let Some(registration) = &registration {
        let run = &registration.run;
        let snapshot = match &result {
            Ok((output, any_error, _)) => run.settle(
                if was_cancelled {
                    BackgroundSubagentStatus::Cancelled
                } else if *any_error {
                    BackgroundSubagentStatus::Failed
                } else {
                    BackgroundSubagentStatus::Completed
                },
                Some(output.clone()),
                if *any_error {
                    Some("one or more subagent tasks failed".to_owned())
                } else {
                    None
                },
            ),
            Err(error) => run.settle(
                if was_cancelled {
                    BackgroundSubagentStatus::Cancelled
                } else {
                    BackgroundSubagentStatus::Failed
                },
                None,
                Some(format!("{error:#}")),
            ),
        };
        // The run is over; this also ends the task that forwarded the turn's
        // cancellation to it.
        run_cancellation.cancel();
        Some(snapshot)
    } else {
        None
    };
    if was_cancelled && let Some(snapshot) = settled {
        let task_id = snapshot.task_id.clone();
        metadata.task_id = Some(task_id.clone());
        metadata.snapshot = Some(snapshot.clone());
        return Ok((
            format!(
                "Subagent task {task_id} was cancelled before completion. Call `agent` with `resume: \"{task_id}\"` to continue it from its saved conversation and worktree.\n\n{}",
                format_background_snapshot(&snapshot, true)
            ),
            true,
        ));
    }
    let (mut output, any_error, value) = result?;
    metadata.value = value;
    if let Some(warning) = &owns_warning {
        output.push_str("\n\n");
        output.push_str(warning);
    }
    Ok((output, any_error))
}

#[allow(clippy::too_many_arguments)]
async fn run_task_tool(
    action: &str,
    input: &Value,
    root: &Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permission: ChildPermission,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    queue: Option<&AgentQueueHandle>,
    cancellation: &CancellationToken,
) -> Result<ToolResult> {
    let mut input = input.clone();
    if let Some(object) = input.as_object_mut() {
        object.insert("action".to_owned(), json!(action));
    }
    let mut metadata = SubagentToolMetadata::default();
    let (content, is_error) = run_subagents(
        &input,
        root,
        workspace,
        command_executor,
        permission,
        interaction,
        session_allowed_tools,
        config,
        background_subagents,
        queue,
        cancellation,
        &mut metadata,
    )
    .await?;
    let mut result = ToolResult::text(content, is_error);
    result.codemode_value = metadata.value;
    if let Some(task_id) = metadata.task_id {
        result.details = Some(json!({"taskId": task_id}));
    }
    if let Some(snapshot) = metadata.snapshot {
        let details = result.details.get_or_insert_with(|| json!({}));
        details["status"] = json!(snapshot.status);
        details["steps"] = json!(snapshot.steps);
    }
    Ok(finalize_tool_result(result))
}

async fn subagent_completion(
    mut runs: tokio::sync::watch::Receiver<Vec<BackgroundSubagentSnapshot>>,
    task_id: String,
) -> Option<String> {
    loop {
        let status = runs
            .borrow_and_update()
            .iter()
            .find(|run| run.task_id == task_id)?
            .status;
        if status.is_terminal() {
            return Some(format!(
                "Background subagent task {task_id} is {}. Use task_get to collect its result.",
                status.as_str()
            ));
        }
        runs.changed().await.ok()?;
    }
}

fn subagent_belongs_to_session(owner: Option<&str>, caller: Option<&str>) -> bool {
    match (
        owner.filter(|id| !id.is_empty()),
        caller.filter(|id| !id.is_empty()),
    ) {
        (Some(owner), Some(caller)) => owner == caller,
        _ => true,
    }
}

fn ensure_subagent_belongs_to_session(
    task_id: &str,
    owner: Option<&str>,
    caller: Option<&str>,
) -> Result<()> {
    if !subagent_belongs_to_session(owner, caller) {
        bail!("subagent task {task_id:?} belongs to another session");
    }
    Ok(())
}

fn list_subagent_runs(
    background_subagents: Option<&BackgroundSubagentManager>,
    caller_session_id: Option<&str>,
) -> Result<(String, bool)> {
    let manager = background_subagents
        .context("background subagent lifecycle is unavailable in this agent")?;
    let runs: Vec<_> = manager
        .runs()
        .into_iter()
        .filter(|run| {
            subagent_belongs_to_session(run.parent_session_id.as_deref(), caller_session_id)
        })
        .collect();
    let mut output = format!("Subagent runs ({}):", runs.len());
    for run in runs {
        let status = match run.status {
            BackgroundSubagentStatus::Running => "running",
            BackgroundSubagentStatus::Cancelling => "cancelling",
            BackgroundSubagentStatus::Completed => "completed",
            BackgroundSubagentStatus::Failed => "failed",
            BackgroundSubagentStatus::Cancelled => "cancelled",
            BackgroundSubagentStatus::Interrupted => "interrupted",
        };
        let agent = run
            .steps
            .first()
            .map(|step| step.agent.as_str())
            .unwrap_or("-");
        output.push_str(&format!(
            "\n- {}  {}  {}  {}/{} done",
            run.task_id,
            status,
            agent,
            run.steps
                .iter()
                .filter(|step| step.status.is_terminal())
                .count(),
            run.steps.len()
        ));
    }
    Ok((output, false))
}

fn validate_background_control_input(input: &Value, action: &str) -> Result<()> {
    let object = input
        .as_object()
        .context("subagent lifecycle input must be a JSON object")?;
    let allowed_fields: &[&str] = match action {
        "wait" | "result" => &["action", "taskId", "timeoutMs"],
        "message" => &["action", "taskId", "message", "mode"],
        _ => &["action", "taskId"],
    };
    if let Some(field) = object
        .keys()
        .find(|field| !allowed_fields.contains(&field.as_str()))
    {
        bail!("unknown subagent {action} field {field:?}");
    }
    if object.get("action").and_then(Value::as_str) != Some(action) {
        bail!("subagent lifecycle action must be {action:?}");
    }
    background_task_id(input)?;
    if let Some(value) = object.get("timeoutMs")
        && action == "wait"
        && value
            .as_u64()
            .is_none_or(|value| value > MAX_BACKGROUND_SUBAGENT_WAIT.as_millis() as u64)
    {
        bail!("subagent wait timeoutMs must be an integer from 0 to 30000");
    }
    if action == "message" {
        if object
            .get("message")
            .and_then(Value::as_str)
            .is_none_or(|message| message.trim().is_empty())
        {
            bail!("subagent message action requires a non-empty message");
        }
        background_message_behavior(input)?;
    }
    Ok(())
}

fn background_message_behavior(input: &Value) -> Result<PromptBehavior> {
    match input.get("mode") {
        None => Ok(PromptBehavior::Steer),
        Some(Value::String(mode)) => match mode.as_str() {
            "steer" => Ok(PromptBehavior::Steer),
            "follow_up" => Ok(PromptBehavior::FollowUp),
            _ => bail!("subagent message mode must be `steer` or `follow_up`"),
        },
        Some(_) => bail!("subagent message mode must be a string"),
    }
}

fn format_background_message_outcome(
    task_id: &str,
    behavior: PromptBehavior,
    outcome: BackgroundSubagentMessageOutcome,
) -> String {
    match outcome {
        BackgroundSubagentMessageOutcome::Accepted => match behavior {
            PromptBehavior::Steer => format!(
                "Message accepted for background subagent task {task_id}; it will be delivered after the current assistant/tool turn and before the next model request."
            ),
            PromptBehavior::FollowUp => format!(
                "Follow-up accepted for background subagent task {task_id}; it will be delivered when the task would otherwise stop, starting another turn."
            ),
        },
        BackgroundSubagentMessageOutcome::Interrupted => format!(
            "Background subagent task {task_id} is interrupted and cannot receive messages; execution was not resumed after restart. Call `agent` with `resume: \"{task_id}\"` to resume it."
        ),
        BackgroundSubagentMessageOutcome::NotRunning(status) => format!(
            "Background subagent task {task_id} is {} and cannot receive messages. Call `agent` with `resume: \"{task_id}\"` to resume or continue it.",
            status.as_str()
        ),
    }
}

fn background_task_id(input: &Value) -> Result<&str> {
    input
        .get("taskId")
        .and_then(Value::as_str)
        .filter(|task_id| !task_id.trim().is_empty())
        .context("subagent lifecycle action requires a non-empty taskId")
}

fn format_background_snapshot(
    snapshot: &BackgroundSubagentSnapshot,
    include_output: bool,
) -> String {
    let mut output = format!(
        "Background subagent task {} is {}.",
        snapshot.task_id,
        snapshot.status.as_str()
    );
    if let Some(error) = &snapshot.error {
        output.push_str(&format!("\nError: {error}"));
    }
    for step in &snapshot.steps {
        output.push_str("\n- ");
        output.push_str(&format_subagent_step_progress(step, snapshot.status));
    }
    if include_output && let Some(result) = &snapshot.output {
        output.push_str("\n\n");
        output.push_str(result);
    }
    output
}

pub(crate) fn format_subagent_step_progress(
    step: &crate::subagent_runtime::SubagentStepSnapshot,
    run_status: BackgroundSubagentStatus,
) -> String {
    use std::fmt::Write as _;

    let status = if run_status == BackgroundSubagentStatus::Cancelling && !step.status.is_terminal()
    {
        "cancelling"
    } else {
        step.status.as_str()
    };
    let mut progress = format!(
        "{} {} ({} turns, {} tool calls)",
        step.agent, status, step.turns, step.tool_calls
    );
    let prompt = step
        .prompt
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(96)
        .collect::<String>();
    if !prompt.is_empty() {
        let _ = write!(progress, " · {prompt}");
    }
    if let Some(cwd) = &step.cwd {
        let _ = write!(progress, " · cwd {}", cwd.display());
    }
    if !step.owns.is_empty() {
        let _ = write!(progress, " · owns [{}]", step.owns.join(", "));
    }
    if let Some(activity) = &step.activity {
        let _ = write!(progress, " · {activity}");
    }
    if let Some(last) = step.log.last() {
        let _ = write!(progress, " · last event: {last}");
    }
    if let Some(at) = step
        .last_progress_at_ms
        .filter(|_| !step.status.is_terminal())
    {
        let idle = crate::subagent_runtime::now_ms().saturating_sub(at) / 1_000;
        let _ = write!(progress, " · last progress {idle}s ago");
    }
    progress
}

#[allow(clippy::too_many_arguments)]
async fn execute_subagent_work(
    invocation: SubagentInvocation,
    definitions: BTreeMap<String, SubagentDefinition>,
    root: PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    config: SubagentConfig,
    permission: ChildPermission,
    interaction: Option<InteractionClient>,
    cancellation: CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    run: Option<RunHandle>,
    resume: Option<&SubagentResumePlan>,
) -> Result<(String, bool)> {
    let background_subagents = background_subagents.cloned();
    let unisolated = invocation_tasks(&invocation).iter().all(|task| {
        definitions
            .get(&task.agent)
            .is_some_and(|definition| definition.isolation == crate::SubagentIsolation::None)
    });
    if unisolated {
        return execute_unisolated_work(
            invocation,
            definitions,
            root,
            workspace,
            command_executor,
            config,
            permission,
            interaction,
            cancellation,
            inbox,
            background_subagents.as_ref(),
            run,
            resume,
        )
        .await;
    }
    let step = |index: usize| run.as_ref().map(|run| run.step(index));
    let managed_root = config
        .agent_user_dir
        .parent()
        .context("subagent isolation requires a configured Vanora data directory")?
        .join("subagent-worktrees");
    if cancellation.is_cancelled() {
        bail!("subagent execution cancelled before workspace isolation");
    }

    match invocation {
        SubagentInvocation::Parallel(tasks) => {
            // Every parallel child creates its own branch/worktree. A failed
            // setup is a task error; it never falls back to the parent tree.
            let results = execute_indexed_subagent_invocation(
                &SubagentInvocation::Parallel(tasks),
                |index, task| {
                    let completed = resume.and_then(|plan| plan.completed_step(index));
                    let step = step(index);
                    let step_resume = resume.and_then(|plan| plan.step_checkpoint(index));
                    let prompt_override = resume.and_then(|plan| plan.prompt_override(index));
                    let definition = definitions.get(&task.agent).cloned();
                    let root = root.clone();
                    let workspace = workspace.clone();
                    let command_executor = Arc::clone(&command_executor);
                    let config = config.clone();
                    let managed_root = managed_root.clone();
                    let interaction = interaction.clone();
                    let cancellation = cancellation.clone();
                    let background_subagents = background_subagents.clone();
                    let permission = permission.clone();
                    async move {
                        if let Some((output, _)) = completed {
                            return Ok(output);
                        }
                        let definition = definition.ok_or_else(|| {
                            anyhow::anyhow!("subagent {:?} was not found", task.agent)
                        })?;
                        let isolated = IsolatedSubagentWorkspace::reopen_or_prepare(
                            step_resume.and_then(|saved| saved.worktree_container.as_deref()),
                            &root,
                            &workspace,
                            &command_executor,
                            &managed_root,
                        )
                        .await
                        .with_context(|| {
                            format!(
                                "subagent {:?} was not started because an isolated Git worktree could not be created",
                                task.agent
                            )
                        });
                        let isolated = match isolated {
                            Ok(isolated) => isolated,
                            Err(error) => {
                                // The step never started its agent; say why on the step.
                                if let Some(step) = &step {
                                    step.finished(&Err(format!("{error:#}")), cancellation.is_cancelled());
                                }
                                return Err(error);
                            }
                        };
                        if let Some(step) = &step {
                            step.set_worktree(isolated.container_path().to_path_buf());
                        }
                        let result = run_isolated_subagent_task(
                            task,
                            definition,
                            &isolated,
                            &config,
                            &permission,
                            interaction.as_ref(),
                            &cancellation,
                            inbox,
                            background_subagents.as_ref(),
                            step,
                            step_resume.map(|saved| saved.messages.as_slice()),
                            prompt_override,
                        )
                        .await;
                        let delivery = match isolated.finish().await {
                            Ok(delivery) => delivery,
                            Err(error) => isolated.failure_delivery(&format!("{error:#}")),
                        };
                        match result {
                            Ok(output) => Ok(format!("{output}\n\n{delivery}")),
                            Err(error) => Err(anyhow::anyhow!("{error:#}\n\n{delivery}")),
                        }
                    }
                },
            )
            .await?;
            let (output, any_error) = format_subagent_results(results, &definitions, &config);
            Ok((output, any_error))
        }
        invocation @ (SubagentInvocation::Single(_) | SubagentInvocation::Chain(_)) => {
            // Single and chained tasks share one isolated branch. This keeps
            // chain output visible to the next task without exposing the
            // parent's working tree.
            let isolated = IsolatedSubagentWorkspace::reopen_or_prepare(
                resume.and_then(|plan| plan.shared_worktree_container.as_deref()),
                &root,
                &workspace,
                &command_executor,
                &managed_root,
            )
            .await
            .context(
                "subagent was not started because an isolated Git worktree could not be created",
            )?;
            if let Some(run) = &run {
                run.set_shared_worktree(isolated.container_path().to_path_buf());
            }
            let results = execute_indexed_subagent_invocation(&invocation, |index, task| {
                let completed = resume.and_then(|plan| plan.completed_step(index));
                let step = step(index);
                let step_resume = resume.and_then(|plan| plan.step_checkpoint(index));
                let prompt_override = resume.and_then(|plan| plan.prompt_override(index));
                let definition = definitions.get(&task.agent).cloned();
                let isolated = isolated.clone();
                let config = config.clone();
                let interaction = interaction.clone();
                let cancellation = cancellation.clone();
                let background_subagents = background_subagents.clone();
                let permission = permission.clone();
                async move {
                    if let Some((output, _)) = completed {
                        return Ok(output);
                    }
                    let definition = definition.ok_or_else(|| {
                        anyhow::anyhow!("subagent {:?} was not found", task.agent)
                    })?;
                    run_isolated_subagent_task(
                        task,
                        definition,
                        &isolated,
                        &config,
                        &permission,
                        interaction.as_ref(),
                        &cancellation,
                        inbox,
                        background_subagents.as_ref(),
                        step,
                        step_resume.map(|saved| saved.messages.as_slice()),
                        prompt_override,
                    )
                    .await
                }
            })
            .await?;
            let (mut output, mut any_error) =
                format_subagent_results(results, &definitions, &config);
            let delivery = match isolated.finish().await {
                Ok(delivery) => delivery,
                Err(error) => {
                    any_error = true;
                    isolated.failure_delivery(&format!("{error:#}"))
                }
            };
            output.push_str("\n\n");
            output.push_str(&delivery);
            Ok((output, any_error))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_unisolated_work(
    invocation: SubagentInvocation,
    definitions: BTreeMap<String, SubagentDefinition>,
    root: PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    config: SubagentConfig,
    permission: ChildPermission,
    interaction: Option<InteractionClient>,
    cancellation: CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    run: Option<RunHandle>,
    resume: Option<&SubagentResumePlan>,
) -> Result<(String, bool)> {
    let background_subagents = background_subagents.cloned();
    let results = execute_indexed_subagent_invocation(&invocation, |index, task| {
        let completed = resume.and_then(|plan| plan.completed_step(index));
        let step = run.as_ref().map(|run| run.step(index));
        let step_resume = resume.and_then(|plan| plan.step_checkpoint(index));
        let prompt_override = resume.and_then(|plan| plan.prompt_override(index));
        let definition = definitions.get(&task.agent).cloned();
        let root = root.clone();
        let workspace = workspace.clone();
        let command_executor = Arc::clone(&command_executor);
        let config = config.clone();
        let permission = permission.clone();
        let interaction = interaction.clone();
        let cancellation = cancellation.clone();
        let background_subagents = background_subagents.clone();
        async move {
            if let Some((output, _)) = completed {
                return Ok(output);
            }
            let definition = definition
                .ok_or_else(|| anyhow::anyhow!("subagent {:?} was not found", task.agent))?;
            run_one_subagent(
                task,
                definition,
                &root,
                &workspace,
                &command_executor,
                SubagentLocation::ReadOnly,
                &config,
                &permission,
                interaction.as_ref(),
                &cancellation,
                inbox,
                background_subagents.as_ref(),
                step,
                step_resume.map(|saved| saved.messages.as_slice()),
                prompt_override,
            )
            .await
        }
    })
    .await?;
    Ok(format_subagent_results(results, &definitions, &config))
}

#[allow(clippy::too_many_arguments)]
async fn run_isolated_subagent_task(
    task: SubagentTask,
    definition: SubagentDefinition,
    isolated: &IsolatedSubagentWorkspace,
    config: &SubagentConfig,
    permission: &ChildPermission,
    interaction: Option<&InteractionClient>,
    cancellation: &CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    step: Option<StepProgress>,
    prior_messages: Option<&[crate::model::Message]>,
    prompt_override: Option<String>,
) -> Result<String> {
    let (child_root, child_workspace) = match isolated.task_workspace(task.cwd.as_deref()).await {
        Ok(workspace) => workspace,
        Err(error) => {
            if let Some(step) = &step {
                step.finished(&Err(format!("{error:#}")), cancellation.is_cancelled());
            }
            return Err(error);
        }
    };
    run_one_subagent(
        task,
        definition,
        &child_root,
        &child_workspace,
        isolated.command_executor(),
        SubagentLocation::Worktree(isolated.worktree_root()),
        config,
        permission,
        interaction,
        cancellation,
        inbox,
        background_subagents,
        step,
        prior_messages,
        prompt_override,
    )
    .await
}

fn format_subagent_results(
    results: Vec<crate::subagent_runtime::SubagentExecutionResult<String>>,
    definitions: &BTreeMap<String, SubagentDefinition>,
    config: &SubagentConfig,
) -> (String, bool) {
    let mut any_error = false;
    let mut output = format!("Subagent results ({} task(s)):\n", results.len());
    for (index, result) in results.into_iter().enumerate() {
        output.push_str(&format!("\n{}. {}", index + 1, result.agent));
        if let Some(definition) = definitions.get(&result.agent) {
            let resolved = config.resolve_subagent_model(definition);
            output.push_str(&format!(
                " [model: {} ({})]",
                resolved.model,
                resolved.source.label()
            ));
        }
        if let Some(cwd) = result.cwd {
            output.push_str(&format!(" [cwd: {}]", cwd.display()));
        }
        match result.result {
            Ok(text) => {
                output.push('\n');
                output.push_str(&text);
            }
            Err(error) => {
                any_error = true;
                output.push_str(" failed:\n");
                output.push_str(&error);
            }
        }
        output.push('\n');
    }
    (output, any_error)
}

fn list_subagents(input: &Value, config: &SubagentConfig) -> Result<(String, bool)> {
    let scope = match input.get("agentScope") {
        None => AgentScope::User,
        Some(Value::String(scope)) => match scope.as_str() {
            "user" => AgentScope::User,
            "project" => AgentScope::Project,
            "both" => AgentScope::Both,
            _ => bail!("`agentScope` must be `user`, `project`, or `both`"),
        },
        Some(_) => bail!("`agentScope` must be a string"),
    };
    if let Some(object) = input.as_object()
        && let Some(field) = object
            .keys()
            .find(|field| !["action", "agentScope"].contains(&field.as_str()))
    {
        bail!("unknown subagent listing field {field:?}");
    }

    let (definitions, project_ids) = discover_agent_catalog_with_extras(
        &config.agent_user_dir,
        &config.agent_project_dir,
        scope,
        &config.plugin_subagent_paths,
    )?;
    let scope_name = match scope {
        AgentScope::User => "user",
        AgentScope::Project => "project",
        AgentScope::Both => "user and project",
    };
    let mut output = format!("Available {scope_name} subagents:");
    for definition in definitions.into_values() {
        let source = if definition.builtin {
            "builtin"
        } else if project_ids.contains(&definition.id) {
            "project"
        } else {
            "user"
        };
        let resolved = config.resolve_subagent_model(&definition);
        let effective_tools = definition
            .tools
            .iter()
            .filter(|tool| !definition.disallowed_tools.contains(tool))
            .map(String::as_str)
            .collect::<Vec<_>>();
        let read_only = definition.isolation == crate::SubagentIsolation::None
            || matches!(
                definition.permission_mode.as_deref(),
                Some("read-only" | "plan")
            )
            || (!effective_tools.is_empty()
                && effective_tools
                    .iter()
                    .all(|name| classify_tool(name, &Value::Null) == ToolCapability::ReadOnly));
        let access = if read_only { "read-only" } else { "writable" };
        let default_isolation = match definition.isolation {
            crate::SubagentIsolation::None => "direct",
            crate::SubagentIsolation::Worktree => "worktree",
        };
        let tools_summary = if definition.tools.is_empty() {
            if definition.disallowed_tools.is_empty() {
                "inherited".to_owned()
            } else {
                format!(
                    "inherited (except {})",
                    definition.disallowed_tools.join(", ")
                )
            }
        } else {
            effective_tools.join(", ")
        };
        output.push_str(&format!(
            "\n- `{}` ({source}): {}",
            definition.id, definition.description
        ));
        output.push_str(&format!(
            "\n  access: {access}, default isolation: {default_isolation}, tools: {tools_summary}"
        ));
        output.push_str(&format!(
            "\n  model: {} ({})",
            resolved.model,
            resolved.source.label()
        ));
    }
    if scope != AgentScope::User {
        output.push_str("\nProject agents will require your confirmation before they run.");
    }
    Ok((output, false))
}

fn subagent_start(
    invocation: &SubagentInvocation,
    tasks: &[&SubagentTask],
    definitions: &BTreeMap<String, SubagentDefinition>,
    config: &SubagentConfig,
) -> BackgroundSubagentStart {
    let mut start = BackgroundSubagentStart::from_invocation(
        invocation,
        config.request_options.session_id.clone(),
    );
    start.origin.clone_from(&config.origin);
    for (spec, task) in start.tasks.iter_mut().zip(tasks.iter()) {
        if let Some(definition) = definitions.get(&task.agent) {
            let resolved = config.resolve_subagent_model(definition);
            spec.model = Some(resolved.model);
            spec.model_source = Some(resolved.source.label().to_owned());
        }
    }
    start
}

fn invocation_tasks(invocation: &SubagentInvocation) -> Vec<&SubagentTask> {
    match invocation {
        SubagentInvocation::Single(task) => vec![task],
        SubagentInvocation::Parallel(tasks) | SubagentInvocation::Chain(tasks) => {
            tasks.iter().collect()
        }
    }
}

async fn confirm_project_agents(
    names: &std::collections::BTreeSet<String>,
    definitions: &BTreeMap<String, SubagentDefinition>,
    input: &Value,
    permission: &ChildPermission,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
) -> Result<()> {
    if let Some(denial) = permission
        .axes
        .approval
        .approval_denial(crate::permissions::ApprovalKind::ProjectAgents)
    {
        bail!("project-defined subagents require confirmation ({denial})");
    }
    let ungranted_names = names
        .iter()
        .filter(|name| {
            definitions.get(*name).is_none_or(|definition| {
                !session_allowed_tools.contains(&project_subagent_grant_key(definition))
            })
        })
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    if ungranted_names.is_empty() {
        return Ok(());
    }

    let interaction = interaction.ok_or_else(|| {
        anyhow::anyhow!(
            "project-defined subagents require explicit user confirmation, but no interaction frontend is connected"
        )
    })?;
    let invocation = input.clone();
    let request = interaction.request(InteractionKind::Permission {
        tool_name: "project subagent".to_owned(),
        input: json!({"agents": ungranted_names, "invocation": invocation}),
        reason: Some("Project-defined agents require approval before they can run.".to_owned()),
        prefix_rule: None,
        requested_by: None,
        owner_only: false,
    });
    let response = tokio::select! {
        biased;
        _ = permission.approval_lifetime.cancelled() => bail!("the session's permission settings changed"),
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        response = request => response,
    }
    .context("project subagent confirmation failed; refusing to run project definitions")?;

    match response {
        InteractionResponse::Permission(PermissionDecision::AllowOnce) => Ok(()),
        InteractionResponse::Permission(PermissionDecision::AllowSession) => {
            for name in &ungranted_names {
                let definition = definitions.get(name).with_context(|| {
                    format!("project subagent {name:?} disappeared before its grant was stored")
                })?;
                session_allowed_tools.insert(project_subagent_grant_key(definition));
            }
            Ok(())
        }
        InteractionResponse::Permission(PermissionDecision::AllowPrefix) => {
            bail!("a command prefix cannot approve project-defined agents")
        }
        InteractionResponse::Permission(PermissionDecision::Deny) => Err(anyhow::Error::msg(
            "user denied execution of project-defined subagents",
        )),
        InteractionResponse::Answer(_) | InteractionResponse::Answers(_) => {
            Err(anyhow::Error::msg(
                "project subagent confirmation received an answer instead of a permission",
            ))
        }
        InteractionResponse::Plan(_) => Err(anyhow::Error::msg(
            "project subagent confirmation received a plan decision",
        )),
        InteractionResponse::HostCoordination(_) => {
            bail!("project subagent confirmation received a Host coordination response")
        }
    }
}

fn project_subagent_grant_key(definition: &SubagentDefinition) -> String {
    let definition =
        serde_json::to_string(definition).expect("serialize project subagent definition");
    format!("{PROJECT_SUBAGENT_GRANT_PREFIX}{definition}")
}

#[allow(clippy::too_many_arguments)]
fn definition_permission_mode(
    definition: &SubagentDefinition,
    parent: PermissionMode,
) -> Result<PermissionMode> {
    match definition.permission_mode.as_deref() {
        None | Some("default") | Some("accept-edits") => Ok(parent),
        Some("read-only" | "plan") => Ok(PermissionMode::ReadOnly),
        Some(other) => bail!(
            "subagent {:?} has unsupported permission_mode {other:?}; expected default, accept-edits, plan, or read-only",
            definition.name
        ),
    }
}

fn sibling_roster(manager: &BackgroundSubagentManager, caller_session_id: Option<&str>) -> String {
    let runs: Vec<_> = manager
        .subscribe()
        .borrow()
        .iter()
        .filter(|run| {
            subagent_belongs_to_session(run.parent_session_id.as_deref(), caller_session_id)
        })
        .cloned()
        .collect();
    if runs.is_empty() {
        return String::new();
    }
    let mut roster = String::from(
        "<sibling_agents>\nOther runs in this session. Use send_message with a taskId to contact one; do not spawn or stop runs.\n",
    );
    for run in runs {
        let status = match run.status {
            BackgroundSubagentStatus::Running => "running",
            BackgroundSubagentStatus::Cancelling => "cancelling",
            BackgroundSubagentStatus::Completed => "completed",
            BackgroundSubagentStatus::Failed => "failed",
            BackgroundSubagentStatus::Cancelled => "cancelled",
            BackgroundSubagentStatus::Interrupted => "interrupted",
        };
        let agent = run
            .steps
            .first()
            .map(|step| step.agent.as_str())
            .unwrap_or("-");
        let owns = crate::subagent_request::collect_step_owns(&run.steps);
        if owns.is_empty() {
            roster.push_str(&format!("- {}  {agent}  {status}\n", run.task_id));
        } else {
            roster.push_str(&format!(
                "- {}  {agent}  {status}  owns=[{}]\n",
                run.task_id,
                owns.join(", ")
            ));
        }
    }
    roster.push_str("</sibling_agents>");
    roster
}

fn turn_limit_exceeded(turn: usize, max_turns: Option<u64>) -> bool {
    max_turns.is_some_and(|max| turn as u64 > max)
}

fn definition_thinking_level(definition: &SubagentDefinition) -> Result<Option<ThinkingLevel>> {
    let Some(effort) = definition.effort.as_deref() else {
        return Ok(None);
    };
    let level = match effort {
        "minimal" => ThinkingLevel::Minimal,
        "low" => ThinkingLevel::Low,
        "medium" => ThinkingLevel::Medium,
        "high" => ThinkingLevel::High,
        "xhigh" => ThinkingLevel::Xhigh,
        "max" => ThinkingLevel::Max,
        other => bail!(
            "subagent {:?} has unsupported model_reasoning_effort {other:?}; expected minimal, low, medium, high, xhigh, or max",
            definition.name
        ),
    };
    Ok(Some(level))
}

#[derive(Clone, Copy)]
enum SubagentLocation<'a> {
    ReadOnly,
    Direct(bool),
    Worktree(&'a Path),
}

/// Run one child agent, reporting its progress on `step` when the run is
/// registered: the step starts here, follows the child's events, and ends
/// with the child's result.
#[allow(clippy::too_many_arguments)]
async fn run_one_subagent(
    task: SubagentTask,
    definition: SubagentDefinition,
    child_root: &Path,
    child_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    location: SubagentLocation<'_>,
    config: &SubagentConfig,
    permission: &ChildPermission,
    interaction: Option<&InteractionClient>,
    cancellation: &CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    step: Option<StepProgress>,
    prior_messages: Option<&[crate::model::Message]>,
    prompt_override: Option<String>,
) -> Result<String> {
    let structured = task.schema.is_some();
    if let Some(step) = &step {
        step.set_directory(child_root);
        step.started();
    }
    let result = run_child_agent(
        task,
        definition,
        child_root,
        child_workspace,
        command_executor,
        location,
        config,
        permission,
        interaction,
        cancellation,
        inbox,
        background_subagents,
        step.as_ref(),
        prior_messages,
        prompt_override,
    )
    .await;
    if let Some(step) = &step {
        let outcome = match &result {
            Ok(output) => Ok(output.clone()),
            Err(error) => Err(format!("{error:#}")),
        };
        let value = if structured {
            result
                .as_ref()
                .ok()
                .and_then(|output| serde_json::from_str(output).ok())
        } else {
            None
        };
        step.finished_with_value(&outcome, cancellation.is_cancelled(), value);
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_child_agent(
    task: SubagentTask,
    definition: SubagentDefinition,
    child_root: &Path,
    child_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    location: SubagentLocation<'_>,
    config: &SubagentConfig,
    permission: &ChildPermission,
    interaction: Option<&InteractionClient>,
    cancellation: &CancellationToken,
    inbox: Option<&AgentQueueHandle>,
    background_subagents: Option<&BackgroundSubagentManager>,
    step: Option<&StepProgress>,
    prior_messages: Option<&[crate::model::Message]>,
    prompt_override: Option<String>,
) -> Result<String> {
    if cancellation.is_cancelled() {
        bail!("subagent execution cancelled before start");
    }
    let resolved = config.resolve_subagent_model(&definition);
    let (provider, child_config) = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("subagent execution cancelled before start"),
        result = Box::pin(config.subagent_client(&resolved)) => result?,
    };
    let child_config = child_config.as_deref().unwrap_or(config);
    let mut child_request_options = child_config.request_options.clone();
    if let Some(level) = definition_thinking_level(&definition)? {
        child_request_options.reasoning = Some(level);
    }
    let max_turns = definition.max_turns;
    let limit_reached = Arc::new(AtomicBool::new(false));
    let child_cancellation = CancellationToken::new();
    let cancel_forwarder = {
        let child = child_cancellation.clone();
        let parent = cancellation.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = parent.cancelled() => child.cancel(),
                _ = child.cancelled() => {}
            }
        })
    };
    let allowed_tools = if definition.tools.is_empty() {
        definitions()
            .into_iter()
            .filter(|tool| !PARENT_ONLY_TOOL_NAMES.contains(&tool.name.as_str()))
            .map(|tool| tool.name.to_owned())
            .collect::<HashSet<_>>()
    } else {
        definition.tools.iter().cloned().collect::<HashSet<_>>()
    };
    let allowed_tools = normalize_shell_tool_names(allowed_tools);
    let disallowed =
        normalize_shell_tool_names(definition.disallowed_tools.iter().cloned().collect());
    let mut allowed_tools = allowed_tools
        .difference(&disallowed)
        .cloned()
        .collect::<HashSet<_>>();
    // Validate the definition before making a provider request. This also
    // rejects orchestration tools, which are deliberately unavailable inside children.
    definitions_for(Some(&allowed_tools))?;
    if matches!(location, SubagentLocation::Direct(true)) {
        allowed_tools.retain(|name| classify_tool(name, &Value::Null) == ToolCapability::ReadOnly);
    }
    let parent_system_prompt = strip_subagent_catalog(&config.system_prompt);
    let isolation = match location {
        SubagentLocation::Worktree(worktree_root) => format!(
            "Your writable project copy is the isolated Git worktree at {} (task cwd: {}). Make project changes there. Do not access or modify the original checkout, use absolute paths outside this worktree, or merge changes into the original checkout. The parent receives the branch and diff for review. The snapshot filters known private paths but Git history remains reachable.",
            worktree_root.display(),
            child_root.display()
        ),
        SubagentLocation::ReadOnly | SubagentLocation::Direct(true) => format!(
            "Your task working directory is {}. Use read-only tools and report findings.",
            child_root.display()
        ),
        SubagentLocation::Direct(false) => format!(
            "Your task working directory is {}. Apply the requested changes directly in this directory and run its checks there.",
            child_root.display()
        ),
    };
    let system_prompt = format!(
        "{}\n\nYou are subagent {:?}. {}\n{}\nOnly use tools from your definition's allowed tool set. Child agents cannot start subagents.",
        parent_system_prompt, definition.name, definition.description, isolation,
    );
    let system_prompt = if definition.instructions.is_empty() {
        system_prompt
    } else {
        format!(
            "{system_prompt}\n\nAdditional instructions:\n{}",
            definition.instructions
        )
    };
    // The child keeps the session's axes and rules, but its own executor
    // decides whether commands are really confined: a sandboxed parent hands
    // the child an isolated sandbox, while an unconfined parent does not.
    let mut child_permissions = child_session_permissions(permission, command_executor.as_ref());
    // A `read-only` definition and the read-only lane, which runs in the parent
    // working tree instead of an isolated copy, narrow the sandbox instead of
    // granting the parent's writes.
    let child_permission_mode =
        definition_permission_mode(&definition, permission_mode_for(&child_permissions))?;
    if permission.read_only_subagents_only && child_permission_mode != PermissionMode::ReadOnly {
        bail!(
            "multi-user advisory mode only permits read-only subagents (such as explorer), not {:?}",
            definition.name
        );
    }
    if child_permission_mode == PermissionMode::ReadOnly
        || matches!(
            location,
            SubagentLocation::ReadOnly | SubagentLocation::Direct(true)
        )
    {
        child_permissions.set_axes(crate::permissions::PermissionAxes {
            sandbox_mode: crate::permissions::SandboxMode::ReadOnly,
            ..child_permissions.axes
        });
    }
    let child_boundary = if child_permissions.sandbox_active {
        crate::permissions::Boundary::InsideSandbox
    } else {
        crate::permissions::Boundary::SandboxUnavailable
    };
    let system_prompt = format!(
        "{system_prompt}\n\n<permissions instructions>\n{}\n</permissions instructions>",
        crate::permissions::render_permissions_instructions(
            &child_permissions.context(child_boundary)
        )
        .trim_end()
    );
    let schema = task.schema.clone();
    let system_prompt = match &schema {
        Some(schema) => format!(
            "{system_prompt}\n\nReturn only a JSON value matching this schema. Do not wrap it in prose or a code fence:\n{}",
            serde_json::to_string_pretty(schema)?
        ),
        None => system_prompt,
    };

    let system_prompt = match crate::subagent_request::format_owned_paths_prompt(&task.owns) {
        Some(owned_paths) => format!("{system_prompt}\n\n{owned_paths}"),
        None => system_prompt,
    };

    let system_prompt = background_subagents
        .map(|manager| sibling_roster(manager, config.request_options.session_id.as_deref()))
        .filter(|roster| !roster.is_empty())
        .map_or(system_prompt.clone(), |roster| {
            format!("{system_prompt}\n\n{roster}")
        });

    let mut messages = if let Some(saved) = prior_messages.filter(|saved| !saved.is_empty()) {
        let mut restored = saved.to_vec();
        let before = restored.len();
        crate::subagent_runtime::sanitize_checkpoint_messages(&mut restored);
        if let Some(step) = step {
            for message in restored.iter().skip(before) {
                step.record_message(message);
            }
        }
        restored
    } else if task.context == crate::SubagentContext::Fork {
        let mut forked = config
            .fork_messages
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or_default();
        if child_permissions.multi_user_privacy {
            forked.retain(|message| {
                message.room_class() != Some(vanora_protocol::RoomMessageClass::Chitchat)
            });
        }
        if let Some(step) = step {
            for message in &forked {
                step.record_message(message);
            }
        }
        forked
    } else {
        Vec::new()
    };
    let mut child_goal = GoalState::default();
    let mut child_todos = TodoState::default();
    let mut session_allowed_tools = HashSet::new();
    let mut child_mid_convo = crate::agent::MidConvoState::default();
    let mut child_mcp = McpClientManager::empty(child_root.to_path_buf());
    let persist_step = step.cloned();
    let mut persist_child_message = move |message: &crate::model::Message| -> Result<()> {
        if let Some(step) = &persist_step {
            step.record_message(message);
        }
        Ok(())
    };
    let mut no_persist_goal = |_goal: &GoalState| -> Result<()> { Ok(()) };
    let mut no_persist_todos = |_todos: &TodoState| -> Result<()> { Ok(()) };
    let limit_flag = Arc::clone(&limit_reached);
    let limit_cancel = child_cancellation.clone();
    let progress = step.cloned();
    let mut sink = move |event: AgentEvent| -> Result<()> {
        if let Some(progress) = &progress {
            progress.observe(&event);
        }
        if let AgentEvent::TurnStart { turn } = event
            && turn_limit_exceeded(turn, max_turns)
        {
            limit_flag.store(true, Ordering::Release);
            limit_cancel.cancel();
        }
        Ok(())
    };
    let child_access = child_permissions.tool_file_access();
    child_workspace.set_file_access(child_access.read_outside, child_access.write_outside);
    child_workspace.set_privacy_filter(child_permissions.multi_user_privacy);
    command_executor.set_strip_sensitive_env(child_permissions.multi_user_privacy);
    let child_interaction = interaction.map(|interaction| interaction.for_subagent(step));
    let prompt = prompt_override.unwrap_or(task.task);
    let result = crate::agent::run_prompt(
        &provider,
        &mut messages,
        child_root,
        child_workspace,
        command_executor,
        &mut child_permissions,
        None,
        config.tool_execution_mode,
        child_interaction.as_ref(),
        &mut session_allowed_tools,
        &mut child_mcp,
        None,
        "",
        None,
        &mut child_goal,
        &mut child_todos,
        child_config,
        background_subagents,
        &mut child_mid_convo,
        prompt,
        &child_cancellation,
        inbox,
        &system_prompt,
        Some(&allowed_tools),
        &mut persist_child_message,
        &mut no_persist_goal,
        &mut no_persist_todos,
        &child_request_options,
        &mut sink,
    )
    .await;
    cancel_forwarder.abort();
    let cancelled = result?;
    if cancelled || child_cancellation.is_cancelled() {
        if limit_reached.load(Ordering::Acquire) {
            bail!(
                "subagent {:?} exceeded max_turns {}",
                definition.name,
                max_turns.unwrap_or_default()
            );
        }
        bail!("subagent execution cancelled");
    }

    let output = messages
        .iter()
        .rev()
        .find_map(|message| match message {
            crate::model::Message::Assistant {
                text, tool_calls, ..
            } if tool_calls.is_empty() => Some(text.clone()),
            _ => None,
        })
        .context("subagent completed without a final assistant response")?;
    let output = if child_permissions.multi_user_privacy {
        if let Some(redactor) = interaction.and_then(|client| client.redactor()) {
            redactor.redact_text(&output)
        } else {
            crate::privacy::SecretRedactor::with_host_env_secrets().redact_text(&output)
        }
    } else {
        output
    };
    if let Some(schema) = &schema {
        crate::subagent_request::validate_structured_output(&output, schema)?;
    }
    Ok(output)
}

fn error_result(message: String) -> ToolResult {
    finalize_tool_result(ToolResult::text(message, true))
}

/// Run a model-requested goal action under the session's goal policy.
///
/// An ephemeral session has nowhere to persist the goal, so the model cannot
/// create state that would silently disappear after the turn.
pub(crate) fn execute_goal_action(goal: &mut GoalState, input: &Value) -> Result<String> {
    if !goal.policy.persisted {
        bail!("goal actions require a persisted session; start without --no-session to set a goal");
    }
    goal.execute_model_action(input)
}

fn normalize_glob_pattern(pattern: &str) -> String {
    let pattern = if cfg!(windows) {
        pattern.replace('\\', "/")
    } else {
        pattern.to_owned()
    };
    pattern.trim_start_matches("./").to_owned()
}

/// Match Pi's `truncateHead`: keep complete output rows and never split a path or line.
fn truncate_to_complete_lines(text: &mut String, limit: usize) {
    if text.len() <= limit {
        return;
    }
    let Some(end) = text.as_bytes()[..=limit.min(text.len())]
        .iter()
        .rposition(|byte| *byte == b'\n')
    else {
        text.clear();
        return;
    };
    text.truncate(end);
}

fn append_notices(output: &mut String, notices: &[String]) {
    if !notices.is_empty() {
        output.push_str("\n\n[");
        output.push_str(&notices.join(". "));
        output.push(']');
    }
}

pub(crate) fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(crate) struct ToolOutputEventEmitter {
    id: String,
    pending: String,
    pending_truncated: bool,
    last_emitted_at: Option<Instant>,
}

impl ToolOutputEventEmitter {
    pub(crate) fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            pending: String::new(),
            pending_truncated: false,
            last_emitted_at: None,
        }
    }

    pub(crate) fn push(
        &mut self,
        text: &str,
        emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.append_bounded(text);
        let now = Instant::now();
        if self
            .last_emitted_at
            .is_none_or(|last| now.duration_since(last) >= TOOL_OUTPUT_EVENT_INTERVAL)
        {
            self.flush(now, emit_event)?;
        }
        Ok(())
    }

    pub(crate) fn finish(
        &mut self,
        emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    ) -> Result<()> {
        self.flush(Instant::now(), emit_event)
    }

    fn append_bounded(&mut self, text: &str) {
        if text.len() > TOOL_OUTPUT_EVENT_MAX_DELTA_BYTES {
            let mut start = text.len() - TOOL_OUTPUT_EVENT_MAX_DELTA_BYTES;
            while !text.is_char_boundary(start) {
                start += 1;
            }
            self.pending_truncated = true;
            self.pending.clear();
            self.pending.push_str(&text[start..]);
            return;
        }

        self.pending.push_str(text);
        if self.pending.len() > TOOL_OUTPUT_EVENT_MAX_DELTA_BYTES {
            let mut remove = self.pending.len() - TOOL_OUTPUT_EVENT_MAX_DELTA_BYTES;
            while !self.pending.is_char_boundary(remove) {
                remove += 1;
            }
            self.pending.drain(..remove);
            self.pending_truncated = true;
        }
    }

    fn flush(
        &mut self,
        now: Instant,
        emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
    ) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let delta = std::mem::take(&mut self.pending);
        let truncated = std::mem::take(&mut self.pending_truncated);
        emit_event(AgentEvent::ToolCallOutput {
            id: self.id.clone(),
            delta,
            truncated,
        })?;
        self.last_emitted_at = Some(now);
        Ok(())
    }
}

fn tty_arg(input: &Value) -> Result<bool> {
    match input.get("tty") {
        None | Some(Value::Null) => Ok(false),
        Some(value) => value
            .as_bool()
            .context("tool input field `tty` must be a boolean"),
    }
}

fn string_arg<'a>(input: &'a Value, name: &str) -> Result<&'a str> {
    input
        .get(name)
        .and_then(Value::as_str)
        .with_context(|| format!("tool input requires string field {name:?}"))
}

fn sandbox_permissions_arg(input: &Value) -> Result<SandboxPermissions> {
    match input.get("sandboxPermissions").and_then(Value::as_str) {
        None | Some("use_default") => Ok(SandboxPermissions::UseDefault),
        Some("require_escalated") => Ok(SandboxPermissions::RequireEscalated),
        Some("with_additional_permissions") => bail!(
            "sandboxPermissions \"with_additional_permissions\" is not supported by this sandbox"
        ),
        Some(other) => {
            bail!("sandboxPermissions must be use_default or require_escalated; got {other:?}")
        }
    }
}

fn validate_escalation(input: &Value, permissions: SandboxPermissions) -> Result<()> {
    if permissions == SandboxPermissions::UseDefault {
        return Ok(());
    }
    let justification = input
        .get("justification")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if justification.is_empty() {
        bail!("sandbox escalation requires a non-empty justification");
    }
    Ok(())
}

fn bash_timeout(input: &Value) -> Result<Option<Duration>> {
    if input.get("timeout").is_some_and(Value::is_null) {
        return Ok(None);
    }
    let Some(seconds) = number_arg(input, "timeout")? else {
        return Ok(None);
    };
    if seconds <= 0.0 {
        bail!("Invalid timeout: must be a finite number of seconds");
    }
    const MAX_TIMEOUT_MS: f64 = i32::MAX as f64;
    let timeout_ms = seconds * 1_000.0;
    if timeout_ms > MAX_TIMEOUT_MS {
        bail!(
            "Invalid timeout: maximum is {} seconds",
            MAX_TIMEOUT_MS / 1_000.0
        );
    }
    Ok(Some(Duration::from_secs_f64(seconds)))
}

fn number_arg(input: &Value, name: &str) -> Result<Option<f64>> {
    match input.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite())
            .map(Some)
            .with_context(|| format!("tool input field {name:?} must be a number")),
    }
}

fn limit_output(output: String) -> String {
    if output.len() <= MAX_TOOL_OUTPUT_BYTES {
        return output;
    }
    let mut end = MAX_TOOL_OUTPUT_BYTES;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[tool output truncated]", &output[..end])
}

#[cfg(test)]
mod skill_read_tests {
    use std::fs;

    use crate::{skills::SkillCatalog, tool_fs::LocalToolFileSystem};

    use super::*;

    #[tokio::test]
    async fn selected_skill_resources_extend_only_native_read() -> Result<()> {
        let sandbox = tempfile::tempdir()?;
        let root = sandbox.path().join("workspace");
        let bundle = sandbox.path().join("documentation");
        let references = bundle.join("references");
        fs::create_dir(&root)?;
        fs::create_dir_all(&references)?;
        fs::write(
            bundle.join("SKILL.md"),
            "---\nname: documentation\ndescription: Documentation workflow\n---\nRead references/style.md.\n",
        )?;
        let reference = references.join("style.md");
        fs::write(&reference, "Use descriptive headings.\n")?;
        let reference = reference.canonicalize()?;
        let outside = sandbox.path().join("outside.md");
        fs::write(&outside, "Outside the selected skill.\n")?;

        let mut local = ToolWorkspace::local(root)?;
        let catalog = Arc::new(SkillCatalog::discover(
            None,
            &[],
            std::slice::from_ref(&bundle),
        ));
        local.set_skill_catalog(Arc::clone(&catalog));
        let cancellation = CancellationToken::new();
        let read_reference = json!({ "path": reference });
        let output = read_file(&read_reference, &local, None, &cancellation).await?;
        assert_eq!(output.content, "Use descriptive headings.\n");

        assert!(
            read_file(&json!({ "path": outside }), &local, None, &cancellation)
                .await
                .is_err()
        );
        assert!(
            read_file(
                &json!({ "path": "../documentation/references/style.md" }),
                &local,
                None,
                &cancellation,
            )
            .await
            .is_err()
        );
        assert!(
            write_file(
                &json!({ "path": reference, "content": "changed" }),
                &local,
                &cancellation,
            )
            .await
            .is_err()
        );
        assert!(
            edit_file(
                &json!({
                    "path": reference,
                    "edits": [{"oldText": "Use descriptive headings.", "newText": "changed"}],
                }),
                "edit-reference",
                &local,
                &cancellation,
                &mut |_| Ok(()),
            )
            .await
            .is_err()
        );
        assert!(
            find_files(
                &json!({ "path": bundle, "pattern": "*.md" }),
                &local,
                &cancellation,
            )
            .await
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(reference)?,
            "Use descriptive headings.\n"
        );

        let mut custom =
            ToolWorkspace::new(local.root.clone(), Arc::new(LocalToolFileSystem::default()));
        custom.set_skill_catalog(catalog);
        assert!(
            read_file(&read_reference, &custom, None, &cancellation)
                .await
                .is_err()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn skill_read_checks_canonical_destination() -> Result<()> {
        use std::os::unix::fs::symlink;

        let sandbox = tempfile::tempdir()?;
        let root = sandbox.path().join("workspace");
        let explicit = sandbox.path().join("standalone.md");
        let neighbor = sandbox.path().join("outside.txt");
        let bundle = sandbox.path().join("documentation");
        fs::create_dir(&root)?;
        fs::create_dir(&bundle)?;
        fs::write(
            bundle.join("SKILL.md"),
            "---\nname: documentation\ndescription: Documentation workflow\n---\nBundled instructions.\n",
        )?;
        fs::write(
            &explicit,
            "---\nname: standalone\ndescription: Standalone instructions\n---\nSelected.\n",
        )?;
        fs::write(&neighbor, "Outside the selected skill.\n")?;

        let mut workspace = ToolWorkspace::local(root)?;
        let catalog = SkillCatalog::discover(None, &[], &[bundle.clone(), explicit.clone()]);
        workspace.set_skill_catalog(Arc::new(catalog));
        let cancellation = CancellationToken::new();
        let read_explicit = json!({ "path": explicit.canonicalize()? });
        assert!(
            read_file(&read_explicit, &workspace, None, &cancellation)
                .await?
                .content
                .contains("Selected.")
        );

        fs::remove_file(&explicit)?;
        symlink(&neighbor, &explicit)?;
        assert!(
            read_file(&read_explicit, &workspace, None, &cancellation)
                .await
                .is_err()
        );

        let bundle_link = bundle.canonicalize()?.join("outside.txt");
        symlink(&neighbor, &bundle_link)?;
        assert!(
            read_file(
                &json!({ "path": bundle_link }),
                &workspace,
                None,
                &cancellation,
            )
            .await
            .is_err()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tool_alignment_tests {
    use std::fs;

    use crate::{
        InteractionEvent,
        tool_command::{
            CommandConfinement, LocalToolCommandExecutor, ToolCommandFuture, ToolCommandOutput,
            ToolCommandRequest, ToolCommandSessionSnapshot, ToolCommandSessionStatus,
        },
    };

    use super::*;
    use super::{
        bash::{BashTruncation, bash_timeout_status},
        grep::MAX_GREP_LINE_BYTES,
        write_stdin::format_process_snapshot,
    };
    use crate::permissions::{
        ApprovalPolicy, PermissionAxes, PermissionCall, PermissionPreset, ReviewFuture, SandboxMode,
    };

    fn tool_call(name: &str, input: Value) -> ToolCall {
        ToolCall {
            id: format!("call-{name}"),
            name: name.to_owned(),
            input,
            arguments_error: None,
        }
    }

    #[tokio::test]
    async fn disabled_web_search_is_rejected_by_both_authorization_paths() {
        let mut permissions = SessionPermissions::new(
            PermissionPreset::FullAccess,
            PermissionRules::empty(),
            false,
        );
        permissions.web_search.set_enabled(false);
        let call = tool_call("web_search", json!({"query": "public docs"}));
        let root = Path::new(".");
        let mut grants = HashSet::new();
        assert!(matches!(
            authorize_without_wait(&call, root, &permissions, &grants),
            Err(error) if error.to_string() == "web_search is disabled"
        ));
        // Nested CodeMode calls go through this same gate.
        let outcome = authorize(
            &call,
            root,
            &mut permissions,
            None,
            &mut grants,
            &CancellationToken::new(),
            None,
        )
        .await;
        assert!(matches!(outcome, Err(error) if error.to_string() == "web_search is disabled"));
    }

    struct FixedReviewer(ReviewDecision);

    impl AutoReviewer for FixedReviewer {
        fn review<'a>(&'a self, _request: &'a ReviewRequest) -> ReviewFuture<'a> {
            let decision = self.0;
            Box::pin(async move { decision })
        }
    }

    fn review_call() -> ToolCall {
        tool_call(
            "bash",
            json!({
                "command": "echo reviewed",
                "sandboxPermissions": "require_escalated",
                "justification": "test the automatic reviewer"
            }),
        )
    }

    fn review_permissions() -> SessionPermissions {
        SessionPermissions::new(
            PermissionPreset::ApproveForMe,
            PermissionRules::empty(),
            true,
        )
    }

    #[tokio::test]
    async fn delegated_tasks_follow_the_host_command_policy() -> Result<()> {
        let rules = PermissionRules::from_value(&json!({
            "ask": ["Bash(echo reviewed:*)", "Write"]
        }))?;
        let mut permissions = SessionPermissions::from_axes(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
            rules,
            true,
        );
        let directory = tempfile::tempdir()?;
        let checkout = directory.path().join("checkout");
        permissions.host_task_checkout = Some(checkout.clone());
        assert!(!permissions.tool_file_access().read_outside);
        assert!(!permissions.tool_file_access().write_outside);
        let mut allowed = HashSet::new();
        let cancellation = CancellationToken::new();
        for (call, sandbox_active, reason) in [
            (review_call(), true, "permission rule"),
            (
                tool_call("bash", json!({"command": "echo ready"})),
                false,
                "no sandbox is available",
            ),
        ] {
            permissions.sandbox_active = sandbox_active;
            let error = authorize(
                &call,
                &checkout,
                &mut permissions,
                None,
                &mut allowed,
                &cancellation,
                None,
            )
            .await
            .err()
            .context("command ran without approval")?;
            assert!(error.to_string().contains("requires permission"), "{error}");

            let (client, mut receiver) = InteractionClient::channel();
            let responder = tokio::spawn(async move {
                let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                    panic!("expected the host's command approval");
                };
                let InteractionKind::Permission { reason: actual, .. } = request.kind() else {
                    panic!("expected a permission prompt");
                };
                assert!(
                    actual
                        .as_ref()
                        .is_some_and(|actual| actual.contains(reason))
                );
                request.respond(InteractionResponse::Permission(
                    PermissionDecision::AllowOnce,
                ))
            });
            let authorization = authorize(
                &call,
                &checkout,
                &mut permissions,
                Some(&client),
                &mut allowed,
                &cancellation,
                None,
            )
            .await;
            drop(client);
            responder.await??;
            authorization?;
        }

        let error = authorize(
            &tool_call(
                "write",
                json!({"path": "../original", "content": "outside"}),
            ),
            &checkout,
            &mut permissions,
            None,
            &mut allowed,
            &cancellation,
            None,
        )
        .await
        .err()
        .context("outside file write was authorized")?;
        assert!(
            error
                .to_string()
                .contains("must stay within the task workspace")
        );
        Ok(())
    }

    #[tokio::test]
    async fn auto_review_allow_authorizes_without_a_prompt() {
        let mut permissions = review_permissions();
        let mut allowed = HashSet::new();
        let reviewer = FixedReviewer(ReviewDecision::Allow);
        let authorized = authorize(
            &review_call(),
            Path::new("."),
            &mut permissions,
            None,
            &mut allowed,
            &CancellationToken::new(),
            Some(&reviewer),
        )
        .await
        .expect("automatic review allowed the call");
        assert_eq!(authorized.call().name, "bash");
        assert!(allowed.is_empty());
    }

    #[tokio::test]
    async fn auto_review_ask_falls_back_to_human_approval() {
        let mut permissions = review_permissions();
        let reviewer = FixedReviewer(ReviewDecision::Ask);
        let error = match authorize(
            &review_call(),
            Path::new("."),
            &mut permissions,
            None,
            &mut HashSet::new(),
            &CancellationToken::new(),
            Some(&reviewer),
        )
        .await
        {
            Ok(_) => panic!("an ask review must not run without a frontend"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("requires permission"));
    }

    #[tokio::test]
    async fn auto_review_deny_blocks_without_a_prompt() {
        let mut permissions = review_permissions();
        let reviewer = FixedReviewer(ReviewDecision::Deny);
        let error = match authorize(
            &review_call(),
            Path::new("."),
            &mut permissions,
            None,
            &mut HashSet::new(),
            &CancellationToken::new(),
            Some(&reviewer),
        )
        .await
        {
            Ok(_) => panic!("a denied review must not run"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("automatic review denied"));
    }

    #[tokio::test]
    async fn review_without_a_reviewer_falls_back_to_human_approval() {
        let mut permissions = review_permissions();
        let error = match authorize(
            &review_call(),
            Path::new("."),
            &mut permissions,
            None,
            &mut HashSet::new(),
            &CancellationToken::new(),
            None,
        )
        .await
        {
            Ok(_) => panic!("a review without a reviewer must not run without a frontend"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("requires permission"));
    }

    /// A path leaves the workspace unless every component is a name or `.`.
    /// On Windows that includes paths that are not absolute: rooted ones
    /// without a drive and drive-relative ones.
    #[test]
    fn only_purely_relative_file_paths_stay_in_the_workspace() {
        for path in ["notes/x.txt", "./src/lib.rs", "a/./b", "@notes.txt"] {
            assert!(path_stays_in_workspace(Path::new(path)), "{path}");
        }
        let mut outside = vec!["/tmp/outside.txt", "../x", "a/../../x", "@/tmp/x", "~/x"];
        if cfg!(windows) {
            outside.extend([
                r"\Users\me\.ssh\config",
                r"C:\Windows\x",
                "C:x",
                r"C:..\x",
                r"\\server\share\x",
                r"\\?\C:\x",
                r"~\x",
            ]);
        }
        for path in outside {
            assert!(!path_stays_in_workspace(Path::new(path)), "{path}");
        }
    }

    #[tokio::test]
    async fn absolute_workspace_writes_and_edits_run_without_approval() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let workspace = ToolWorkspace::local(&root)?;
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let mcp = McpClientManager::empty(root.clone());
        let cancellation = CancellationToken::new();
        let permissions = SessionPermissions::new(
            PermissionPreset::AskForApproval,
            PermissionRules::empty(),
            false,
        );
        let target = root.join("new").join("notes.txt");
        for call in [
            tool_call("write", json!({"path": target, "content": "before\n"})),
            tool_call(
                "edit",
                json!({"path": target, "edits": [{"oldText": "before", "newText": "after"}]}),
            ),
        ] {
            let authorized = authorize_without_wait(&call, &root, &permissions, &HashSet::new())?
                .context("workspace file operation unexpectedly needs approval")?;
            let result = execute_parallel_tool(
                authorized,
                &root,
                &workspace,
                &executor,
                None,
                None,
                &mcp,
                &cancellation,
                None,
                &mut |_| Ok(()),
            )
            .await;
            assert!(!result.is_error, "{}: {}", call.name, result.content);
        }
        assert_eq!(fs::read_to_string(target)?, "after\n");
        Ok(())
    }

    #[test]
    fn absolute_workspace_writes_and_edits_keep_path_rules() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let root = base.join("workspace");
        let rules = PermissionRules::from_value(&json!({
            "ask": ["Write(notes.txt)", "Edit(notes.txt)"],
            "deny": ["Write(private/**)", "Edit(private/**)"]
        }))?;
        let permissions = SessionPermissions::new(PermissionPreset::AskForApproval, rules, true);
        let grants = HashSet::new();
        for name in ["write", "edit"] {
            for path in [
                root.join("notes.txt"),
                root.join(".vanora/lsp.json"),
                root.join("nested/../../outside.txt"),
                base.join("workspace-other/notes.txt"),
            ] {
                let call = tool_call(name, json!({"path": path}));
                assert!(
                    authorize_without_wait(&call, &root, &permissions, &grants)?.is_none(),
                    "{name} {path:?} should require approval"
                );
            }
            for path in [root.join("private/notes.txt"), root.join(".env")] {
                let call = tool_call(name, json!({"path": path}));
                assert!(
                    authorize_without_wait(&call, &root, &permissions, &grants).is_err(),
                    "{name} {path:?} should be denied"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn writes_to_project_configuration_need_approval() {
        let permissions = SessionPermissions::from_axes(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
            PermissionRules::empty(),
            true,
        );
        for path in [
            ".vanora/lsp.json",
            "@.vanora/mcp.json",
            "sub/.VANORA/agents/x.md",
        ] {
            let call = tool_call("write", json!({ "path": path }));
            assert_eq!(
                permission_boundary(&call, &permissions),
                Boundary::OutsideSandbox,
                "{path} configures Vanora for the project"
            );
        }
        assert_eq!(
            permission_boundary(
                &tool_call("write", json!({ "path": "docs/vanora.md" })),
                &permissions
            ),
            Boundary::InsideSandbox
        );
    }

    #[tokio::test]
    async fn tilde_prefixed_writes_report_an_outside_boundary() {
        let mut permissions = SessionPermissions::from_axes(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
            PermissionRules::empty(),
            true,
        );
        for path in ["~/x", "@~/x"] {
            let call = tool_call("write", json!({ "path": path }));
            let boundary = permission_boundary(&call, &permissions);
            assert_eq!(
                boundary,
                Boundary::OutsideSandbox,
                "{path} expands to the home directory, so it leaves the workspace"
            );
            assert_eq!(
                decide(
                    &PermissionCall::new(&call.name, &call.input),
                    &permissions.context(boundary)
                )
                .action,
                DecisionAction::Ask,
                "{path} leaves the workspace, so on-request must ask before writing"
            );
        }
        assert_eq!(
            permission_boundary(
                &tool_call("write", json!({ "path": "notes/x.txt" })),
                &permissions
            ),
            Boundary::InsideSandbox,
            "a workspace-relative path stays inside"
        );
        assert_eq!(
            permission_boundary(
                &tool_call("write", json!({ "path": "~notes.txt" })),
                &permissions
            ),
            Boundary::InsideSandbox,
            "a `~` inside a file name is a workspace-relative file, matching the file layer"
        );
        let protected = tool_call("write", json!({ "path": "@.env", "content": "x" }));
        assert_eq!(
            permission_boundary(&protected, &permissions),
            Boundary::ProtectedPath,
            "the file layer strips one leading `@`, so `@.env` is the protected `.env`"
        );
        assert_eq!(
            decide(
                &PermissionCall::new(&protected.name, &protected.input),
                &permissions.context(Boundary::ProtectedPath)
            )
            .action,
            DecisionAction::Deny
        );

        permissions.set_axes(PermissionAxes::new(
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::Never,
        ));
        let never_call = tool_call("write", json!({ "path": "@~/x", "content": "x" }));
        assert_eq!(
            decide(
                &PermissionCall::new(&never_call.name, &never_call.input),
                &permissions.context(permission_boundary(&never_call, &permissions))
            )
            .action,
            DecisionAction::Deny,
            "`never` denies a write that leaves the workspace"
        );
        let error = match authorize(
            &tool_call("write", json!({ "path": "@~/x", "content": "x" })),
            Path::new("."),
            &mut permissions,
            None,
            &mut HashSet::new(),
            &CancellationToken::new(),
            None,
        )
        .await
        {
            Ok(_) => panic!("`never` must refuse a write that leaves the workspace"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("the approval policy is `never`"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn approved_outside_file_access_reaches_the_file_layer() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let root = base.join("workspace");
        fs::create_dir(&root)?;
        let existing = base.join("existing.txt");
        fs::write(&existing, "before\n")?;
        let created = base.join("created.txt");
        let workspace = ToolWorkspace::local(&root)?;
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());

        workspace.set_file_access(true, true);
        write_file(
            &json!({ "path": existing, "content": "after\n" }),
            &workspace,
            &cancellation,
        )
        .await?;
        assert_eq!(fs::read_to_string(&existing)?, "after\n");
        write_file(
            &json!({ "path": created, "content": "created\n" }),
            &workspace,
            &cancellation,
        )
        .await?;
        assert_eq!(fs::read_to_string(&created)?, "created\n");
        edit_file(
            &json!({
                "path": existing,
                "edits": [{ "oldText": "after", "newText": "edited" }],
            }),
            "call-edit-outside",
            &workspace,
            &cancellation,
            &mut emit,
        )
        .await?;
        assert_eq!(fs::read_to_string(&existing)?, "edited\n");

        workspace.set_file_access(false, false);
        assert!(
            write_file(
                &json!({ "path": existing, "content": "denied\n" }),
                &workspace,
                &cancellation,
            )
            .await
            .is_err()
        );
        assert!(
            edit_file(
                &json!({
                    "path": existing,
                    "edits": [{ "oldText": "edited", "newText": "denied" }],
                }),
                "call-edit-outside-denied",
                &workspace,
                &cancellation,
                &mut emit,
            )
            .await
            .is_err()
        );
        assert_eq!(fs::read_to_string(&existing)?, "edited\n");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_edit_targets_cannot_escape_the_workspace() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let root = base.join("workspace");
        let outside = base.join("outside");
        fs::create_dir(&root)?;
        fs::create_dir(&outside)?;
        fs::write(root.join("notes.txt"), "inside\n")?;
        fs::write(outside.join("existing.txt"), "outside\n")?;
        symlink(&outside, root.join("link"))?;

        let workspace = ToolWorkspace::local(&root)?;
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());
        workspace.set_file_access(true, true);

        edit_file(
            &json!({
                "path": "notes.txt",
                "edits": [{ "oldText": "inside", "newText": "edited" }],
            }),
            "call-edit-inside",
            &workspace,
            &cancellation,
            &mut emit,
        )
        .await?;
        assert_eq!(fs::read_to_string(root.join("notes.txt"))?, "edited\n");

        let error = edit_file(
            &json!({
                "path": "link/existing.txt",
                "edits": [{ "oldText": "outside", "newText": "escaped" }],
            }),
            "call-edit-symlink",
            &workspace,
            &cancellation,
            &mut emit,
        )
        .await
        .err()
        .expect("a symlinked edit target must not resolve outside the workspace");
        assert!(
            error
                .to_string()
                .contains("path escapes the working directory"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(outside.join("existing.txt"))?,
            "outside\n"
        );

        // The same containment through the public write path, not only the
        // resolver: a new file and an existing one under the symlinked parent.
        for path in ["link/new.txt", "link/existing.txt"] {
            let error = write_file(
                &json!({ "path": path, "content": "escaped" }),
                &workspace,
                &cancellation,
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("{path} must not write through the symlink"));
            assert!(
                error
                    .to_string()
                    .contains("path escapes the working directory"),
                "{path}: {error}"
            );
        }
        assert!(!outside.join("new.txt").exists());
        assert_eq!(
            fs::read_to_string(outside.join("existing.txt"))?,
            "outside\n"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_targets_cannot_reach_protected_paths() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?.join("workspace");
        fs::create_dir(&root)?;
        fs::write(root.join(".env"), "SECRET=1\n")?;
        fs::write(root.join("notes.txt"), "inside\n")?;
        symlink(".env", root.join("evil"))?;
        symlink("notes.txt", root.join("good"))?;

        let workspace = ToolWorkspace::local(&root)?;
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());
        // Full access is the strictest bypass attempt: protected paths stay
        // denied whatever the axes allow.
        workspace.set_file_access(true, true);

        let protected = "path is protected by permission policy";
        let Err(error) =
            read_file(&json!({ "path": "evil" }), &workspace, None, &cancellation).await
        else {
            panic!("reading through a symlink to .env must be refused");
        };
        assert!(error.to_string().contains(protected), "{error}");
        let Err(error) = write_file(
            &json!({ "path": "evil", "content": "overwritten\n" }),
            &workspace,
            &cancellation,
        )
        .await
        else {
            panic!("writing through a symlink to .env must be refused");
        };
        assert!(error.to_string().contains(protected), "{error}");
        let Err(error) = edit_file(
            &json!({
                "path": "evil",
                "edits": [{ "oldText": "SECRET", "newText": "public" }],
            }),
            "call-edit-protected-symlink",
            &workspace,
            &cancellation,
            &mut emit,
        )
        .await
        else {
            panic!("editing through a symlink to .env must be refused");
        };
        assert!(error.to_string().contains(protected), "{error}");
        assert_eq!(fs::read_to_string(root.join(".env"))?, "SECRET=1\n");

        // The protected path itself is refused, not only the symlinked alias.
        let Err(error) =
            read_file(&json!({ "path": ".env" }), &workspace, None, &cancellation).await
        else {
            panic!("reading .env must be refused");
        };
        assert!(error.to_string().contains(protected), "{error}");
        let Err(error) = write_file(
            &json!({ "path": ".env", "content": "overwritten\n" }),
            &workspace,
            &cancellation,
        )
        .await
        else {
            panic!("writing .env must be refused");
        };
        assert!(error.to_string().contains(protected), "{error}");
        let Err(error) = edit_file(
            &json!({
                "path": ".env",
                "edits": [{ "oldText": "SECRET", "newText": "public" }],
            }),
            "call-edit-protected-env",
            &workspace,
            &cancellation,
            &mut emit,
        )
        .await
        else {
            panic!("editing .env must be refused");
        };
        assert!(error.to_string().contains(protected), "{error}");
        assert_eq!(fs::read_to_string(root.join(".env"))?, "SECRET=1\n");

        // A symlink to an unprotected workspace file still works.
        let read = read_file(&json!({ "path": "good" }), &workspace, None, &cancellation).await?;
        assert_eq!(read.content, "inside\n");
        write_file(
            &json!({ "path": "good", "content": "through symlink\n" }),
            &workspace,
            &cancellation,
        )
        .await?;
        assert_eq!(
            fs::read_to_string(root.join("notes.txt"))?,
            "through symlink\n"
        );
        edit_file(
            &json!({
                "path": "good",
                "edits": [{ "oldText": "symlink", "newText": "link" }],
            }),
            "call-edit-good-symlink",
            &workspace,
            &cancellation,
            &mut emit,
        )
        .await?;
        assert_eq!(
            fs::read_to_string(root.join("notes.txt"))?,
            "through link\n"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn searches_skip_protected_targets_reached_through_symlinks() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?.join("workspace");
        fs::create_dir(&root)?;
        fs::create_dir(root.join(".git"))?;
        fs::create_dir(root.join("dir"))?;
        fs::write(root.join(".env"), "SECRET=1\n")?;
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n")?;
        fs::write(root.join("notes.txt"), "visible needle\n")?;
        fs::write(root.join("dir/.env"), "SECRET=2\n")?;
        symlink(".env", root.join("evil"))?;
        symlink(".git", root.join("gitsym"))?;
        symlink("dir", root.join("dirlink"))?;

        let workspace = ToolWorkspace::local(&root)?;
        let cancellation = CancellationToken::new();
        // Full access is the strictest bypass attempt: protected paths stay
        // denied whatever the axes allow.
        workspace.set_file_access(true, true);

        // The pattern matches both protected files, so any leak shows up.
        for path in ["evil", "dirlink", "gitsym", "gitsym/HEAD"] {
            let (content, _) = grep_files(
                &json!({ "pattern": "SECRET|refs", "path": path }),
                &workspace,
                &cancellation,
            )
            .await?;
            assert_eq!(content, "No matches found", "grep({path}) read a target");
        }
        // An ordinary directory search still works and still skips the
        // protected files it walks past.
        let (content, _) = grep_files(
            &json!({ "pattern": "SECRET|needle", "path": "." }),
            &workspace,
            &cancellation,
        )
        .await?;
        assert!(content.contains("notes.txt:1: visible needle"), "{content}");
        assert!(!content.contains("SECRET"), "{content}");

        // Reading the file tools agree: the same aliases are denied.
        let protected = "path is protected by permission policy";
        let mut emit = |_event: AgentEvent| Ok(());
        for path in ["evil", "gitsym/HEAD"] {
            let Err(error) =
                read_file(&json!({ "path": path }), &workspace, None, &cancellation).await
            else {
                panic!("reading {path} must be refused");
            };
            assert!(error.to_string().contains(protected), "{path}: {error}");
            let Err(error) = write_file(
                &json!({ "path": path, "content": "overwritten\n" }),
                &workspace,
                &cancellation,
            )
            .await
            else {
                panic!("writing {path} must be refused");
            };
            assert!(error.to_string().contains(protected), "{path}: {error}");
            let Err(error) = edit_file(
                &json!({
                    "path": path,
                    "edits": [{ "oldText": "refs", "newText": "overwritten" }],
                }),
                "call-edit-protected-alias",
                &workspace,
                &cancellation,
                &mut emit,
            )
            .await
            else {
                panic!("editing {path} must be refused");
            };
            assert!(error.to_string().contains(protected), "{path}: {error}");
        }
        assert_eq!(fs::read_to_string(root.join(".env"))?, "SECRET=1\n");
        assert_eq!(
            fs::read_to_string(root.join(".git/HEAD"))?,
            "ref: refs/heads/main\n"
        );
        Ok(())
    }

    #[test]
    fn lsp_tools_are_registered_read_only_and_parallel_safe() {
        let specs = definitions();
        for name in ["lsp", "lsp_diagnostics"] {
            let spec = specs
                .iter()
                .find(|spec| spec.name == name)
                .unwrap_or_else(|| panic!("{name} is not registered"));
            assert_eq!(spec.execution_mode, None);
            assert!(!is_side_effecting(&tool_call(name, json!({}))));
            assert!(is_stateless_tool(name));
        }
    }

    #[cfg(unix)]
    fn process_session_id(content: &str) -> String {
        content
            .split_once("session ID ")
            .expect("process output names its session")
            .1
            .split_whitespace()
            .next()
            .expect("the session id is not empty")
            .to_owned()
    }

    #[tokio::test]
    async fn bash_drains_output_after_exit_before_finalizing() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let executor = LocalToolCommandExecutor::default();
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());
        let result = run_shell(
            &json!({
                "command": "i=0; while [ $i -lt 3000 ]; do printf 'line-%04d-xxxxxxxxxxxxxxxx\\n' $i; i=$((i+1)); done; printf 'FINAL-TAIL-SENTINEL\\n'",
                "yieldMs": 10000
            }),
            &root,
            &executor,
            None,
            &cancellation,
            "call-bash-tail",
            &mut emit,
        )
        .await?;
        assert!(
            result.content.contains("FINAL-TAIL-SENTINEL"),
            "missing final tail: {}",
            result.content
        );
        let full_output_path = result
            .details
            .as_ref()
            .and_then(|details| details["truncation"]["fullOutput"]["path"].as_str())
            .context("expected a full-output file for truncated bash output")?;
        let full_output = fs::read_to_string(full_output_path)?;
        assert!(
            full_output.contains("FINAL-TAIL-SENTINEL"),
            "full output did not contain the final tail"
        );
        let _ = fs::remove_file(full_output_path);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_handoff_keeps_a_split_utf8_sequence() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let executor = LocalToolCommandExecutor::default();
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());
        let start = run_shell(
            &json!({
                "command": "printf '\\342'; sleep 0.4; printf '\\202\\254'",
                "yieldMs": 250
            }),
            &root,
            &executor,
            None,
            &cancellation,
            "call-bash-utf8",
            &mut emit,
        )
        .await?;
        let session_id = process_session_id(&start.content);
        let mut output = start.content;
        for _ in 0..5 {
            let read = run_write_stdin(
                &json!({"sessionId": session_id, "yieldMs": 250}),
                &executor,
                &cancellation,
                "call-process-utf8",
                &mut emit,
            )
            .await?;
            output.push_str(&read.content);
            if output.contains('€') {
                break;
            }
        }
        assert!(output.contains('€'), "decoded output was {output:?}");
        assert!(
            !output.contains('\u{fffd}'),
            "decoded output was {output:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_exit_notification_preserves_buffered_output() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let queue = AgentQueueHandle::new_detached();
        queue.enable_background_input();
        let executor = LocalToolCommandExecutor::default();
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());
        let mut start = run_shell(
            &json!({
                "command": "while [ ! -f ready ]; do sleep 0.05; done; printf 'kept output'; exit 7",
                "yieldMs": 250
            }),
            &root,
            &executor,
            None,
            &cancellation,
            "process-start",
            &mut emit,
        )
        .await?;
        register_process_completion(&mut start, &executor, Some(&queue)).await;
        assert!(start.content.contains(BACKGROUND_COMPLETION_GUIDANCE));
        let details = start.details.unwrap();
        assert_eq!(details["completionNotification"], true);
        let id = details["sessionId"].as_str().unwrap();
        let snapshots = executor.background_processes();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].session_id, id);
        assert!(snapshots[0].is_running());

        std::fs::write(root.join("ready"), [])?;
        let event =
            tokio::time::timeout(Duration::from_secs(3), queue.next_background_input()).await?;
        let message = event
            .into_model_input()
            .into_message_with_class(None)
            .pi_event_value(0)?;
        assert_eq!(message["role"], "custom");
        assert_eq!(message["customType"], crate::RUNTIME_NOTIFICATION_TYPE);
        let event = message["content"].as_str().context("completion text")?;
        assert!(
            event.contains(id) && event.contains("\"exitCode\":7"),
            "{event}"
        );
        // Inspecting background snapshots does not drain the buffered output for write_stdin.
        let snapshots = executor.background_processes();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].exit_code, Some(7));
        assert!(snapshots[0].is_failed());
        assert!(
            snapshots[0].output_preview.contains("kept output"),
            "{:?}",
            snapshots[0].output_preview
        );

        let read = run_write_stdin(
            &json!({"sessionId": id}),
            &executor,
            &cancellation,
            "process-read",
            &mut emit,
        )
        .await?;
        assert!(read.content.contains("kept output"), "{}", read.content);
        assert!(
            read.is_error,
            "non-zero exit from background process should mark write_stdin as error"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_results_carry_the_session_state_as_fields() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let executor = LocalToolCommandExecutor::default();
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());
        let quick = run_shell(
            &json!({
                "command": "printf 'quick done'",
                "desktopSessionId": null,
                "timeout": null,
                "yieldMs": null,
                "tty": null,
            }),
            &root,
            &executor,
            None,
            &cancellation,
            "call-null-fields",
            &mut emit,
        )
        .await?;
        assert!(!quick.is_error);
        assert!(
            executor.background_processes().is_empty(),
            "foreground completion must not linger in background_processes"
        );

        let start = run_shell(
            &json!({
                "command": "IFS= read -r line; printf 'received: %s' \"$line\"; sleep 5",
                "desktopSessionId": null,
                "timeout": null,
                "yieldMs": 250,
                "tty": null,
            }),
            &root,
            &executor,
            None,
            &cancellation,
            "call-process-fields",
            &mut emit,
        )
        .await?;
        let details = start.details.expect("process results carry details");
        assert_eq!(details["status"], json!("running"));
        assert_eq!(details["exitCode"], Value::Null);
        let session_id = details["sessionId"]
            .as_str()
            .expect("running results name their session")
            .to_owned();

        let received = run_write_stdin(
            &json!({"sessionId": session_id, "chars": "fixture input\n", "yieldMs": 250}),
            &executor,
            &cancellation,
            "write-test-input",
            &mut emit,
        )
        .await?;
        assert!(
            received.content.contains("received: fixture input"),
            "{}",
            received.content
        );
        assert!(!received.is_error);

        let ended = run_write_stdin(
            &json!({"terminate": true, "sessionId": session_id}),
            &executor,
            &cancellation,
            "call-process-fields-end",
            &mut emit,
        )
        .await?;
        assert!(
            !ended.is_error,
            "explicit termination via write_stdin must not be marked is_error"
        );
        let details = ended.details.expect("process results carry details");
        assert_eq!(details["status"], json!("exited"));
        assert!(details["exitCode"].is_number(), "{}", details);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_honors_multi_second_yield_and_stop_background_session() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let executor = LocalToolCommandExecutor::default();
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());

        // A command finishing in ~1.2s completes inline instead of prematurely backgrounding at 1s.
        let inline = run_shell(
            &json!({"command": "sleep 1.2; printf 'completed-inline'"}),
            &root,
            &executor,
            None,
            &cancellation,
            "call-inline-over-1s",
            &mut emit,
        )
        .await?;
        assert!(!inline.is_error);
        assert!(
            inline.content.contains("completed-inline"),
            "{}",
            inline.content
        );
        assert!(inline.details.is_none());
        assert!(executor.background_processes().is_empty());

        // A backgrounded session can be stopped via stop_background_session.
        let bg = run_shell(
            &json!({"command": "printf 'started\\n'; sleep 30", "yieldMs": 250}),
            &root,
            &executor,
            None,
            &cancellation,
            "call-stop-bg",
            &mut emit,
        )
        .await?;
        let id = bg.details.unwrap()["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(executor.stop_background_session(&id)?);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let snapshots = executor.background_processes();
            if snapshots.first().is_some_and(|proc| !proc.is_running()) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "background process did not settle after stop_background_session"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!executor.stop_background_session(&id)?);
        Ok(())
    }

    #[test]
    fn a_local_executor_only_keeps_sessions_while_unconfined() {
        let executor = LocalToolCommandExecutor::default();
        assert!(executor.set_sandbox_mode(crate::SandboxMode::DangerFullAccess));
        assert!(!executor.set_sandbox_mode(crate::SandboxMode::ReadOnly));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_start_and_output_poll_use_bounded_waits() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let executor = LocalToolCommandExecutor::default();
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());
        let error = run_shell(
            &json!({"command": "true", "yieldMs": 100}),
            &root,
            &executor,
            None,
            &cancellation,
            "call-process-short-start-wait",
            &mut emit,
        )
        .await
        .err()
        .expect("start rejects a wait below its 250 ms floor");
        assert!(
            error.to_string().contains("250 to 30000"),
            "unexpected error: {error:#}"
        );

        let start = run_shell(
            &json!({"command": "sleep 5", "yieldMs": 250}),
            &root,
            &executor,
            None,
            &cancellation,
            "call-process-long-read-wait",
            &mut emit,
        )
        .await?;
        let session_id = process_session_id(&start.content);
        let started = std::time::Instant::now();
        run_write_stdin(
            &json!({"sessionId": session_id, "yieldMs": 250}),
            &executor,
            &cancellation,
            "call-process-short-read",
            &mut emit,
        )
        .await?;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "a short read waited {:?}",
            started.elapsed()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_stdin_reads_keep_a_split_utf8_sequence() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let executor = LocalToolCommandExecutor::default();
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());
        let start = run_shell(
            &json!({
                "command": "printf '\\342'; sleep 0.4; printf '\\202\\254'; sleep 0.2",
                "yieldMs": 250
            }),
            &root,
            &executor,
            None,
            &cancellation,
            "call-process-split-start",
            &mut emit,
        )
        .await?;
        let session_id = process_session_id(&start.content);
        let mut output = start.content;
        for _ in 0..5 {
            let read = run_write_stdin(
                &json!({"sessionId": session_id, "yieldMs": 250}),
                &executor,
                &cancellation,
                "call-process-split-read",
                &mut emit,
            )
            .await?;
            output.push_str(&read.content);
            if output.contains('€') {
                break;
            }
        }
        assert!(output.contains('€'), "decoded output was {output:?}");
        assert!(
            !output.contains('\u{fffd}'),
            "decoded output was {output:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn grep_skips_an_overlong_line_and_continues() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut contents = vec![b'a'; MAX_GREP_LINE_BYTES + 10];
        contents.push(b'\n');
        contents.extend_from_slice(b"needle\n");
        fs::write(directory.path().join("large.txt"), contents)?;
        let workspace = ToolWorkspace::local(directory.path())?;
        let (content, details) = grep_files(
            &json!({"pattern": "needle", "path": "large.txt"}),
            &workspace,
            &CancellationToken::new(),
        )
        .await?;
        assert!(content.contains("needle"), "grep output was {content:?}");
        assert!(
            content.contains("scan limit and were skipped"),
            "grep output was {content:?}"
        );
        assert_eq!(
            details
                .as_ref()
                .and_then(|details| details["linesSkipped"].as_u64()),
            Some(1)
        );
        Ok(())
    }

    #[tokio::test]
    async fn find_limit_notice_matches_pi() -> Result<()> {
        let directory = tempfile::tempdir()?;
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(directory.path().join(name), "x")?;
        }
        let workspace = ToolWorkspace::local(directory.path())?;
        let content = find_files(
            &json!({"pattern": "*.txt", "limit": 1}),
            &workspace,
            &CancellationToken::new(),
        )
        .await?;
        assert!(
            content.contains("[1 results limit reached]"),
            "find output was {content:?}"
        );
        assert!(
            !content.contains("Use limit="),
            "find output was {content:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn ls_not_a_directory_error_uses_the_resolved_path() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let file = directory.path().join("file.txt");
        fs::write(&file, "x")?;
        let file = file.canonicalize()?;
        let workspace = ToolWorkspace::local(directory.path())?;
        let error = match list_directory(
            &json!({"path": "file.txt"}),
            &workspace,
            &CancellationToken::new(),
        )
        .await
        {
            Ok(_) => panic!("expected a Not a directory error"),
            Err(error) => error,
        };
        assert_eq!(
            error.to_string(),
            format!("Not a directory: {}", file.display())
        );
        Ok(())
    }

    #[tokio::test]
    async fn single_edit_no_change_matches_pi_message() -> Result<()> {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("file.txt"), "hello\n")?;
        let workspace = ToolWorkspace::local(directory.path())?;
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());
        let error = match edit_file(
            &json!({"path": "file.txt", "oldText": "hello", "newText": "hello"}),
            "call-edit",
            &workspace,
            &cancellation,
            &mut emit,
        )
        .await
        {
            Ok(_) => panic!("expected a no-change error"),
            Err(error) => error,
        };
        assert_eq!(
            error.to_string(),
            "No changes made to file.txt. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
        );
        Ok(())
    }

    #[test]
    fn bash_truncation_notice_is_single_inline_block() {
        let truncation = BashTruncation {
            truncated: true,
            truncated_by_lines: true,
            total_lines: 10,
            output_lines: 3,
            total_bytes: 1000,
            output_bytes: 300,
            last_line_partial: false,
            last_line_bytes: 0,
        };
        assert_eq!(
            truncation.notice(Some("/tmp/full.log")),
            Some("[Showing lines 8-10 of 10. Full output: /tmp/full.log]".to_owned())
        );
    }

    #[test]
    fn bash_timeout_status_uses_the_configured_timeout() {
        assert_eq!(
            bash_timeout_status(Some(Duration::from_millis(500))),
            "Command timed out after 0.5 seconds"
        );
        assert_eq!(bash_timeout_status(None), "Command timed out");
    }

    #[test]
    fn running_timed_out_process_mentions_its_timeout() {
        let (content, _, _) = format_process_snapshot(ToolCommandSessionSnapshot {
            id: "cmd-1".to_owned(),
            stdout: Vec::new(),
            stderr: Vec::new(),
            combined_output: Some(b"output".to_vec()),
            combined_output_text: Some("output".to_owned()),
            stdout_truncated_bytes: 0,
            stderr_truncated_bytes: 0,
            status: ToolCommandSessionStatus::Running,
            timed_out: true,
        });
        assert!(
            content.contains("reached its timeout and is being terminated"),
            "process output was {content:?}"
        );
    }

    fn test_permissions(mode: PermissionMode) -> SessionPermissions {
        SessionPermissions::from_axes(
            crate::legacy_permission_preset(mode).axes(),
            PermissionRules::empty(),
            false,
        )
    }

    struct TestConfinement(CommandConfinement);

    impl ToolCommandExecutor for TestConfinement {
        fn confinement(&self) -> CommandConfinement {
            self.0
        }

        fn execute<'a>(
            &'a self,
            _request: ToolCommandRequest,
        ) -> ToolCommandFuture<'a, ToolCommandOutput> {
            Box::pin(async { anyhow::bail!("test executor does not run commands") })
        }
    }

    #[test]
    fn a_child_inherits_the_parent_axes_and_rules_from_its_own_executor() {
        let axes = PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest);
        let parent = ChildPermission {
            axes,
            rules: PermissionRules::from_json(r#"{"allow": ["Bash(make:*)"]}"#)
                .expect("permission rules"),
            approval_lifetime: CancellationToken::new(),
            web_search: SearchSession::default(),
            action_review: ActionReview::default(),
            multi_user_privacy: false,
            read_only_subagents_only: false,
            workflow: None,
            on_task_started: None,
        };
        let make = json!({"command": "make test"});

        let unconfined = TestConfinement(CommandConfinement::Unconfined);
        let child = child_session_permissions(&parent, &unconfined);
        assert_eq!(child.axes, axes);
        assert!(!child.sandbox_active);
        assert!(
            child
                .rules
                .allow_match(&PermissionCall::new("bash", &make))
                .is_some(),
            "the child must keep the parent's rules"
        );

        let sandboxed = TestConfinement(CommandConfinement::Sandbox(SandboxMode::WorkspaceWrite));
        let child = child_session_permissions(&parent, &sandboxed);
        assert_eq!(child.axes, axes);
        assert!(child.sandbox_active, "the executor decides confinement");
        assert_eq!(child.effective_sandbox_mode(), SandboxMode::WorkspaceWrite);

        let unavailable = crate::sandbox::refuse_unconfined_commands(anyhow::anyhow!("no runtime"));
        let child = child_session_permissions(&parent, unavailable.as_ref());
        let refusal = decide(
            &PermissionCall::new("bash", &make),
            &child.context(Boundary::OutsideSandbox),
        );
        assert_eq!(refusal.action, DecisionAction::Deny);
        assert_eq!(Some(refusal.reason.as_str()), unavailable.sandbox_refusal());
        let write = json!({"path": "result.txt", "content": "file-only step"});
        assert_eq!(
            decide(
                &PermissionCall::new("write", &write),
                &child.context(Boundary::InsideSandbox)
            )
            .action,
            DecisionAction::Allow
        );
    }

    #[tokio::test]
    async fn plan_mode_allows_reads_and_exit_but_denies_mutation() {
        let mut permissions = SessionPermissions::new(
            crate::permissions::PermissionPreset::AskForApproval,
            PermissionRules::empty(),
            false,
        );
        permissions.enter_plan();
        let mut allowed = HashSet::new();
        authorize(
            &tool_call("read", json!({"path": "src/main.rs"})),
            Path::new("."),
            &mut permissions,
            None,
            &mut allowed,
            &CancellationToken::new(),
            None,
        )
        .await
        .expect("read is allowed in plan mode");
        authorize(
            &tool_call("exit_plan_mode", json!({"plan": "1. Wire it"})),
            Path::new("."),
            &mut permissions,
            None,
            &mut allowed,
            &CancellationToken::new(),
            None,
        )
        .await
        .expect("exit_plan_mode is allowed in plan mode");

        for name in ["write", "edit", "bash"] {
            let mut plan_permissions = permissions.clone();
            let error = match authorize(
                &tool_call(name, json!({"path": "src/main.rs", "command": "true"})),
                Path::new("."),
                &mut plan_permissions,
                None,
                &mut HashSet::new(),
                &CancellationToken::new(),
                None,
            )
            .await
            {
                Ok(_) => panic!("{name} was authorized in plan mode"),
                Err(error) => error,
            };
            assert!(
                error.to_string().contains("plan mode"),
                "{name} returned {error:?}"
            );
        }
    }

    #[test]
    fn goal_actions_require_a_persisted_session() {
        let mut goal = GoalState::default();
        goal.policy.persisted = false;
        let error = execute_goal_action(
            &mut goal,
            &json!({"action": "set", "title": "Ephemeral work"}),
        )
        .expect_err("an ephemeral session cannot persist a goal");
        assert!(error.to_string().contains("persisted session"), "{error:#}");
        assert!(goal.current().is_none());

        goal.policy.persisted = true;
        execute_goal_action(&mut goal, &json!({"action": "set", "title": "Saved work"}))
            .expect("a persisted session accepts goal actions");
        assert_eq!(goal.current().unwrap().title, "Saved work");
    }

    #[tokio::test]
    async fn control_tools_need_no_prompt_in_ask_or_read_only() {
        for name in ["goal", "todo", "codemode"] {
            for mode in [PermissionMode::Ask, PermissionMode::ReadOnly] {
                let mut allowed = HashSet::new();
                let mut permissions = test_permissions(mode);
                authorize(
                    &tool_call(name, json!({})),
                    Path::new("."),
                    &mut permissions,
                    None,
                    &mut allowed,
                    &CancellationToken::new(),
                    None,
                )
                .await
                .unwrap_or_else(|error| {
                    panic!("{name} was not authorized in {mode} mode: {error:?}")
                });
                assert!(allowed.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn write_and_bash_still_fail_closed_without_a_frontend() {
        for name in ["write", "bash"] {
            for mode in [PermissionMode::Ask, PermissionMode::ReadOnly] {
                let mut permissions = test_permissions(mode);
                let error = match authorize(
                    &tool_call(name, json!({})),
                    Path::new("."),
                    &mut permissions,
                    None,
                    &mut HashSet::new(),
                    &CancellationToken::new(),
                    None,
                )
                .await
                {
                    Ok(_) => panic!("{name} was authorized in {mode} mode without a frontend"),
                    Err(error) => error,
                };
                // The read-only sandbox denies file writes outright. Shell
                // calls run or ask according to the approval policy, so
                // without a sandbox they need the human prompt.
                let expected = if mode == PermissionMode::ReadOnly && name == "write" {
                    "read-only"
                } else {
                    "requires permission"
                };
                assert!(
                    error.to_string().contains(expected),
                    "{name} in {mode} mode returned {error:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn sandbox_escalation_requires_a_permission_prompt() {
        let mut permissions = test_permissions(PermissionMode::Ask);
        let call = tool_call(
            "bash",
            json!({
                "command": "cat /etc/hostname",
                "sandboxPermissions": "require_escalated",
                "justification": "inspect the host name"
            }),
        );
        let error = match authorize(
            &call,
            Path::new("."),
            &mut permissions,
            None,
            &mut HashSet::new(),
            &CancellationToken::new(),
            None,
        )
        .await
        {
            Ok(_) => panic!("escalation ran without an approval"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("requires permission"),
            "unexpected error: {error:?}"
        );

        let (client, mut receiver) = InteractionClient::channel();
        let responder = tokio::spawn(async move {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("expected an escalation permission request");
            };
            request
                .respond(InteractionResponse::Permission(
                    PermissionDecision::AllowOnce,
                ))
                .unwrap();
        });
        authorize(
            &call,
            Path::new("."),
            &mut permissions,
            Some(&client),
            &mut HashSet::new(),
            &CancellationToken::new(),
            None,
        )
        .await
        .expect("approved escalation must run");
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn additional_sandbox_permissions_are_rejected_before_execution() {
        for (name, input, expected) in [
            (
                "bash",
                json!({
                    "command": "true",
                    "sandboxPermissions": "with_additional_permissions"
                }),
                "not supported by this sandbox",
            ),
            (
                "write_stdin",
                json!({
                    "sessionId": "command-1",
                    "sandboxPermissions": "with_additional_permissions"
                }),
                "does not accept sandboxPermissions",
            ),
        ] {
            let mut permissions = test_permissions(PermissionMode::Allow);
            let error = match authorize(
                &tool_call(name, input),
                Path::new("."),
                &mut permissions,
                None,
                &mut HashSet::new(),
                &CancellationToken::new(),
                None,
            )
            .await
            {
                Ok(_) => panic!("{name} ran with unsupported additional sandbox permissions"),
                Err(error) => error,
            };
            assert!(
                error.to_string().contains(expected),
                "{name} returned {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn unknown_tools_are_side_effecting_under_ask() {
        let mut allowed = HashSet::new();
        let mut permissions = test_permissions(PermissionMode::Ask);
        let error = match authorize(
            &tool_call("future_tool", json!({})),
            Path::new("."),
            &mut permissions,
            None,
            &mut allowed,
            &CancellationToken::new(),
            None,
        )
        .await
        {
            Ok(_) => panic!("unknown tool was authorized without prompting"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("requires permission"),
            "authorization error was {error:?}"
        );
    }

    #[test]
    fn subagent_message_input_is_validated() {
        validate_background_control_input(
            &json!({"action":"message","taskId":"task-1","message":"keep going"}),
            "message",
        )
        .unwrap();
        assert_eq!(
            background_message_behavior(&json!({"mode":"follow_up"})).unwrap(),
            PromptBehavior::FollowUp
        );
        assert_eq!(
            background_message_behavior(&json!({})).unwrap(),
            PromptBehavior::Steer
        );
        assert!(
            validate_background_control_input(
                &json!({"action":"message","taskId":"task-1","message":"   "}),
                "message",
            )
            .is_err(),
            "whitespace-only messages must be rejected"
        );
        assert!(
            validate_background_control_input(
                &json!({"action":"message","taskId":"task-1","message":"hi","unknown":true}),
                "message",
            )
            .is_err(),
            "unknown message fields must be rejected"
        );
        assert!(
            validate_background_control_input(
                &json!({"action":"message","taskId":"task-1","message":"hi","mode":"later"}),
                "message",
            )
            .is_err(),
            "unsupported modes must be rejected"
        );
        assert!(
            format_background_message_outcome(
                "task-1",
                PromptBehavior::FollowUp,
                BackgroundSubagentMessageOutcome::Accepted,
            )
            .contains("otherwise stop")
        );
        assert!(
            format_background_message_outcome(
                "task-1",
                PromptBehavior::Steer,
                BackgroundSubagentMessageOutcome::NotRunning(BackgroundSubagentStatus::Cancelled),
            )
            .contains("cancelled")
        );
    }

    #[tokio::test]
    async fn approved_exec_prefix_is_limited_to_literal_commands_and_its_scope() {
        let (client, mut receiver) = InteractionClient::channel();
        let responder = tokio::spawn(async move {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("expected a permission request");
            };
            let InteractionKind::Permission {
                prefix_rule,
                reason,
                ..
            } = request.kind()
            else {
                panic!("expected a shell approval");
            };
            assert_eq!(
                prefix_rule.as_deref(),
                Some(["cargo".to_owned(), "test".to_owned()].as_slice())
            );
            assert!(reason.as_ref().is_some_and(|reason| !reason.is_empty()));
            request
                .respond(InteractionResponse::Permission(
                    PermissionDecision::AllowPrefix,
                ))
                .unwrap();
        });
        let mut allowed = HashSet::new();
        let mut permissions = test_permissions(PermissionMode::Ask);
        let cancellation = CancellationToken::new();
        let initial = tool_call(
            "bash",
            json!({
                "command": "cargo test --lib",
                "prefixRule": ["cargo", "test"]
            }),
        );
        authorize(
            &initial,
            Path::new("."),
            &mut permissions,
            Some(&client),
            &mut allowed,
            &cancellation,
            None,
        )
        .await
        .unwrap();
        responder.await.unwrap();

        let similar = tool_call("bash", json!({"command": "cargo test --locked"}));
        authorize(
            &similar,
            Path::new("."),
            &mut permissions,
            None,
            &mut allowed,
            &cancellation,
            None,
        )
        .await
        .unwrap();
        for different in [
            tool_call("bash", json!({"command": "cargo test; echo done"})),
            tool_call("bash", json!({"command": "cargo test \t$package"})),
            tool_call(
                "bash",
                json!({"command": "cargo test --locked", "sandboxPermissions": "require_escalated"}),
            ),
            tool_call(
                "bash",
                json!({"command": "cargo test --locked", "desktopSessionId": "desktop"}),
            ),
        ] {
            assert!(
                authorize(
                    &different,
                    Path::new("."),
                    &mut permissions,
                    None,
                    &mut allowed,
                    &cancellation,
                    None
                )
                .await
                .is_err(),
                "{:?}",
                different.input
            );
        }

        permissions.rules =
            PermissionRules::from_json(r#"{"ask":["Bash(cargo test:*)"]}"#).unwrap();
        assert!(
            authorize(
                &similar,
                Path::new("."),
                &mut permissions,
                None,
                &mut allowed,
                &cancellation,
                None
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn allow_session_is_scoped_to_the_shell_operation() {
        let (client, mut receiver) = InteractionClient::channel();
        let responder = tokio::spawn(async move {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("expected a permission request");
            };
            request
                .respond(InteractionResponse::Permission(
                    PermissionDecision::AllowSession,
                ))
                .unwrap();
        });
        let mut allowed = HashSet::new();
        let mut permissions = test_permissions(PermissionMode::Ask);
        let terminate = tool_call("write_stdin", json!({"terminate": true, "sessionId": "x"}));
        authorize(
            &terminate,
            Path::new("."),
            &mut permissions,
            Some(&client),
            &mut allowed,
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        responder.await.unwrap();
        assert_eq!(allowed.len(), 1);
        authorize(
            &terminate,
            Path::new("."),
            &mut permissions,
            None,
            &mut allowed,
            &CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        for different in [
            tool_call("write_stdin", json!({"terminate": true, "sessionId": "y"})),
            tool_call("bash", json!({"command": "true"})),
        ] {
            let error = authorize(
                &different,
                Path::new("."),
                &mut permissions,
                None,
                &mut allowed,
                &CancellationToken::new(),
                None,
            )
            .await
            .err()
            .expect("changed process call must ask again");
            assert!(
                error.to_string().contains("requires permission"),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn permission_grant_exact_binds_working_directory_and_execution_boundary() {
        let mut permissions = test_permissions(PermissionMode::Ask);
        let call = tool_call("bash", json!({"command": "echo approved"}));
        let mut allowed = HashSet::from([session_permission_key(
            &call,
            Path::new("workspace"),
            &permissions,
            Boundary::SandboxUnavailable,
        )]);
        let cancellation = CancellationToken::new();
        authorize(
            &call,
            Path::new("workspace"),
            &mut permissions,
            None,
            &mut allowed,
            &cancellation,
            None,
        )
        .await
        .unwrap();

        let escalated = tool_call(
            "bash",
            json!({
                "command": "echo approved",
                "sandboxPermissions": "require_escalated",
                "justification": "run on the host"
            }),
        );
        let tty = tool_call("bash", json!({"command": "echo approved", "tty": true}));
        for (different, root) in [
            (&call, Path::new("another-workspace")),
            (&escalated, Path::new("workspace")),
            (&tty, Path::new("workspace")),
        ] {
            assert!(
                authorize(
                    different,
                    root,
                    &mut permissions,
                    None,
                    &mut allowed,
                    &cancellation,
                    None,
                )
                .await
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn permission_grant_revocation_cancels_a_pending_approval_on_an_old_snapshot() {
        let mut current = test_permissions(PermissionMode::Ask);
        let mut snapshot = current.clone();
        let call = tool_call("bash", json!({"command": "echo waiting"}));
        let (interaction, mut receiver) = InteractionClient::channel();
        let cancellation = CancellationToken::new();
        let mut old_grants = HashSet::new();
        {
            let approval = authorize(
                &call,
                Path::new("."),
                &mut snapshot,
                Some(&interaction),
                &mut old_grants,
                &cancellation,
                None,
            );
            tokio::pin!(approval);
            let pending = tokio::select! {
                event = receiver.recv() => event,
                _ = &mut approval => panic!("approval finished before the user responded"),
            };
            assert!(matches!(pending, Some(InteractionEvent::Request(_))));
            current.revoke_session_grants(&mut HashSet::new());
            let error = approval.await.err().expect("stale approval was accepted");
            assert!(
                error.to_string().contains("permission settings changed"),
                "{error:#}"
            );
        }
        assert!(old_grants.is_empty());
    }

    #[test]
    fn workflow_directory_targeting_project_config_stays_outside_sandbox() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let root = base.join(".vanora/subagent-worktrees/wt1");
        fs::create_dir_all(root.join("src"))?;
        fs::create_dir_all(root.join(".vanora"))?;
        fs::create_dir_all(root.join("nested/.vanora"))?;

        let permissions = SessionPermissions::new(
            PermissionPreset::AskForApproval,
            PermissionRules::empty(),
            true,
        );
        let grants = HashSet::new();

        // A normal subdirectory inside a worktree under `~/.vanora` stays InsideSandbox.
        let src_call = tool_call(
            "workflow_directory",
            json!({"action": "write", "path": root.join("src"), "agent": "worker"}),
        );
        assert!(authorize_without_wait(&src_call, &root, &permissions, &grants)?.is_some());

        // Project `.vanora` folders inside the workspace stay OutsideSandbox and require approval.
        for path in [root.join(".vanora"), root.join("nested/.vanora")] {
            let call = tool_call(
                "workflow_directory",
                json!({"action": "write", "path": path, "agent": "worker"}),
            );
            assert!(
                authorize_without_wait(&call, &root, &permissions, &grants)?.is_none(),
                "{path:?} must not downgrade to InsideSandbox"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_to_vanora_blocked_while_approved_vanora_write_succeeds() -> Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?.join("workspace");
        fs::create_dir_all(root.join(".vanora"))?;
        fs::write(root.join(".vanora/mcp.json"), "{\"before\":true}\n")?;
        symlink(".vanora", root.join("cfg"))?;

        let workspace = ToolWorkspace::local(&root)?;
        workspace.set_file_access(true, true);
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let mcp = McpClientManager::empty(root.clone());
        let cancellation = CancellationToken::new();
        let mut permissions = SessionPermissions::new(
            PermissionPreset::AskForApproval,
            PermissionRules::empty(),
            true,
        );

        // `cfg/mcp.json` authorizes as InsideSandbox without a prompt, but execution blocks it.
        let symlink_write = tool_call("write", json!({"path": "cfg/mcp.json", "content": "bad"}));
        let authorized =
            authorize_without_wait(&symlink_write, &root, &permissions, &HashSet::new())?
                .context("symlink alias initially appeared inside workspace")?;
        let result = execute_parallel_tool(
            authorized,
            &root,
            &workspace,
            &executor,
            None,
            None,
            &mcp,
            &cancellation,
            None,
            &mut |_| Ok(()),
        )
        .await;
        assert!(result.is_error, "{}", result.content);
        assert!(result.content.contains(".vanora"), "{}", result.content);
        assert_eq!(
            fs::read_to_string(root.join(".vanora/mcp.json"))?,
            "{\"before\":true}\n"
        );

        // Explicitly naming `.vanora/mcp.json` asks for OutsideSandbox approval and works once approved.
        let explicit = tool_call(
            "write",
            json!({"path": ".vanora/mcp.json", "content": "{\"after\":true}\n"}),
        );
        assert!(authorize_without_wait(&explicit, &root, &permissions, &HashSet::new())?.is_none());
        let (client, mut receiver) = InteractionClient::channel();
        let responder = tokio::spawn(async move {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("expected outside approval for .vanora write");
            };
            request
                .respond(InteractionResponse::Permission(
                    PermissionDecision::AllowOnce,
                ))
                .unwrap();
        });
        let approved = authorize(
            &explicit,
            &root,
            &mut permissions,
            Some(&client),
            &mut HashSet::new(),
            &cancellation,
            None,
        )
        .await?;
        responder.await?;
        let result = execute_parallel_tool(
            approved,
            &root,
            &workspace,
            &executor,
            None,
            None,
            &mcp,
            &cancellation,
            None,
            &mut |_| Ok(()),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            fs::read_to_string(root.join(".vanora/mcp.json"))?,
            "{\"after\":true}\n"
        );
        Ok(())
    }

    #[tokio::test]
    async fn write_stdin_escalated_and_mode_downgrade_require_outside_approval() {
        let mut permissions = SessionPermissions::new(
            PermissionPreset::AskForApproval,
            PermissionRules::empty(),
            true,
        );
        permissions.record_shell_session("cmd-1", true, SandboxMode::WorkspaceWrite);
        permissions.record_shell_session("sbx-write", false, SandboxMode::WorkspaceWrite);
        permissions.record_shell_session("sbx-ro", false, SandboxMode::ReadOnly);

        // Escalated session requires OutsideSandbox approval on write_stdin.
        let escalated_stdin = tool_call(
            "write_stdin",
            json!({"sessionId": "cmd-1", "chars": "ls\n"}),
        );
        assert_eq!(
            permission_boundary(&escalated_stdin, &permissions),
            Boundary::OutsideSandbox
        );
        assert!(
            authorize_without_wait(
                &escalated_stdin,
                Path::new("."),
                &permissions,
                &HashSet::new()
            )
            .unwrap()
            .is_none()
        );

        // Sandboxed WorkspaceWrite session stays InsideSandbox while in WorkspaceWrite.
        let write_stdin = tool_call(
            "write_stdin",
            json!({"sessionId": "sbx-write", "chars": "ls\n"}),
        );
        assert_eq!(
            permission_boundary(&write_stdin, &permissions),
            Boundary::InsideSandbox
        );

        // Entering plan mode (ReadOnly) turns the prior WorkspaceWrite session into OutsideSandbox (denied in plan).
        permissions.enter_plan();
        assert_eq!(
            permission_boundary(&write_stdin, &permissions),
            Boundary::OutsideSandbox
        );
        assert!(
            authorize_without_wait(&write_stdin, Path::new("."), &permissions, &HashSet::new())
                .is_err()
        );
        // A session spawned under ReadOnly remains InsideSandbox in plan mode.
        let ro_stdin = tool_call(
            "write_stdin",
            json!({"sessionId": "sbx-ro", "chars": "ls\n"}),
        );
        assert_eq!(
            permission_boundary(&ro_stdin, &permissions),
            Boundary::InsideSandbox
        );
        assert!(
            authorize_without_wait(&ro_stdin, Path::new("."), &permissions, &HashSet::new())
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn host_tasks_respects_authorization_and_read_only_mode() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let workspace = ToolWorkspace::local(&root)?;
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let (client, mut receiver) = InteractionClient::channel();
        let client = client.with_host_coordination(Arc::new(AtomicBool::new(true)));
        let cancellation = CancellationToken::new();

        // Deny rule blocks host_tasks before any HostCoordination interaction is emitted.
        let mut denied_perms = SessionPermissions::new(
            PermissionPreset::AskForApproval,
            PermissionRules::from_json(r#"{"deny":["host_tasks"]}"#)?,
            true,
        );
        let mut mcp = McpClientManager::empty(root.clone());
        let mut goal = GoalState::default();
        let mut todos = TodoState::default();
        let mut codemode_store = crate::codemode::CodeModeStore::default();
        let mut workflows = crate::workflow::WorkflowRegistry::default();
        let subagent_config = SubagentConfig {
            provider: "anthropic".parse().expect("provider"),
            api: None,
            model: "test-model".to_owned(),
            api_key: String::new(),
            api_key_override: None,
            base_url_override: None,
            base_url: None,
            google_cloud_project: None,
            google_cloud_location: None,
            agent_user_dir: root.join("agents"),
            agent_project_dir: root.join("project-agents"),
            plugin_subagent_paths: Vec::new(),
            subagent_models: Default::default(),
            fork_messages: Default::default(),
            request_options: crate::ProviderRequestOptions::default(),
            provider_overrides: Default::default(),
            codemode_mode: crate::CodeModeMode::On,
            codemode_inline_budget: None,
            tool_execution_mode: crate::ToolExecutionMode::Sequential,
            system_prompt: String::new(),
            origin: None,
            team: Default::default(),
        };
        let mut allowed = HashSet::new();
        let mut started_at = None;
        let denied = execute(ToolExecuteContext {
            call: &tool_call("host_tasks", json!({"operation": "discover"})),
            root: &root,
            workspace: &workspace,
            command_executor: &executor,
            desktop: None,
            permissions: &mut denied_perms,
            reviewer: None,
            interaction: Some(&client),
            queue: None,
            session_allowed_tools: &mut allowed,
            mcp: &mut mcp,
            goal: &mut goal,
            todos: &mut todos,
            persist_goal: &mut |_| Ok(()),
            persist_todos: &mut |_| Ok(()),
            publish_preview: None,
            persist_plan: &mut |_| Ok(()),
            emit_event: &mut |_| Ok(()),
            codemode_store: &mut codemode_store,
            workflows: &mut workflows,
            persist_codemode_store: &mut |_| Ok(()),
            subagent_config: &subagent_config,
            background_subagents: None,
            cancellation: &cancellation,
            allowed_tools: None,
            model_image_resize: None,
            execution_started_at: &mut started_at,
            plugins: None,
            session_id: "s1",
            session_search: None,
            plugin_actions: None,
            multi_user_mode: crate::multi_user::SuperAgentTurnMode::SingleUser,
        })
        .await;
        assert!(denied.is_error);
        assert!(
            denied.content.contains("denied by permission rule"),
            "{}",
            denied.content
        );

        // ReadOnly mode denies host_tasks delegate even when plan mode is inactive.
        let mut ro_perms =
            SessionPermissions::new(PermissionPreset::ReadOnly, PermissionRules::empty(), true);
        let ro_denied = execute(ToolExecuteContext {
            call: &tool_call(
                "host_tasks",
                json!({
                    "operation": "delegate",
                    "selection": "test-selection",
                    "task": "run",
                    "reason": "test"
                }),
            ),
            root: &root,
            workspace: &workspace,
            command_executor: &executor,
            desktop: None,
            permissions: &mut ro_perms,
            reviewer: None,
            interaction: Some(&client),
            queue: None,
            session_allowed_tools: &mut allowed,
            mcp: &mut mcp,
            goal: &mut goal,
            todos: &mut todos,
            persist_goal: &mut |_| Ok(()),
            persist_todos: &mut |_| Ok(()),
            publish_preview: None,
            persist_plan: &mut |_| Ok(()),
            emit_event: &mut |_| Ok(()),
            codemode_store: &mut codemode_store,
            workflows: &mut workflows,
            persist_codemode_store: &mut |_| Ok(()),
            subagent_config: &subagent_config,
            background_subagents: None,
            cancellation: &cancellation,
            allowed_tools: None,
            model_image_resize: None,
            execution_started_at: &mut started_at,
            plugins: None,
            session_id: "s1",
            session_search: None,
            plugin_actions: None,
            multi_user_mode: crate::multi_user::SuperAgentTurnMode::SingleUser,
        })
        .await;
        assert!(ro_denied.is_error);
        assert!(
            ro_denied.content.contains("read-only"),
            "{}",
            ro_denied.content
        );
        drop(client);
        assert!(receiver.recv().await.is_none());
        Ok(())
    }
}

#[cfg(test)]
mod subagent_list_tests {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    use crate::subagents::{ResolvedSubagentModel, SubagentModelSource, SubagentRoleModel};

    use super::*;

    fn test_config(root: &Path) -> SubagentConfig {
        SubagentConfig {
            provider: "anthropic".parse().expect("provider"),
            api: None,
            model: "parent-model".to_owned(),
            api_key: String::new(),
            api_key_override: None,
            base_url_override: None,
            base_url: None,
            google_cloud_project: None,
            google_cloud_location: None,
            agent_user_dir: root.join("user-agents"),
            agent_project_dir: root.join("project-agents"),
            plugin_subagent_paths: Vec::new(),
            subagent_models: Default::default(),
            fork_messages: Default::default(),
            request_options: crate::ProviderRequestOptions::default(),
            provider_overrides: HashMap::new(),
            codemode_mode: crate::CodeModeMode::On,
            codemode_inline_budget: None,
            tool_execution_mode: crate::ToolExecutionMode::Sequential,
            system_prompt: String::new(),
            origin: None,
            team: Default::default(),
        }
    }

    #[test]
    fn list_shows_builtin_roles_and_resolved_models() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = test_config(directory.path());
        config.subagent_models.roles.insert(
            "worker".to_owned(),
            SubagentRoleModel {
                model: "worker-model".to_owned(),
                source: SubagentModelSource::User,
            },
        );

        let (output, is_error) = list_subagents(&json!({"action": "list"}), &config)?;
        assert!(!is_error);
        assert!(output.contains("`explorer` (builtin)"));
        assert!(
            output.contains(
                "access: read-only, default isolation: direct, tools: read, grep, find, ls, lsp, lsp_diagnostics"
            ),
            "{output}"
        );
        assert!(output.contains("`worker` (builtin)"));
        assert!(
            output.contains(
                "access: writable, default isolation: worktree, tools: read, write, edit"
            ),
            "{output}"
        );
        assert!(output.contains("model: worker-model (user)"));
        assert!(output.contains("`reviewer` (builtin)"));
        assert!(
            output.contains("access: read-only, default isolation: worktree"),
            "{output}"
        );
        assert!(output.contains("model: parent-model (parent)"));
        Ok(())
    }

    #[tokio::test]
    async fn project_subagent_approval_uses_discovered_definitions_and_effective_policy()
    -> Result<()> {
        use crate::permissions::{
            ApprovalPolicy, GranularApprovalPolicy, PermissionAxes, SandboxMode,
        };

        let directory = tempfile::tempdir()?;
        let config = test_config(directory.path());
        let discover = || {
            discover_agent_catalog(
                &config.agent_user_dir,
                &config.agent_project_dir,
                AgentScope::Both,
            )
        };
        assert!(discover()?.1.is_empty());

        std::fs::create_dir_all(&config.agent_project_dir)?;
        std::fs::write(
            config.agent_project_dir.join("worker.toml"),
            "name = \"worker\"\ndescription = \"project worker\"\ntools = [\"read\"]\ndeveloper_instructions = \"Instructions\"\n",
        )?;
        let (definitions, project_ids) = discover()?;
        assert_eq!(project_ids, HashSet::from(["worker".to_owned()]));
        let definition = &definitions["worker"];
        assert!(!definition.builtin);
        let mut updated = definition.clone();
        updated.disallowed_tools.push("read".to_owned());
        assert_ne!(
            project_subagent_grant_key(definition),
            project_subagent_grant_key(&updated)
        );

        for (approval, expected) in [
            (ApprovalPolicy::Never, Some("approval policy is `never`")),
            (
                ApprovalPolicy::Granular(GranularApprovalPolicy {
                    project_mcp: true,
                    ..Default::default()
                }),
                Some("project agent approval is disabled"),
            ),
            (
                ApprovalPolicy::Granular(GranularApprovalPolicy {
                    project_agents: true,
                    ..Default::default()
                }),
                None,
            ),
        ] {
            let permissions = SessionPermissions::from_axes(
                PermissionAxes::new(SandboxMode::WorkspaceWrite, approval),
                PermissionRules::empty(),
                true,
            );
            let mut grants = HashSet::from([project_subagent_grant_key(definition)]);
            let result = confirm_project_agents(
                &std::collections::BTreeSet::from(["worker".to_owned()]),
                &definitions,
                &json!({"agent": "worker"}),
                &ChildPermission::inherit(&permissions),
                None,
                &mut grants,
                &CancellationToken::new(),
            )
            .await;
            if let Some(expected) = expected {
                let error = result.expect_err("disabled approval cannot reuse a grant");
                assert!(error.to_string().contains(expected), "{error:#}");
            } else {
                result?;
            }
        }
        Ok(())
    }

    #[test]
    fn model_validation_accepts_the_parent_and_rejects_an_unknown_role_model() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let config = test_config(directory.path());
        assert!(
            config
                .validate_subagent_model(&ResolvedSubagentModel {
                    model: "parent-model".to_owned(),
                    source: SubagentModelSource::Parent,
                })
                .is_ok()
        );
        assert!(
            config
                .validate_subagent_model(&ResolvedSubagentModel {
                    model: "__missing_role_model__".to_owned(),
                    source: SubagentModelSource::User,
                })
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn qualified_role_model_uses_its_own_provider() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = test_config(directory.path());
        config.provider_overrides.insert(
            "openai".to_owned(),
            crate::session_config::RuntimeProviderOverrides {
                api_key: Some("test-openai-key".to_owned()),
                ..Default::default()
            },
        );
        let resolved = ResolvedSubagentModel {
            model: "openai/gpt-4.1-mini".to_owned(),
            source: SubagentModelSource::User,
        };
        config.validate_subagent_model(&resolved)?;
        let (provider, child) = config.subagent_client(&resolved).await?;
        assert_eq!(provider.history_identity().0, "openai");
        assert_eq!(provider.history_identity().2, "gpt-4.1-mini");
        assert_eq!(
            child.context("child provider settings")?.api_key,
            "test-openai-key"
        );
        assert_eq!(config.provider.id(), "anthropic");
        Ok(())
    }
}

#[cfg(test)]
mod subagent_result_tests {
    use std::collections::HashMap;
    use std::path::Path;

    use super::*;

    fn test_config(root: &Path) -> SubagentConfig {
        SubagentConfig {
            provider: "anthropic".parse().expect("provider"),
            api: None,
            model: "parent-model".to_owned(),
            api_key: String::new(),
            api_key_override: None,
            base_url_override: None,
            base_url: None,
            google_cloud_project: None,
            google_cloud_location: None,
            agent_user_dir: root.join("user-agents"),
            agent_project_dir: root.join("project-agents"),
            plugin_subagent_paths: Vec::new(),
            subagent_models: Default::default(),
            fork_messages: Default::default(),
            request_options: crate::ProviderRequestOptions::default(),
            provider_overrides: HashMap::new(),
            codemode_mode: crate::CodeModeMode::On,
            codemode_inline_budget: None,
            tool_execution_mode: crate::ToolExecutionMode::Sequential,
            system_prompt: String::new(),
            origin: None,
            team: Default::default(),
        }
    }

    #[test]
    fn result_header_shows_resolved_model() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let config = test_config(directory.path());
        let definitions = crate::subagents::discover_agents(
            &config.agent_user_dir,
            &config.agent_project_dir,
            AgentScope::User,
        )?
        .into_iter()
        .map(|definition| (definition.id.clone(), definition))
        .collect::<BTreeMap<_, _>>();
        let results = vec![crate::subagent_runtime::SubagentExecutionResult {
            agent: "worker".to_owned(),
            cwd: None,
            result: Ok("done".to_owned()),
        }];

        let (output, is_error) = format_subagent_results(results, &definitions, &config);
        assert!(!is_error);
        assert!(output.contains("[model: parent-model (parent)]"));
        Ok(())
    }
}

#[cfg(test)]
mod flat_tool_tests {
    use std::collections::HashSet;

    use crate::{BackgroundSubagentManager, PermissionMode};

    #[test]
    fn exposes_flat_orchestration_and_web_tools() {
        let names = super::definitions()
            .into_iter()
            .map(|tool| tool.name)
            .collect::<HashSet<_>>();
        for name in [
            "agent",
            "task_list",
            "task_get",
            "task_stop",
            "send_message",
            "list_agents",
            "agent_workspaces",
            "workflow",
            "web_fetch",
            "web_search",
        ] {
            assert!(names.contains(name), "missing tool {name}");
        }
        assert!(
            !names.contains("subagent"),
            "the subagent umbrella must be gone"
        );
        let workflow = super::definitions()
            .into_iter()
            .find(|tool| tool.name == "workflow")
            .expect("workflow");
        assert!(
            workflow.input_schema.get("required").is_none(),
            "workflow must default to start"
        );
        assert!(
            workflow.description.contains("isolation: 'worktree'"),
            "workflow description must guide worktree isolation: {}",
            workflow.description
        );
        assert!(
            workflow.description.contains("_worktree"),
            "workflow description must document _worktree schema metadata: {}",
            workflow.description
        );
        let team_list = super::definitions()
            .into_iter()
            .find(|tool| tool.name == "team_session_list")
            .expect("team_session_list");
        assert!(
            team_list.description.contains("worktree"),
            "team_session_list description must mention worktrees: {}",
            team_list.description
        );
        let prompt = crate::agent::model_system_prompt(
            crate::agent::default_system_prompt(),
            &super::definitions(),
        );
        assert!(
            prompt.contains("independent Git worktrees by default"),
            "system prompt must guide workflow worktree isolation: {prompt}"
        );
        assert!(
            prompt.contains("separate Git worktrees and branches"),
            "system prompt must guide team worktree isolation: {prompt}"
        );
    }

    #[tokio::test]
    async fn team_session_list_includes_teammate_workspace_paths() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("team");
        let main_ws = dir.path().join("repo");
        let wt_ws = dir.path().join("wt-feature");
        std::fs::create_dir_all(&main_ws).unwrap();
        std::fs::create_dir_all(&wt_ws).unwrap();
        let lead = crate::team::TeamMembership::for_test(&base, &main_ws);
        let mate = crate::team::TeamMembership::for_test(&base, &wt_ws);
        lead.join("lead-session", Some("shared-crew")).unwrap();
        mate.join("mate-session", Some("shared-crew")).unwrap();

        let workspace = crate::tool_fs::ToolWorkspace::local(&main_ws).unwrap();
        let executor: std::sync::Arc<dyn crate::tool_command::ToolCommandExecutor> =
            std::sync::Arc::new(crate::tool_command::LocalToolCommandExecutor::default());
        let mut permissions = crate::permissions::SessionPermissions::new(
            crate::legacy_permission_preset(PermissionMode::Allow),
            crate::permissions::PermissionRules::empty(),
            false,
        );
        let mut allowed = HashSet::new();
        let mut mcp = crate::mcp::McpClientManager::empty(main_ws.clone());
        let mut goal = crate::GoalState::default();
        let mut todos = crate::TodoState::default();
        let mut store = crate::codemode::CodeModeStore::new();
        let mut workflows = crate::workflow::WorkflowRegistry::default();
        let config = crate::SubagentConfig {
            provider: "anthropic".parse().unwrap(),
            api: None,
            model: "test-model".to_owned(),
            api_key: String::new(),
            api_key_override: None,
            base_url_override: None,
            base_url: None,
            google_cloud_project: None,
            google_cloud_location: None,
            agent_user_dir: dir.path().join("agents"),
            agent_project_dir: main_ws.join(".vanora/agents"),
            plugin_subagent_paths: Vec::new(),
            subagent_models: Default::default(),
            fork_messages: Default::default(),
            request_options: crate::ProviderRequestOptions::default(),
            provider_overrides: std::collections::HashMap::new(),
            codemode_mode: crate::CodeModeMode::On,
            codemode_inline_budget: None,
            tool_execution_mode: crate::ToolExecutionMode::Sequential,
            system_prompt: String::new(),
            origin: None,
            team: lead.clone(),
        };
        let call = crate::model::ToolCall {
            id: "call-team-list".to_owned(),
            name: "team_session_list".to_owned(),
            input: serde_json::json!({}),
            arguments_error: None,
        };
        let mut persist_goal = |_: &crate::GoalState| Ok(());
        let mut persist_todos = |_: &crate::TodoState| Ok(());
        let mut persist_plan = |_: &crate::permissions::PlanState| Ok(());
        let mut emit_event = |_: crate::AgentEvent| Ok(());
        let mut persist_store = |_: &crate::codemode::StoreWrites| Ok(());
        let mut execution_started_at = None;
        let cancellation = crate::CancellationToken::new();
        let result = super::execute(super::ToolExecuteContext {
            call: &call,
            root: &main_ws,
            workspace: &workspace,
            command_executor: &executor,
            desktop: None,
            permissions: &mut permissions,
            reviewer: None,
            interaction: None,
            queue: None,
            session_allowed_tools: &mut allowed,
            mcp: &mut mcp,
            goal: &mut goal,
            todos: &mut todos,
            persist_goal: &mut persist_goal,
            persist_todos: &mut persist_todos,
            publish_preview: None,
            persist_plan: &mut persist_plan,
            emit_event: &mut emit_event,
            codemode_store: &mut store,
            workflows: &mut workflows,
            persist_codemode_store: &mut persist_store,
            subagent_config: &config,
            background_subagents: None,
            cancellation: &cancellation,
            allowed_tools: None,
            model_image_resize: None,
            execution_started_at: &mut execution_started_at,
            plugins: None,
            session_id: "lead-session",
            session_search: None,
            plugin_actions: None,
            multi_user_mode: crate::multi_user::SuperAgentTurnMode::SingleUser,
        })
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("mate-session"),
            "{}",
            result.content
        );
        assert!(
            result
                .content
                .contains(&format!("workspace={}", wt_ws.display())),
            "team_session_list should report teammate workspace: {}",
            result.content
        );
    }

    #[tokio::test]
    async fn sibling_roster_lists_runs_with_task_ids() {
        let manager = BackgroundSubagentManager::new();
        let start = crate::subagent_runtime::BackgroundSubagentStart {
            kind: crate::subagent_runtime::BackgroundSubagentKind::Single,
            tasks: vec![crate::subagent_runtime::BackgroundSubagentTaskSpec {
                agent: "worker".to_owned(),
                prompt: "inspect".to_owned(),
                cwd: None,
                isolation: None,
                owns: Vec::new(),
                context: crate::SubagentContext::Fresh,
                model: None,
                model_source: None,
                schema: None,
            }],
            parent_session_id: None,
            origin: None,
        };
        let registration = manager.begin_run(start, false).expect("run registration");
        let roster = super::sibling_roster(&manager, None);
        assert!(roster.contains(registration.run.task_id()), "{roster}");
        assert!(roster.contains("worker"), "{roster}");
        assert!(roster.contains("running"), "{roster}");
        assert!(!roster.contains("owns=["), "{roster}");

        let owned = crate::subagent_runtime::BackgroundSubagentStart {
            kind: crate::subagent_runtime::BackgroundSubagentKind::Single,
            tasks: vec![crate::subagent_runtime::BackgroundSubagentTaskSpec {
                agent: "worker".to_owned(),
                prompt: "edit core".to_owned(),
                cwd: None,
                isolation: None,
                owns: vec!["crates/vanora-core".to_owned()],
                context: crate::SubagentContext::Fresh,
                model: None,
                model_source: None,
                schema: None,
            }],
            parent_session_id: Some("session-a".to_owned()),
            origin: None,
        };
        let owned_registration = manager.begin_run(owned, false).expect("owned registration");
        let roster = super::sibling_roster(&manager, Some("session-a"));
        assert!(
            roster.contains("owns=[crates/vanora-core]"),
            "sibling roster should include owns: {roster}"
        );
        let foreign_roster = super::sibling_roster(&manager, Some("session-b"));
        assert!(
            !foreign_roster.contains(owned_registration.run.task_id()),
            "sibling roster must exclude runs belonging to another session: {foreign_roster}"
        );
        let (foreign_list, _) =
            super::list_subagent_runs(Some(&manager), Some("session-b")).unwrap();
        assert!(
            !foreign_list.contains(owned_registration.run.task_id()),
            "task_list must exclude runs belonging to another session: {foreign_list}"
        );
        assert!(
            super::ensure_subagent_belongs_to_session(
                owned_registration.run.task_id(),
                Some("session-a"),
                Some("session-b"),
            )
            .is_err()
        );
        let allowed = HashSet::from(["agent".to_owned()]);
        assert!(
            super::definitions_for_with_plugins(Some(&allowed), None, true).is_err(),
            "definitions_for_with_plugins must reject parent-only tool names"
        );
        let snapshot = manager.snapshot(owned_registration.run.task_id()).unwrap();
        let progress = super::format_subagent_step_progress(&snapshot.steps[0], snapshot.status);
        assert!(
            progress.contains("owns [crates/vanora-core]"),
            "task_get progress should include owns: {progress}"
        );
    }

    #[test]
    fn child_agents_can_message_but_not_spawn() {
        let messaging = ["send_message", "task_list", "task_get", "list_agents"]
            .into_iter()
            .map(str::to_owned)
            .collect::<HashSet<_>>();
        assert!(super::definitions_for(Some(&messaging)).is_ok());
        let spawning = HashSet::from(["agent".to_owned()]);
        assert!(super::definitions_for(Some(&spawning)).is_err());
    }

    #[test]
    fn uses_the_turn_limit_as_an_exclusive_bound() {
        assert!(!super::turn_limit_exceeded(1, Some(1)));
        assert!(super::turn_limit_exceeded(2, Some(1)));
        assert!(!super::turn_limit_exceeded(100, None));
    }

    #[test]
    fn maps_definition_permission_and_effort() {
        let mut definition = crate::subagents::SubagentDefinition {
            id: "test".to_owned(),
            name: "test".to_owned(),
            builtin: false,
            description: String::new(),
            tools: Vec::new(),
            model: None,
            isolation: crate::subagents::SubagentIsolation::Worktree,
            disallowed_tools: Vec::new(),
            permission_mode: None,
            max_turns: None,
            effort: None,
            instructions: String::new(),
        };
        definition.permission_mode = Some("read-only".to_owned());
        assert_eq!(
            super::definition_permission_mode(&definition, PermissionMode::Allow).unwrap(),
            PermissionMode::ReadOnly
        );
        definition.permission_mode = Some("unknown".to_owned());
        assert!(super::definition_permission_mode(&definition, PermissionMode::Allow).is_err());

        definition.effort = Some("high".to_owned());
        assert_eq!(
            super::definition_thinking_level(&definition).unwrap(),
            Some(crate::provider::ThinkingLevel::High)
        );
        definition.effort = Some("turbo".to_owned());
        assert!(super::definition_thinking_level(&definition).is_err());
    }
}

#[cfg(test)]
pub(crate) mod subagent_sync_tests {
    use std::collections::HashSet;
    use std::fs;
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::classifier::test_support::{MockResponse, MockTransport};
    use crate::provider::{ProviderRequestOptions, ProviderTransport};
    use crate::tool_command::LocalToolCommandExecutor;

    fn sse(event: &str, data: serde_json::Value) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    pub(crate) fn text_response(text: &str) -> Vec<u8> {
        agent_response(json!({"type": "text", "text": text}), "end_turn").body
    }

    fn agent_response(block: Value, stop_reason: &str) -> MockResponse {
        let body = [
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_sync",
                        "type": "message",
                        "role": "assistant",
                        "content": [],
                        "model": "test-model",
                        "stop_reason": null,
                        "usage": {"input_tokens": 1, "output_tokens": 0}
                    }
                }),
            ),
            sse(
                "content_block_start",
                json!({"type": "content_block_start", "index": 0, "content_block": block}),
            ),
            sse(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
            sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": stop_reason},
                    "usage": {"output_tokens": 1}
                }),
            ),
            sse("message_stop", json!({"type": "message_stop"})),
        ]
        .concat();
        MockResponse::new(200, body)
    }

    fn sync_test_config(root: &Path, transport: Arc<dyn ProviderTransport>) -> SubagentConfig {
        SubagentConfig {
            provider: "anthropic".parse().expect("provider"),
            api: None,
            model: "test-model".to_owned(),
            api_key: "test-key".to_owned(),
            api_key_override: None,
            base_url_override: None,
            base_url: None,
            google_cloud_project: None,
            google_cloud_location: None,
            agent_user_dir: root.join("agents"),
            agent_project_dir: root.join("project-agents"),
            plugin_subagent_paths: Vec::new(),
            subagent_models: Default::default(),
            fork_messages: Default::default(),
            request_options: ProviderRequestOptions {
                http_transport: Some(transport),
                ..Default::default()
            },
            provider_overrides: Default::default(),
            codemode_mode: crate::CodeModeMode::On,
            codemode_inline_budget: None,
            tool_execution_mode: crate::ToolExecutionMode::Sequential,
            system_prompt: "test system prompt".to_owned(),
            origin: None,
            team: Default::default(),
        }
    }

    #[tokio::test]
    async fn sync_agent_returns_the_child_output() {
        let transport = MockTransport::with_responses(vec![agent_response(
            json!({"type":"text", "text":"sync-ok"}),
            "end_turn",
        )]);
        let directory = tempfile::tempdir().expect("temporary workspace");
        let root = directory.path();
        let agents = root.join("agents");
        fs::create_dir_all(&agents).expect("agent directory");
        fs::write(
            agents.join("worker.toml"),
            "name = \"worker\"\ndescription = \"sync test\"\ntools = [\"read\"]\nisolation = \"none\"\ndeveloper_instructions = \"Answer.\"\n",
        )
        .expect("agent definition");
        let workspace = ToolWorkspace::local(root).expect("tool workspace");
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let config = sync_test_config(root, transport);
        let cancellation = CancellationToken::new();
        let result = super::run_subagents(
            &json!({"agent": "worker", "task": "say hi", "background": false}),
            root,
            &workspace,
            &executor,
            super::ChildPermission {
                axes: crate::permissions::PermissionPreset::FullAccess.axes(),
                rules: PermissionRules::empty(),
                approval_lifetime: CancellationToken::new(),
                web_search: SearchSession::default(),
                action_review: ActionReview::default(),
                multi_user_privacy: false,
                read_only_subagents_only: false,
                workflow: None,
                on_task_started: None,
            },
            None,
            &mut HashSet::new(),
            &config,
            None,
            None,
            &cancellation,
            &mut SubagentToolMetadata::default(),
        )
        .await
        .expect("sync agent");
        assert!(!result.1, "{}", result.0);
        assert!(result.0.contains("sync-ok"), "{}", result.0);
        assert!(!result.0.contains("Started background"), "{}", result.0);
    }

    #[tokio::test]
    async fn direct_agent_writes_to_an_approved_non_git_directory() {
        let backend = tempfile::tempdir().unwrap();
        let frontend = tempfile::tempdir().unwrap();
        let root = backend.path();
        let frontend = frontend.path().canonicalize().unwrap();
        let transport = MockTransport::with_responses(vec![
            agent_response(
                json!({
                    "type": "tool_use", "id": "write_frontend", "name": "write",
                    "input": {"path":"index.html", "content":"frontend"}
                }),
                "tool_use",
            ),
            agent_response(
                json!({"type":"text", "text":"frontend finished"}),
                "end_turn",
            ),
        ]);
        let workspace = ToolWorkspace::local(root).unwrap();
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let config = sync_test_config(root, transport);
        let manager = BackgroundSubagentManager::new();
        let (interaction, mut requests) = InteractionClient::channel();
        let permission = || {
            ChildPermission::inherit(&SessionPermissions::new(
                crate::legacy_permission_preset(PermissionMode::Ask),
                PermissionRules::empty(),
                false,
            ))
        };
        let cancellation = CancellationToken::new();
        let mut grants = HashSet::new();
        let started = run_task_tool(
            "start",
            &json!({"agent":"worker","task":"Build the frontend","cwd":frontend,"isolation":"direct"}),
            root, &workspace, &executor, permission(), Some(&interaction),
            &mut grants, &config, Some(&manager), None, &cancellation,
        ).await.unwrap();
        let id = started.details.as_ref().unwrap()["taskId"]
            .as_str()
            .unwrap();
        let request = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let crate::interaction::InteractionEvent::Request(request) =
                    requests.recv().await.unwrap()
                {
                    break request;
                }
            }
        })
        .await
        .expect("target directory approval");
        assert!(matches!(
            request.kind(),
            InteractionKind::Permission { tool_name, input, .. }
              if tool_name == "workflow_directory" && input["path"] == json!(frontend)
        ));
        let waiting = run_task_tool(
            "result",
            &json!({"taskId":id,"timeoutMs":10}),
            root,
            &workspace,
            &executor,
            permission(),
            None,
            &mut grants,
            &config,
            Some(&manager),
            None,
            &cancellation,
        )
        .await
        .unwrap();
        let waiting = waiting.details.unwrap();
        assert_eq!(waiting["status"], "running");
        assert_eq!(waiting["steps"][0]["cwd"], json!(frontend));
        assert!(
            waiting["steps"][0]["activity"]
                .as_str()
                .unwrap()
                .contains("approval")
        );
        assert!(!frontend.join("index.html").exists());
        request
            .respond(InteractionResponse::Permission(
                PermissionDecision::AllowOnce,
            ))
            .unwrap();

        let settled = manager
            .wait(id, &cancellation, Some(Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            settled.status,
            BackgroundSubagentStatus::Completed,
            "{settled:?}"
        );
        assert_eq!(
            fs::read_to_string(frontend.join("index.html")).unwrap(),
            "frontend"
        );
        assert!(!root.join("index.html").exists());
    }

    #[tokio::test]
    async fn default_background_subagent_retains_background_approval_channel() {
        use std::process::Command;

        let build = std::env::current_exe().unwrap();
        let target = build.parent().unwrap().parent().unwrap();
        if dunce::canonicalize(target)
            .unwrap()
            .starts_with(dunce::canonicalize(std::env::temp_dir()).unwrap())
        {
            return;
        }
        let fixture = tempfile::tempdir_in(target).unwrap();
        let root = fixture.path().join("repo");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("seed.txt"), "seed\n").unwrap();
        for args in [
            &["init"][..],
            &["add", "seed.txt"][..],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "init",
            ][..],
        ] {
            let status = Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let root = root.canonicalize().unwrap();
        let transport = MockTransport::with_responses(vec![
            agent_response(
                json!({
                    "type": "tool_use",
                    "id": "run_bash",
                    "name": "bash",
                    "input": {
                        "command": "printf 'approved-from-background'",
                        "sandboxPermissions": "require_escalated",
                        "justification": "test background worker approval"
                    }
                }),
                "tool_use",
            ),
            agent_response(json!({"type": "text", "text": "bash finished"}), "end_turn"),
        ]);
        let workspace = ToolWorkspace::local(&root).unwrap();
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let mut config = sync_test_config(&root, transport);
        config.agent_user_dir = fixture.path().join("data/agents");
        let manager = BackgroundSubagentManager::new();
        let (interaction, mut requests) = InteractionClient::channel();
        let permission = || {
            ChildPermission::inherit(&SessionPermissions::new(
                crate::legacy_permission_preset(PermissionMode::Ask),
                PermissionRules::empty(),
                false,
            ))
        };
        let cancellation = CancellationToken::new();
        let mut grants = HashSet::new();
        let started = run_task_tool(
            "start",
            &json!({"agent": "worker", "task": "Write approved.txt"}),
            &root,
            &workspace,
            &executor,
            permission(),
            Some(&interaction),
            &mut grants,
            &config,
            Some(&manager),
            None,
            &cancellation,
        )
        .await
        .unwrap();
        let id = started.details.as_ref().unwrap()["taskId"]
            .as_str()
            .unwrap();
        let request = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let crate::interaction::InteractionEvent::Request(request) =
                    requests.recv().await.unwrap()
                {
                    break request;
                }
            }
        })
        .await
        .expect("background subagent approval request");
        assert!(
            request.is_background(),
            "background subagent approval must be tagged is_background()"
        );
        request
            .respond(InteractionResponse::Permission(
                PermissionDecision::AllowOnce,
            ))
            .unwrap();
        let settled = manager
            .wait(id, &cancellation, Some(Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.status, BackgroundSubagentStatus::Completed);
        assert_eq!(settled.steps[0].output.as_deref(), Some("bash finished"));
    }

    #[tokio::test]
    async fn builtin_explorer_follows_cwd_in_a_non_git_directory_without_explicit_isolation() {
        let root_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path();
        let target = target_dir.path().canonicalize().unwrap();
        fs::write(target.join("notes.txt"), "explorer target content").unwrap();
        let transport = MockTransport::with_responses(vec![
            agent_response(
                json!({
                    "type": "tool_use", "id": "read_notes", "name": "read",
                    "input": {"path": "notes.txt"}
                }),
                "tool_use",
            ),
            agent_response(
                json!({"type": "text", "text": "found explorer target content"}),
                "end_turn",
            ),
        ]);
        let workspace = ToolWorkspace::local(root).unwrap();
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let config = sync_test_config(root, transport);
        let cancellation = CancellationToken::new();
        let result = super::run_subagents(
            &json!({"agent": "explorer", "task": "Read notes.txt", "cwd": target, "background": false}),
            root,
            &workspace,
            &executor,
            super::ChildPermission {
                axes: crate::permissions::PermissionPreset::FullAccess.axes(),
                rules: PermissionRules::empty(),
                approval_lifetime: CancellationToken::new(),
                web_search: SearchSession::default(),
            action_review: ActionReview::default(),
                multi_user_privacy: false,
                read_only_subagents_only: false,
                workflow: None,
                on_task_started: None,
            },
            None,
            &mut HashSet::new(),
            &config,
            None,
            None,
            &cancellation,
            &mut SubagentToolMetadata::default(),
        )
        .await
        .expect("explorer in non-git cwd");
        assert!(!result.1, "{}", result.0);
        assert!(
            result.0.contains("found explorer target content"),
            "{}",
            result.0
        );
    }

    #[tokio::test]
    async fn foreground_subagent_cancelled_by_esc_resumes_conversation_and_worktree() {
        use std::process::Command;
        use std::sync::Mutex;
        use tokio::sync::Notify;

        let build = std::env::current_exe().unwrap();
        let target = build.parent().unwrap().parent().unwrap();
        if dunce::canonicalize(target)
            .unwrap()
            .starts_with(dunce::canonicalize(std::env::temp_dir()).unwrap())
        {
            return;
        }
        let fixture = tempfile::tempdir_in(target).unwrap();
        let repo = fixture.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("seed.txt"), "seed\n").unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet"]);
        git(&["add", "seed.txt"]);
        git(&[
            "-c",
            "user.name=Resume Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "initial seed",
        ]);

        let turn2_started = Arc::new(Notify::new());
        let turn2_notify = Arc::clone(&turn2_started);
        let pass1_transport = MockTransport::with_handler(move |request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let messages = body["messages"].as_array().unwrap();
            if messages.len() == 1 {
                agent_response(
                    json!({
                        "type": "tool_use",
                        "id": "write_work_1",
                        "name": "write",
                        "input": {"path": "work.txt", "content": "from-pass-1\n"}
                    }),
                    "tool_use",
                )
            } else {
                turn2_notify.notify_one();
                MockResponse::stalled(200)
            }
        });

        let workspace = ToolWorkspace::local(&repo).unwrap();
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let mut config = sync_test_config(&repo, pass1_transport);
        config.agent_user_dir = fixture.path().join("data/agents");
        let manager =
            BackgroundSubagentManager::with_persistence(fixture.path().join("tasks.json"));
        let permission = || ChildPermission {
            axes: crate::permissions::PermissionPreset::FullAccess.axes(),
            rules: PermissionRules::empty(),
            approval_lifetime: CancellationToken::new(),
            web_search: SearchSession::default(),
            action_review: ActionReview::default(),
            multi_user_privacy: false,
            read_only_subagents_only: false,
            workflow: None,
            on_task_started: None,
        };

        let cancellation = CancellationToken::new();
        let cancel_trigger = cancellation.clone();
        let cancel_task = tokio::spawn(async move {
            turn2_started.notified().await;
            cancel_trigger.cancel();
        });
        let mut grants = HashSet::new();
        let cancelled = run_task_tool(
            "start",
            &json!({
                "agent": "worker",
                "task": "Write work.txt and finish it",
                "background": false
            }),
            &repo,
            &workspace,
            &executor,
            permission(),
            None,
            &mut grants,
            &config,
            Some(&manager),
            None,
            &cancellation,
        )
        .await
        .expect("cancelled foreground agent settles");
        cancel_task.await.unwrap();

        assert!(cancelled.is_error, "{}", cancelled.content);
        let details = cancelled.details.as_ref().expect("cancelled details");
        let task_id = details["taskId"]
            .as_str()
            .expect("cancelled taskId")
            .to_owned();
        assert_eq!(details["status"], "cancelled");
        assert!(
            cancelled
                .content
                .contains(&format!("resume: \"{task_id}\"")),
            "{}",
            cancelled.content
        );
        assert!(
            !repo.join("work.txt").exists(),
            "parent repo must stay clean"
        );

        let seen_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen_clone = Arc::clone(&seen_requests);
        let pass2_transport = MockTransport::with_handler(move |request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let messages = body["messages"].as_array().unwrap().clone();
            let call_index = {
                let mut seen = seen_clone.lock().unwrap();
                seen.push(Value::Array(messages.clone()));
                seen.len()
            };
            match call_index {
                1 => agent_response(
                    json!({
                        "type": "tool_use",
                        "id": "read_work_resumed",
                        "name": "read",
                        "input": {"path": "work.txt"}
                    }),
                    "tool_use",
                ),
                2 => {
                    let read_result = messages.last().unwrap().to_string();
                    assert!(
                        read_result.contains("from-pass-1"),
                        "reopened worktree should preserve pass-1 file: {read_result}"
                    );
                    agent_response(
                        json!({
                            "type": "tool_use",
                            "id": "commit_resumed",
                            "name": "bash",
                            "input": {
                                "command": "printf 'from-pass-2\\n' > work2.txt && git add work.txt work2.txt && git -c user.name='Resume Test' -c user.email='test@example.invalid' -c commit.gpgsign=false commit -m 'resumed worktree commit'"
                            }
                        }),
                        "tool_use",
                    )
                }
                _ => {
                    let last = messages.last().unwrap().to_string();
                    if let Some(id) = last
                        .split("Process running with session ID ")
                        .nth(1)
                        .and_then(|rest| rest.split(['\\', '\n', '"']).next())
                    {
                        return agent_response(
                            json!({
                                "type": "tool_use",
                                "id": format!("wait_commit_{call_index}"),
                                "name": "write_stdin",
                                "input": {"sessionId": id, "yieldMs": 2000}
                            }),
                            "tool_use",
                        );
                    }
                    assert!(
                        last.contains("resumed worktree commit"),
                        "commit inside reopened worktree should succeed: {last}"
                    );
                    agent_response(
                        json!({"type": "text", "text": "resumed-all-done"}),
                        "end_turn",
                    )
                }
            }
        });
        config.request_options.http_transport = Some(pass2_transport);

        let resumed = run_task_tool(
            "start",
            &json!({"resume": task_id, "background": false}),
            &repo,
            &workspace,
            &executor,
            permission(),
            None,
            &mut grants,
            &config,
            Some(&manager),
            None,
            &CancellationToken::new(),
        )
        .await
        .expect("resumed foreground agent completes");

        assert!(!resumed.is_error, "{}", resumed.content);
        assert_eq!(
            resumed.details.as_ref().unwrap()["taskId"],
            json!(task_id),
            "resume should keep the original taskId"
        );
        assert!(
            resumed.content.contains("resumed-all-done"),
            "{}",
            resumed.content
        );
        assert!(resumed.content.contains("work.txt"), "{}", resumed.content);
        assert!(resumed.content.contains("work2.txt"), "{}", resumed.content);
        assert!(
            !resumed.content.contains("fast-forward"),
            "resetting delivery ref to lastChildTip should avoid non-fast-forward errors: {}",
            resumed.content
        );

        let first_resumed_messages = seen_requests.lock().unwrap()[0].clone();
        let first_resumed_text = first_resumed_messages.to_string();
        assert!(
            first_resumed_messages.as_array().unwrap().len() >= 3,
            "resumed turn must carry prior conversation messages: {first_resumed_text}"
        );
        assert!(
            first_resumed_text.contains("write_work_1"),
            "resumed turn must retain pass-1 tool_use/tool_result history: {first_resumed_text}"
        );
        assert_eq!(
            manager.snapshot(&task_id).unwrap().status,
            BackgroundSubagentStatus::Completed
        );
        assert!(!repo.join("work.txt").exists());
    }

    #[tokio::test]
    async fn chain_subagent_cancelled_midway_skips_completed_step_on_resume() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let step1_started = Arc::new(Notify::new());
        let step1_notify = Arc::clone(&step1_started);
        let pass1_transport = MockTransport::with_handler(move |request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let first_prompt = body["messages"][0]["content"].to_string();
            if first_prompt.contains("Collect facts") {
                agent_response(
                    json!({"type": "text", "text": "step-zero-facts"}),
                    "end_turn",
                )
            } else {
                assert!(
                    first_prompt.contains("step-zero-facts"),
                    "step 1 must receive step 0 output: {first_prompt}"
                );
                step1_notify.notify_one();
                MockResponse::stalled(200)
            }
        });

        let workspace = ToolWorkspace::local(root).unwrap();
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let mut config = sync_test_config(root, pass1_transport);
        let manager = BackgroundSubagentManager::new();
        let permission = || ChildPermission {
            axes: crate::permissions::PermissionPreset::FullAccess.axes(),
            rules: PermissionRules::empty(),
            approval_lifetime: CancellationToken::new(),
            web_search: SearchSession::default(),
            action_review: ActionReview::default(),
            multi_user_privacy: false,
            read_only_subagents_only: false,
            workflow: None,
            on_task_started: None,
        };

        let cancellation = CancellationToken::new();
        let cancel_trigger = cancellation.clone();
        let cancel_task = tokio::spawn(async move {
            step1_started.notified().await;
            cancel_trigger.cancel();
        });
        let mut grants = HashSet::new();
        let cancelled = run_task_tool(
            "start",
            &json!({
                "chain": [
                    {"agent": "explorer", "task": "Collect facts"},
                    {"agent": "explorer", "task": "Summarize: {previous}"}
                ],
                "background": false
            }),
            root,
            &workspace,
            &executor,
            permission(),
            None,
            &mut grants,
            &config,
            Some(&manager),
            None,
            &cancellation,
        )
        .await
        .expect("cancelled chain settles");
        cancel_task.await.unwrap();

        assert!(cancelled.is_error, "{}", cancelled.content);
        let task_id = cancelled.details.as_ref().unwrap()["taskId"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(cancelled.details.as_ref().unwrap()["status"], "cancelled");

        let resumed_calls = Arc::new(AtomicUsize::new(0));
        let calls_counter = Arc::clone(&resumed_calls);
        let pass2_transport = MockTransport::with_handler(move |request| {
            calls_counter.fetch_add(1, Ordering::SeqCst);
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let messages = body["messages"].to_string();
            assert!(
                !messages.contains("Collect facts"),
                "completed step 0 must not be re-executed on resume: {messages}"
            );
            assert!(
                messages.contains("step-zero-facts"),
                "resumed step 1 must preserve step 0 output: {messages}"
            );
            agent_response(
                json!({"type": "text", "text": "step-one-summary"}),
                "end_turn",
            )
        });
        config.request_options.http_transport = Some(pass2_transport);

        let resumed = run_task_tool(
            "start",
            &json!({"resume": task_id, "background": false}),
            root,
            &workspace,
            &executor,
            permission(),
            None,
            &mut grants,
            &config,
            Some(&manager),
            None,
            &CancellationToken::new(),
        )
        .await
        .expect("resumed chain completes");

        assert!(!resumed.is_error, "{}", resumed.content);
        assert_eq!(resumed.details.as_ref().unwrap()["taskId"], json!(task_id));
        assert_eq!(
            resumed_calls.load(Ordering::SeqCst),
            1,
            "only the incomplete step should invoke the provider"
        );
        assert!(
            resumed.content.contains("step-zero-facts"),
            "{}",
            resumed.content
        );
        assert!(
            resumed.content.contains("step-one-summary"),
            "{}",
            resumed.content
        );
        assert_eq!(
            manager.snapshot(&task_id).unwrap().status,
            BackgroundSubagentStatus::Completed
        );
    }

    #[tokio::test]
    async fn interrupted_subagent_restored_after_restart_resumes_with_sanitized_tool_call() {
        use std::sync::Mutex;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let tasks_path = root.join(".vanora/subagents/tasks.json");

        let task_id = {
            let manager = BackgroundSubagentManager::with_persistence(tasks_path.clone());
            let spec = crate::subagent_runtime::BackgroundSubagentStart {
                kind: crate::subagent_runtime::BackgroundSubagentKind::Single,
                tasks: vec![crate::subagent_runtime::BackgroundSubagentTaskSpec {
                    agent: "explorer".to_owned(),
                    prompt: "Inspect notes.txt".to_owned(),
                    cwd: None,
                    isolation: None,
                    owns: Vec::new(),
                    context: crate::SubagentContext::Fresh,
                    schema: None,
                    model: Some("test-model".to_owned()),
                    model_source: Some("parent".to_owned()),
                }],
                parent_session_id: None,
                origin: None,
            };
            let registration = manager.begin_run(spec, true).unwrap();
            let id = registration.run.task_id().to_owned();
            let step = registration.run.step(0);
            step.started();
            step.record_message(&crate::model::Message::User("Inspect notes.txt".to_owned()));
            step.record_message(&crate::model::Message::Assistant {
                text: "Reading notes.txt".to_owned(),
                tool_calls: vec![crate::model::ToolCall {
                    id: "call_crash_1".to_owned(),
                    name: "read".to_owned(),
                    input: json!({"path": "notes.txt"}),
                    arguments_error: None,
                }],
                usage: None,
                stop_reason: Some("toolUse".to_owned()),
                response_id: None,
                replay: None,
            });
            // Drop without settling to simulate a hard process exit mid-tool-call.
            id
        };

        let restored_manager = BackgroundSubagentManager::with_persistence(tasks_path);
        assert_eq!(
            restored_manager.snapshot(&task_id).unwrap().status,
            BackgroundSubagentStatus::Interrupted
        );

        let seen_body = Arc::new(Mutex::new(None::<Value>));
        let seen_clone = Arc::clone(&seen_body);
        let transport = MockTransport::with_handler(move |request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            *seen_clone.lock().unwrap() = Some(body);
            agent_response(
                json!({"type": "text", "text": "recovered-after-restart"}),
                "end_turn",
            )
        });
        let workspace = ToolWorkspace::local(root).unwrap();
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let config = sync_test_config(root, transport);
        let permission = ChildPermission {
            axes: crate::permissions::PermissionPreset::FullAccess.axes(),
            rules: PermissionRules::empty(),
            approval_lifetime: CancellationToken::new(),
            web_search: SearchSession::default(),
            action_review: ActionReview::default(),
            multi_user_privacy: false,
            read_only_subagents_only: false,
            workflow: None,
            on_task_started: None,
        };
        let mut grants = HashSet::new();
        let resumed = run_task_tool(
            "start",
            &json!({"resume": task_id, "background": false}),
            root,
            &workspace,
            &executor,
            permission,
            None,
            &mut grants,
            &config,
            Some(&restored_manager),
            None,
            &CancellationToken::new(),
        )
        .await
        .expect("restored interrupted subagent resumes cleanly");

        assert!(!resumed.is_error, "{}", resumed.content);
        assert!(
            resumed.content.contains("recovered-after-restart"),
            "{}",
            resumed.content
        );
        let body = seen_body
            .lock()
            .unwrap()
            .clone()
            .expect("provider request sent");
        let serialized = body["messages"].to_string();
        assert!(
            serialized.contains("call_crash_1"),
            "prior tool call should be preserved: {serialized}"
        );
        assert!(
            serialized.contains("\"type\":\"tool_result\"")
                && serialized.contains("\"tool_use_id\":\"call_crash_1\""),
            "orphan tool_use must receive a synthetic tool_result: {serialized}"
        );
        assert_eq!(
            restored_manager.snapshot(&task_id).unwrap().status,
            BackgroundSubagentStatus::Completed
        );
    }

    #[tokio::test]
    async fn subagent_owns_injects_owned_paths_and_emits_non_blocking_overlap_warning() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        let seen_systems = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_systems);
        let transport = MockTransport::with_handler(move |request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            if let Some(system) = body.get("system") {
                seen_clone.lock().unwrap().push(system.to_string());
            }
            agent_response(json!({"type": "text", "text": "done-ok"}), "end_turn")
        });
        let workspace = ToolWorkspace::local(root).unwrap();
        let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
        let config = sync_test_config(root, transport);
        let manager = BackgroundSubagentManager::new();
        let permission = ChildPermission {
            axes: crate::permissions::PermissionPreset::FullAccess.axes(),
            rules: PermissionRules::empty(),
            approval_lifetime: CancellationToken::new(),
            web_search: SearchSession::default(),
            action_review: ActionReview::default(),
            multi_user_privacy: false,
            read_only_subagents_only: false,
            workflow: None,
            on_task_started: None,
        };
        let mut grants = HashSet::new();

        // Foreground parallel invocation with overlapping owns succeeds and appends warning,
        // while injecting `<owned_paths>` into the child system prompt.
        let foreground = run_task_tool(
            "start",
            &json!({
                "background": false,
                "tasks": [
                    {"agent": "explorer", "task": "check a", "owns": ["crates/a"]},
                    {"agent": "explorer", "task": "check b", "owns": ["crates/a/src/lib.rs"]}
                ]
            }),
            root,
            &workspace,
            &executor,
            permission.clone(),
            None,
            &mut grants,
            &config,
            Some(&manager),
            None,
            &CancellationToken::new(),
        )
        .await
        .expect("foreground parallel run should not be blocked by overlapping owns");
        assert!(!foreground.is_error, "{}", foreground.content);
        assert!(
            foreground.content.contains("done-ok"),
            "{}",
            foreground.content
        );
        assert!(
            foreground
                .content
                .contains("Warning: overlapping owns paths:"),
            "{}",
            foreground.content
        );
        let systems = seen_systems.lock().unwrap().clone();
        assert!(
            systems
                .iter()
                .any(|system| system.contains("<owned_paths>") && system.contains("crates/a")),
            "child system prompt should include <owned_paths>: {systems:?}"
        );

        // Background invocation overlapping an already-running task emits warning in receipt.
        let active = manager
            .begin_run(
                crate::subagent_runtime::BackgroundSubagentStart {
                    kind: crate::subagent_runtime::BackgroundSubagentKind::Single,
                    tasks: vec![crate::subagent_runtime::BackgroundSubagentTaskSpec {
                        agent: "explorer".to_owned(),
                        prompt: "hold crates/shared".to_owned(),
                        cwd: None,
                        isolation: None,
                        owns: vec!["crates/shared".to_owned()],
                        context: crate::SubagentContext::Fresh,
                        model: None,
                        model_source: None,
                        schema: None,
                    }],
                    parent_session_id: None,
                    origin: None,
                },
                false,
            )
            .expect("active running task");
        let background = run_task_tool(
            "start",
            &json!({
                "background": true,
                "agent": "explorer",
                "task": "check shared",
                "owns": ["crates/shared/src/lib.rs"]
            }),
            root,
            &workspace,
            &executor,
            permission,
            None,
            &mut grants,
            &config,
            Some(&manager),
            None,
            &CancellationToken::new(),
        )
        .await
        .expect("background run should not be blocked by overlapping owns");
        assert!(!background.is_error, "{}", background.content);
        assert!(
            background
                .content
                .contains("Warning: overlapping owns paths:")
                && background.content.contains(active.run.task_id()),
            "{}",
            background.content
        );
        drop(active);
    }
}
