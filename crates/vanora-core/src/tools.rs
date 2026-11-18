//! Fixed built-in tool set used by the headless agent runtime.

use std::{
    collections::{BTreeMap, HashSet},
    io::Write,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, stream, stream::BoxStream};
use globset::{GlobBuilder, GlobMatcher};
use regex::RegexBuilder;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::{Builder as TempFileBuilder, NamedTempFile};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use unicode_normalization::UnicodeNormalization;

use crate::{
    AgentEvent, AgentQueueHandle, AgentScope, BashExecutionResult, CancellationToken,
    ConstrainedSampling, GoalState, InteractionClient, InteractionKind, InteractionResponse,
    PermissionDecision, PermissionMode, PlanDecision, PromptBehavior, StrictSampling,
    SubagentConfig, TodoState,
    mcp::McpClientManager,
    model::{PiInputContent, ToolCall, ToolSpec},
    plugins::{PluginActions, PluginManager},
    permissions::{
        Boundary, PermissionCall, PermissionContext, PermissionPolicy, PermissionRules, PlanState,
        RuleAction, SessionPermissions, classify_tool, decide, is_protected_path,
    },
    subagent_request::{SubagentInvocation, SubagentTask, parse_subagent_invocation},
    subagent_runtime::{
        BackgroundSubagentManager, BackgroundSubagentMessageOutcome, BackgroundSubagentResult,
        BackgroundSubagentSnapshot, BackgroundSubagentStart, BackgroundSubagentStatus,
        execute_subagent_invocation,
    },
    subagent_workspace::IsolatedSubagentWorkspace,
    subagents::{SubagentDefinition, discover_agents},
    tool_command::{
        SandboxPermissions, ToolCommandExecutor, ToolCommandOutputCallback, ToolCommandRequest,
        ToolCommandSessionSnapshot, ToolCommandSessionStart, ToolCommandSessionStatus,
    },
    tool_fs::{ToolWalkAction, ToolWalkStreamEvent, ToolWorkspace},
};

const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_READ_LINES: usize = 2_000;
const MAX_READ_OUTPUT_BYTES: usize = 50 * 1024;
const MAX_READ_IMAGE_SOURCE_BYTES: usize = 32 * 1024 * 1024;
const MAX_BASH_OUTPUT_LINES: usize = 2_000;
const MAX_BASH_OUTPUT_BYTES: usize = 50 * 1024;
const TOOL_OUTPUT_EVENT_MAX_DELTA_BYTES: usize = 8 * 1024;
const TOOL_OUTPUT_EVENT_INTERVAL: Duration = Duration::from_millis(100);
const MAX_SEARCH_OUTPUT_BYTES: usize = 50 * 1024;
const MAX_GREP_LINE_CHARS: usize = 500;
const MAX_GREP_LINE_BYTES: usize = 1024 * 1024;
const MAX_SEARCH_WALK_ENTRIES: usize = 100_000;
const MAX_PROCESS_WAIT: Duration = Duration::from_secs(300);
const BASH_YIELD_DEFAULT: Duration = Duration::from_secs(10);
const BASH_YIELD_MAX_MS: u64 = 30_000;
const BASH_YIELD_POLL: Duration = Duration::from_millis(100);
const MAX_BACKGROUND_SUBAGENT_WAIT: Duration = Duration::from_secs(30);
const PROJECT_SUBAGENT_GRANT_PREFIX: &str = "project-subagent:";

/// Result returned to the model after a built-in tool call.
#[derive(Clone)]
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
    let subagent_task = json!({
        "type":"object",
        "properties":{
            "agent":{"type":"string"},
            "task":{"type":"string"},
            "cwd":{"type":"string"}
        },
        "required":["agent","task"],
        "additionalProperties":false
    });
    vec![
        ToolSpec {
            name: "read".to_owned(),
            description: "Read a text file or image (jpg, png, gif, webp, bmp). Images are sent as attachments. Text output is truncated to 2000 lines or 50KB (whichever is hit first); use offset and limit to continue through large files. Paths must stay inside the workspace.".to_owned(),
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
            description: "Run a shell command with the working directory as its current directory. Commands that finish within the yield window return their output and exit status. A command still running after `yieldMs` returns a process session ID; use the process tool with that sessionId to read more output, write stdin, or terminate it. Set `tty: true` for terminal-oriented programs; the default uses separate pipes. Optionally set a timeout in seconds; the process group is terminated when it expires. Output is limited to the last 2000 lines or 50KB; when a completed command's output is truncated, the complete output is saved in a temporary file and its path is returned.".to_owned(),
            input_schema: json!({"type":"object","properties":{"command":{"type":"string"},"timeout":{"type":"number","description":"Optional timeout in seconds; the process group is terminated when it expires. Defaults to no timeout."},"yieldMs":{"type":"integer","minimum":0,"maximum":30000,"description":"Maximum time to wait before returning a session ID for a still-running command. Defaults to 10000 ms."},"tty":{"type":"boolean","description":"Allocate a PTY for the command. Defaults to false (separate stdout/stderr pipes)."},"sandboxPermissions":{"type":"string","enum":["use_default","require_escalated","with_additional_permissions"],"description":"Use the session sandbox by default. Escalation requires approval and a justification."},"justification":{"type":"string","description":"Why this command must leave the sandbox; required for escalation."}},"required":["command"],"additionalProperties":false}),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema {
                strict: StrictSampling::Prefer,
            }),
            execution_mode: None,
        },
        ToolSpec {
            name: "process".to_owned(),
            description: "Manage a persistent shell process. Start long-running commands and receive a session ID, then read output, write to stdin, or terminate the process in later calls. `start` accepts an optional `timeout` in seconds that terminates the process group when it expires, and `tty: true` to allocate a PTY for terminal-oriented programs; the default uses separate pipes. Stdin writes have a bounded wait and may be partially delivered if the process stops reading. Use bash for short commands.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["start", "read", "write", "terminate"]},
                    "command": {"type": "string", "description": "Shell command to start."},
                    "sessionId": {"type": "string", "description": "ID returned by process start."},
                    "input": {"type": "string", "description": "Exact text to write to stdin; include a newline when the process expects Enter. If the write times out, some input may already have been delivered."},
                    "waitMs": {"type": "integer", "minimum": 0, "maximum": 300000, "description": "Maximum time to wait for initial output (start) or new output (read). Defaults to 1000ms."},
                    "timeout": {"type": "number", "description": "Optional maximum runtime in seconds for `start`; the process group is terminated when it expires."},
                    "tty": {"type": "boolean", "description": "Allocate a PTY for `start`. Defaults to false (separate stdout/stderr pipes)."},
                    "sandboxPermissions": {"type": "string", "enum": ["use_default", "require_escalated", "with_additional_permissions"], "description": "Use the session sandbox by default. Escalation requires approval and a justification."},
                    "justification": {"type": "string", "description": "Why this process must leave the sandbox; required for escalation."}
                },
                "required": ["action"],
                "oneOf": [
                    {"required": ["command"], "properties": {"action": {"const": "start"}}, "not": {"anyOf": [{"required": ["sessionId"]}, {"required": ["input"]}]}},
                    {"required": ["sessionId"], "properties": {"action": {"const": "read"}}, "not": {"anyOf": [{"required": ["command"]}, {"required": ["input"]}, {"required": ["timeout"]}, {"required": ["tty"]}]}},
                    {"required": ["sessionId", "input"], "properties": {"action": {"const": "write"}}, "not": {"anyOf": [{"required": ["command"]}, {"required": ["waitMs"]}, {"required": ["timeout"]}, {"required": ["tty"]}]}},
                    {"required": ["sessionId"], "properties": {"action": {"const": "terminate"}}, "not": {"anyOf": [{"required": ["command"]}, {"required": ["input"]}, {"required": ["waitMs"]}, {"required": ["timeout"]}, {"required": ["tty"]}]}}
                ],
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
                    "paths": {"type": "array", "items": {"type": "string"}, "maxItems": 50, "description": "Files to check; provide either path or paths."},
                    "severity": {"type": "string", "enum": ["errors", "warnings", "all"], "description": "Diagnostics to include; defaults to warnings (errors and warnings)."},
                    "timeoutMs": {"type": "integer", "minimum": 1000, "maximum": 120000, "description": "Timeout per file in milliseconds; defaults to the configured timeout."}
                },
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "edit".to_owned(),
            description: "Edit a file using one or more exact, unique text replacements. Each replacement is matched against the original file; replacements must not overlap. Paths must stay inside the workspace.".to_owned(),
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
            description: "Create or overwrite a text file in the working directory. Automatically creates missing parent directories. Paths must stay inside the workspace.".to_owned(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"],"additionalProperties":false}),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema {
                strict: StrictSampling::Prefer,
            }),
            execution_mode: None,
        },
        ToolSpec {
            name: "ask".to_owned(),
            description: "Ask the user a question and wait for their answer. Optionally provide choices.".to_owned(),
            input_schema: json!({"type":"object","properties":{"question":{"type":"string"},"choices":{"type":"array","items":{"type":"string"}}},"required":["question"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "goal".to_owned(),
            description: "Manage the persistent outcome contract for this session. Set an objective with success criteria, verification surface, and constraints; update progress; inspect it; or complete it with concrete evidence. Pause, resume, or clear only when the user explicitly requests that lifecycle change.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["set", "update", "complete", "get", "pause", "resume", "clear"]},
                    "title": {"type": "string"},
                    "description": {"type": ["string", "null"]},
                    "success_criteria": {"type": ["string", "null"]},
                    "verification": {"type": ["string", "null"]},
                    "constraints": {"type": ["string", "null"]},
                    "progress": {"type": "string"},
                    "evidence": {"type": "string"},
                    "summary": {"type": ["string", "null"]}
                },
                "required": ["action"],
                "oneOf": [
                    {"properties": {"action": {"const": "set"}}, "required": ["title"], "not": {"anyOf": [{"required": ["progress"]}, {"required": ["evidence"]}, {"required": ["summary"]}]}},
                    {"properties": {"action": {"const": "update"}}, "required": ["progress"], "not": {"anyOf": [{"required": ["title"]}, {"required": ["evidence"]}, {"required": ["summary"]}]}},
                    {"properties": {"action": {"const": "complete"}}, "required": ["evidence"], "not": {"anyOf": [{"required": ["title"]}, {"required": ["description"]}, {"required": ["success_criteria"]}, {"required": ["verification"]}, {"required": ["constraints"]}, {"required": ["progress"]}]}},
                    {"properties": {"action": {"const": "get"}}, "not": {"anyOf": [{"required": ["title"]}, {"required": ["description"]}, {"required": ["success_criteria"]}, {"required": ["verification"]}, {"required": ["constraints"]}, {"required": ["progress"]}, {"required": ["evidence"]}, {"required": ["summary"]}] }},
                    {"properties": {"action": {"const": "pause"}}, "not": {"anyOf": [{"required": ["title"]}, {"required": ["description"]}, {"required": ["success_criteria"]}, {"required": ["verification"]}, {"required": ["constraints"]}, {"required": ["progress"]}, {"required": ["evidence"]}, {"required": ["summary"]}] }},
                    {"properties": {"action": {"const": "resume"}}, "not": {"anyOf": [{"required": ["title"]}, {"required": ["description"]}, {"required": ["success_criteria"]}, {"required": ["verification"]}, {"required": ["constraints"]}, {"required": ["progress"]}, {"required": ["evidence"]}, {"required": ["summary"]}] }},
                    {"properties": {"action": {"const": "clear"}}, "not": {"anyOf": [{"required": ["title"]}, {"required": ["description"]}, {"required": ["success_criteria"]}, {"required": ["verification"]}, {"required": ["constraints"]}, {"required": ["progress"]}, {"required": ["evidence"]}, {"required": ["summary"]}] }}
                ],
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "todo".to_owned(),
            description: "Manage the session's persistent TODO checklist. Add items with a title and optional details, list all items, update an item's title/details/status, remove an item, or clear the list. Status values are pending, in_progress, completed, and blocked. Keep this checklist for actionable steps; use goal for the overall objective.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["add", "list", "update", "remove", "clear"]},
                    "id": {"type": "integer", "minimum": 1},
                    "title": {"type": "string"},
                    "details": {"type": ["string", "null"]},
                    "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "blocked"]}
                },
                "required": ["action"],
                "oneOf": [
                    {"properties": {"action": {"const": "add"}}, "required": ["title"], "not": {"anyOf": [{"required": ["id"]}, {"required": ["status"]}]}},
                    {"properties": {"action": {"const": "list"}}, "not": {"anyOf": [{"required": ["id"]}, {"required": ["title"]}, {"required": ["details"]}, {"required": ["status"]}]}},
                    {"properties": {"action": {"const": "update"}}, "required": ["id"], "anyOf": [{"required": ["title"]}, {"required": ["details"]}, {"required": ["status"]}]},
                    {"properties": {"action": {"const": "remove"}}, "required": ["id"], "not": {"anyOf": [{"required": ["title"]}, {"required": ["details"]}, {"required": ["status"]}]}},
                    {"properties": {"action": {"const": "clear"}}, "not": {"anyOf": [{"required": ["id"]}, {"required": ["title"]}, {"required": ["details"]}, {"required": ["status"]}]}}
                ],
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "subagent".to_owned(),
            description: "List configured subagents, inspect persisted workspaces, run one agent on a task, multiple agents in parallel, or a sequential chain, or start and manage a background invocation. Each invocation requires a local Git worktree snapshot: parallel tasks get separate worktrees; chain tasks share one worktree. Custom filesystems, non-Git folders, and unsupported command executors fail closed. Worktree results are retained for review and never merged automatically. This isolates ordinary repository-relative writes only; it is not an OS sandbox, and Bash/process can still use Git history, absolute paths, `git -C`, or external resources to affect the parent checkout or other files. Use start for work that should continue while the conversation proceeds; use status, wait, and result with its taskId. Use message with a running taskId to queue steering input (delivered at the next turn boundary) or follow-up input (delivered when the task would otherwise stop); messages stay inside the task's isolated worktree and permission context and are not persisted. Cancel requests cooperative cancellation; cancelling a wait only stops waiting, not the background task. Use workspaces to find persisted worktrees after cancellation or interruption. Background task metadata is persisted at `<workspace>/.vanora/subagents/tasks.json` and restored on later sessions; tasks still running when the process stops are reported as interrupted and are not resumed. At most 8 background invocations run at once; up to 64 task records are retained, pruning the oldest terminal records. List agents first when their IDs are unknown. Project-defined agents require user confirmation before start. Child agents use their definition's tools and instructions and cannot start further subagents. Background child tools use the configured permission mode and fail closed when an interactive approval would be needed.".to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "action":{"type":"string","enum":["list","workspaces","start","status","wait","cancel","result","message"]},
                    "taskId":{"type":"string","minLength":1},
                    "timeoutMs":{"type":"integer","minimum":0,"maximum":30000},
                    "message":{"type":"string","minLength":1},
                    "mode":{"type":"string","enum":["steer","follow_up"]},
                    "agent":{"type":"string"},
                    "task":{"type":"string"},
                    "cwd":{"type":"string"},
                    "tasks":{"type":"array","minItems":1,"maxItems":8,"items":subagent_task},
                    "chain":{"type":"array","minItems":1,"maxItems":8,"items":subagent_task},
                    "agentScope":{"type":"string","enum":["user","project","both"]}
                },
                "oneOf":[
                    {"properties":{"action":{"const":"list"},"agentScope":{"type":"string","enum":["user","project","both"]}},"required":["action"],"additionalProperties":false},
                    {"properties":{"action":{"const":"workspaces"}},"required":["action"],"additionalProperties":false},
                    {"properties":{"action":{"const":"start"},"agent":{"type":"string"},"task":{"type":"string"},"cwd":{"type":"string"},"tasks":{"type":"array","minItems":1,"maxItems":8,"items":subagent_task},"chain":{"type":"array","minItems":1,"maxItems":8,"items":subagent_task},"agentScope":{"type":"string","enum":["user","project","both"]}},"required":["action"],"oneOf":[{"required":["agent","task"],"not":{"anyOf":[{"required":["tasks"]},{"required":["chain"]}]}},{"required":["tasks"],"not":{"anyOf":[{"required":["agent"]},{"required":["task"]},{"required":["cwd"]},{"required":["chain"]}]}},{"required":["chain"],"not":{"anyOf":[{"required":["agent"]},{"required":["task"]},{"required":["cwd"]},{"required":["tasks"]}]}}],"additionalProperties":false},
                    {"properties":{"action":{"const":"status"},"taskId":{"type":"string","minLength":1}},"required":["action","taskId"],"additionalProperties":false},
                    {"properties":{"action":{"const":"wait"},"taskId":{"type":"string","minLength":1},"timeoutMs":{"type":"integer","minimum":0,"maximum":30000}},"required":["action","taskId"],"additionalProperties":false},
                    {"properties":{"action":{"const":"cancel"},"taskId":{"type":"string","minLength":1}},"required":["action","taskId"],"additionalProperties":false},
                    {"properties":{"action":{"const":"result"},"taskId":{"type":"string","minLength":1}},"required":["action","taskId"],"additionalProperties":false},
                    {"properties":{"action":{"const":"message"},"taskId":{"type":"string","minLength":1},"message":{"type":"string","minLength":1},"mode":{"type":"string","enum":["steer","follow_up"]}},"required":["action","taskId","message"],"additionalProperties":false},
                    {"properties":{"agent":{"type":"string"},"task":{"type":"string"},"cwd":{"type":"string"},"agentScope":{"type":"string","enum":["user","project","both"]}},"required":["agent","task"],"not":{"required":["action"]},"additionalProperties":false},
                    {"properties":{"tasks":{"type":"array","minItems":1,"maxItems":8,"items":subagent_task},"agentScope":{"type":"string","enum":["user","project","both"]}},"required":["tasks"],"not":{"required":["action"]},"additionalProperties":false},
                    {"properties":{"chain":{"type":"array","minItems":1,"maxItems":8,"items":subagent_task},"agentScope":{"type":"string","enum":["user","project","both"]}},"required":["chain"],"not":{"required":["action"]},"additionalProperties":false}
                ],
                "additionalProperties":false
            }),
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
            name: "codemode".to_owned(),
            description: crate::codemode::create_description(&[], None, None),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "code":{"type":"string","minLength":1},
                    "yield_time_ms":{"type":"integer","minimum":0,"maximum":120000,"description":"Return a running cell after this many milliseconds instead of waiting for the script to finish. Omit to wait for completion."}
                },
                "required":["code"],
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "codemode_wait".to_owned(),
            description: "Wait for a background CodeMode cell started by codemode with `yield_time_ms`. Returns the final script result, or a running result with the output produced so far when the yield window expires. Use the `cell_id` from the running result.".to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "cell_id":{"type":"string","minLength":1},
                    "yield_time_ms":{"type":"integer","minimum":0,"maximum":120000,"description":"Maximum time to wait before returning the running output. Defaults to 10000 ms."}
                },
                "required":["cell_id"],
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "codemode_terminate".to_owned(),
            description: "Cancel a background CodeMode cell and return its partial output. Cancels the script and aborts its worker. Unknown or expired cell ids report an error.".to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "cell_id":{"type":"string","minLength":1}
                },
                "required":["cell_id"],
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "tool_search".to_owned(),
            description: "Search deferred tool metadata with BM25 and expose matching tools for your next model call. Use this for MCP tools that were not included in the initial tool list. Newly loaded tools are not callable until the next model request.".to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "query":{"type":"string","description":"Search query for deferred tools."},
                    "limit":{"type":"integer","minimum":1,"description":"Maximum number of tools to load. Defaults to 8."}
                },
                "required":["query"],
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::ToolExecutionMode::Sequential),
        },
    ]
}

pub(crate) fn definitions_for(allowed_tools: Option<&HashSet<String>>) -> Result<Vec<ToolSpec>> {
    let definitions = definitions();
    let Some(allowed_tools) = allowed_tools else {
        return Ok(definitions);
    };

    for name in allowed_tools {
        if name == "subagent" {
            bail!("child agents cannot invoke the subagent tool recursively");
        }
        if !definitions.iter().any(|tool| tool.name == name.as_str()) {
            bail!("subagent definition names an unsupported tool {name:?}");
        }
    }

    Ok(definitions
        .into_iter()
        .filter(|tool| allowed_tools.contains(&tool.name))
        .collect())
}

/// Merge plugin tools into the built-in catalog.
///
/// Plugin tools are model-visible only in the top-level session; callers that
/// run codemode or a subagent pass `None` (ADR-024).
pub(crate) fn definitions_for_with_plugins(
    allowed_tools: Option<&HashSet<String>>,
    plugins: Option<&PluginManager>,
) -> Result<Vec<ToolSpec>> {
    let Some(plugins) = plugins else {
        return definitions_for(allowed_tools);
    };

    let mut definitions = definitions();
    for tool in plugins.tools() {
        if definitions
            .iter()
            .any(|existing| existing.name == tool.name)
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
        if name == "subagent" {
            bail!("child agents cannot invoke the subagent tool recursively");
        }
        if !definitions.iter().any(|tool| tool.name == *name) {
            bail!("subagent definition names an unsupported tool {name:?}");
        }
    }
    Ok(definitions
        .into_iter()
        .filter(|tool| allowed_tools.contains(&tool.name))
        .collect())
}

#[allow(clippy::too_many_arguments)]
pub(crate) struct ToolExecuteContext<'a, PG, PT, PP, EE, PC> {
    pub call: &'a ToolCall,
    pub root: &'a Path,
    pub workspace: &'a ToolWorkspace,
    pub command_executor: &'a Arc<dyn ToolCommandExecutor>,
    pub permissions: &'a mut SessionPermissions,
    pub interaction: Option<&'a InteractionClient>,
    pub session_allowed_tools: &'a mut HashSet<String>,
    pub mcp: &'a mut McpClientManager,
    pub goal: &'a mut GoalState,
    pub todos: &'a mut TodoState,
    pub persist_goal: &'a mut PG,
    pub persist_todos: &'a mut PT,
    pub persist_plan: &'a mut PP,
    pub emit_event: &'a mut EE,
    pub codemode_store: &'a mut crate::codemode::CodeModeStore,
    pub persist_codemode_store: &'a mut PC,
    pub subagent_config: &'a SubagentConfig,
    pub background_subagents: Option<&'a BackgroundSubagentManager>,
    pub cancellation: &'a CancellationToken,
    pub allowed_tools: Option<&'a HashSet<String>>,
    pub model_image_resize: Option<&'a crate::ModelImageResizeOptions>,
    pub execution_started_at: &'a mut Option<Instant>,
    pub plugins: Option<&'a PluginManager>,
    pub session_id: &'a str,
    pub plugin_actions: Option<Arc<PluginActions>>,
}

pub(crate) async fn execute<PG, PT, PP, EE, PC>(
    context: ToolExecuteContext<'_, PG, PT, PP, EE, PC>,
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
        permissions,
        interaction,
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
        background_subagents,
        cancellation,
        allowed_tools,
        model_image_resize,
        execution_started_at,
        plugins,
        session_id,
        plugin_actions,
    } = context;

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

    let is_known_tool = definitions()
        .iter()
        .any(|tool| tool.name.as_str() == call.name)
        || mcp
            .definitions()
            .iter()
            .any(|tool| tool.name.as_str() == call.name)
        || plugins
            .is_some_and(|plugins| plugins.tools().any(|tool| tool.name.as_str() == call.name));
    if !is_known_tool {
        return error_result(format!("tool error: unknown tool: {}", call.name));
    }

    let mut call = call.clone();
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
                }
            }
            Err(error) => {
                return error_result(format!("tool call blocked: {error:#}"));
            }
        }
    }

    let authorized = match authorize(
        &call,
        permissions,
        interaction,
        session_allowed_tools,
        cancellation,
    )
    .await
    {
        Ok(authorized) => authorized,
        Err(error) => return error_result(format!("tool permission error: {error:#}")),
    };
    *execution_started_at = Some(Instant::now());
    let call = authorized.call();

    if let Some(plugins) = plugins
        && plugins.tools().any(|tool| tool.name.as_str() == call.name)
    {
        return match plugins
            .execute_tool_with_actions(
                &call.name,
                call.input.clone(),
                root,
                session_id,
                plugin_actions.clone(),
            )
            .await
        {
            Ok(result) => result,
            Err(error) => error_result(format!("tool error: {error:#}")),
        };
    }

    if let Some(result) = dispatch_stateless(
        call,
        root,
        workspace,
        command_executor,
        interaction,
        mcp,
        cancellation,
        model_image_resize,
        emit_event,
    )
    .await
    {
        return result;
    }

    let result = match call.name.as_str() {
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
                    permissions.plan.deactivate(&mut permissions.policy);
                    if let Err(error) = persist_plan(&permissions.plan) {
                        return error_result(format!(
                            "tool error: could not persist plan state: {error:#}"
                        ));
                    }
                    return finalize_tool_result(ToolResult::text(
                        "Plan approved. Plan mode is off; continue with the work.".to_owned(),
                        false,
                    ));
                }
                PlanDecision::AcceptEdits => {
                    permissions.plan.deactivate(&mut permissions.policy);
                    permissions.policy.edit = crate::permissions::EditMode::AcceptWorkspace;
                    if let Err(error) = persist_plan(&permissions.plan) {
                        return error_result(format!(
                            "tool error: could not persist plan state: {error:#}"
                        ));
                    }
                    return finalize_tool_result(ToolResult::text(
                        "Plan approved with automatic workspace edits. Plan mode is off; continue with the work.".to_owned(),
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
        "goal" => goal.execute(&call.input),
        "todo" => todos.execute(&call.input),
        "codemode_wait" => {
            return Box::pin(crate::codemode::execute_wait(
                &call.input,
                permission_mode_for_policy(permissions.policy),
                interaction,
                session_allowed_tools,
                goal,
                todos,
                persist_goal,
                persist_todos,
                emit_event,
                codemode_store,
                persist_codemode_store,
            ))
            .await;
        }
        "codemode_terminate" => {
            return Box::pin(crate::codemode::execute_terminate(
                &call.input,
                permission_mode_for_policy(permissions.policy),
                interaction,
                session_allowed_tools,
                goal,
                todos,
                persist_goal,
                persist_todos,
                emit_event,
                codemode_store,
                persist_codemode_store,
            ))
            .await;
        }
        "codemode" => {
            let result = Box::pin(crate::codemode::execute(
                &call.id,
                &call.input,
                root,
                workspace,
                command_executor,
                permissions,
                interaction,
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
                background_subagents,
                cancellation,
                allowed_tools,
                model_image_resize,
            ))
            .await;
            return result;
        }
        "subagent" => {
            return match Box::pin(run_subagents(
                &call.input,
                root,
                workspace,
                command_executor,
                permission_mode_for_policy(permissions.policy),
                interaction,
                session_allowed_tools,
                subagent_config,
                background_subagents,
                cancellation,
            ))
            .await
            {
                Ok((content, is_error)) => {
                    finalize_tool_result(ToolResult::text(content, is_error))
                }
                Err(error) => error_result(format!("tool error: {error:#}")),
            };
        }
        name => Err(anyhow::anyhow!("unknown tool: {name}")),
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
                | "process"
                | "ask"
                | "lsp"
                | "lsp_diagnostics"
        )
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
    mcp: &McpClientManager,
    cancellation: &CancellationToken,
    model_image_resize: Option<&crate::ModelImageResizeOptions>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> ToolResult {
    let call = authorized.call();
    if let Some(message) = call.arguments_error_message() {
        return error_result(message);
    }

    match dispatch_stateless(
        call,
        root,
        workspace,
        command_executor,
        interaction,
        mcp,
        cancellation,
        model_image_resize,
        emit_event,
    )
    .await
    {
        Some(result) => result,
        None => error_result(format!(
            "tool error: unsupported parallel tool: {}",
            call.name
        )),
    }
}

/// Run one CodeMode `subagent` call on a dedicated thread so its foreground
/// agent future, which is intentionally not `Send`, can run alongside other
/// nested calls.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_subagent_nested(
    call: ToolCall,
    root: PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    permission_mode: PermissionMode,
    interaction: Option<InteractionClient>,
    session_allowed_tools: HashSet<String>,
    config: SubagentConfig,
    background_subagents: Option<BackgroundSubagentManager>,
    cancellation: CancellationToken,
) -> (ToolResult, HashSet<String>) {
    let call_cancellation = CancellationToken::new();
    let call_cancellation_for_thread = call_cancellation.clone();
    let guard = CancelOnDrop(call_cancellation.clone());
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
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
            let result = run_subagents(
                &call.input,
                &root,
                &workspace,
                &command_executor,
                permission_mode,
                interaction.as_ref(),
                &mut allowed,
                &config,
                background_subagents.as_ref(),
                &call_cancellation_for_thread,
            )
            .await;
            (result, allowed)
        });
        let _ = sender.send(result);
    });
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
        Ok((content, is_error)) => finalize_tool_result(ToolResult::text(content, is_error)),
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

/// Execute the tools that do not borrow mutable agent-session state.
///
/// Both the direct and parallel dispatch paths call this function, so
/// permission-adjacent behavior, cancellation, output limits, and error
/// formatting cannot diverge between them. Returns `None` for tools that need
/// the direct path's mutable session state.
#[allow(clippy::too_many_arguments)]
async fn dispatch_stateless(
    call: &ToolCall,
    root: &Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    interaction: Option<&InteractionClient>,
    mcp: &McpClientManager,
    cancellation: &CancellationToken,
    model_image_resize: Option<&crate::ModelImageResizeOptions>,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Option<ToolResult> {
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
        "write" => write_file(&call.input, workspace, cancellation).await,
        "edit" => {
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
        "process" => {
            return Some(
                match run_process(
                    &call.input,
                    root,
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
        "lsp" => {
            return Some(
                match crate::lsp::execute_navigation(&call.input, workspace, cancellation).await {
                    Ok(content) => finalize_tool_result(ToolResult::text(content, false)),
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        "lsp_diagnostics" => {
            return Some(
                match crate::lsp::execute_diagnostics(&call.input, workspace, cancellation).await {
                    Ok(content) => finalize_tool_result(ToolResult::text(content, false)),
                    Err(error) => error_result(format!("tool error: {error:#}")),
                },
            );
        }
        "ask" => ask_user(&call.input, interaction).await,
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
/// Only [`authorize`] constructs this token, so both dispatch entry points
/// require it before any tool can run.
pub(crate) struct AuthorizedCall {
    call: ToolCall,
}

impl AuthorizedCall {
    pub(crate) fn call(&self) -> &ToolCall {
        &self.call
    }
}

pub(crate) async fn authorize(
    call: &ToolCall,
    permissions: &mut SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
) -> Result<AuthorizedCall> {
    if call.name == "exit_plan_mode" {
        let permission_call = PermissionCall::new(&call.name, &call.input);
        if let Some(rule) = permissions.rules.deny_match(&permission_call) {
            bail!("denied by permission rule {rule}");
        }
        if !permissions.plan.is_active() {
            bail!("exit_plan_mode is only available while plan mode is active");
        }
        return Ok(AuthorizedCall { call: call.clone() });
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
            let key = session_permission_key(call);
            return request_permission(
                call,
                interaction,
                &key,
                session_allowed_tools,
                cancellation,
                "an ask rule matches this tool",
            )
            .await;
        }
        return Ok(AuthorizedCall { call: call.clone() });
    }

    let permission_call = PermissionCall::new(&call.name, &call.input);
    let boundary = permission_boundary(call, permissions);
    let decision = decide(
        &permission_call,
        &PermissionContext::new(permissions.policy, boundary, &permissions.rules)
            .with_plan_active(permissions.plan.is_active()),
    );
    let permission_key = session_permission_key(call);

    match decision.action {
        RuleAction::Allow => return Ok(AuthorizedCall { call: call.clone() }),
        RuleAction::Deny => bail!("{}", decision.reason),
        RuleAction::Ask => {}
    }

    // A session grant skips the ordinary approval, but never an explicit ask
    // rule: rules are the user's standing policy for this exact call.
    if permissions.rules.ask_match(&permission_call).is_none()
        && session_allowed_tools.contains(&permission_key)
    {
        return Ok(AuthorizedCall { call: call.clone() });
    }

    request_permission(
        call,
        interaction,
        &permission_key,
        session_allowed_tools,
        cancellation,
        &decision.reason,
    )
    .await
}

async fn request_permission(
    call: &ToolCall,
    interaction: Option<&InteractionClient>,
    permission_key: &str,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    reason: &str,
) -> Result<AuthorizedCall> {
    let interaction = interaction.ok_or_else(|| {
        anyhow::anyhow!(
            "tool {:?} requires permission ({reason}), but no interaction frontend is connected",
            call.name
        )
    })?;
    let permission_request = interaction.request(InteractionKind::Permission {
        tool_name: call.name.clone(),
        input: call.input.clone(),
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
        InteractionResponse::Permission(PermissionDecision::AllowOnce) => {
            Ok(AuthorizedCall { call: call.clone() })
        }
        InteractionResponse::Permission(PermissionDecision::AllowSession) => {
            session_allowed_tools.insert(permission_key.to_owned());
            Ok(AuthorizedCall { call: call.clone() })
        }
        InteractionResponse::Permission(PermissionDecision::Deny) => {
            bail!("user denied permission to run tool {:?}", call.name)
        }
        InteractionResponse::Answer(_) => {
            bail!(
                "permission request for tool {:?} received an answer",
                call.name
            )
        }
        InteractionResponse::Plan(_) => {
            bail!(
                "permission request for tool {:?} received a plan decision",
                call.name
            )
        }
    }
}

/// Report how much confinement the caller can enforce for this call.
///
/// File tools are confined by [`ToolWorkspace`]; shell tools are confined only
/// when a sandbox executor was actually constructed. A path outside the
/// workspace or a policy-protected path never counts as inside.
fn permission_boundary(call: &ToolCall, permissions: &SessionPermissions) -> Boundary {
    if matches!(
        classify_tool(&call.name, &call.input),
        crate::permissions::ToolCapability::ReadOnly | crate::permissions::ToolCapability::State
    ) {
        return Boundary::InsideSandbox;
    }

    if let Some(path) = call.input.get("path").and_then(Value::as_str) {
        let path = Path::new(path);
        if is_protected_path(path) {
            return Boundary::ProtectedPath;
        }
        if path.is_absolute()
            || path
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return Boundary::OutsideSandbox;
        }
        return Boundary::InsideSandbox;
    }

    if matches!(call.name.as_str(), "bash" | "process") {
        if matches!(
            sandbox_permissions(&call.input),
            Some("require_escalated" | "with_additional_permissions")
        ) {
            return Boundary::OutsideSandbox;
        }
        return if permissions.sandbox_active {
            Boundary::InsideSandbox
        } else {
            Boundary::SandboxUnavailable
        };
    }

    Boundary::OutsideSandbox
}

fn sandbox_permissions(input: &Value) -> Option<&str> {
    input.get("sandboxPermissions").and_then(Value::as_str)
}

pub(crate) fn permission_mode_for_policy(policy: PermissionPolicy) -> PermissionMode {
    if policy.sandbox == crate::permissions::SandboxMode::ReadOnly {
        PermissionMode::ReadOnly
    } else if policy.approval == crate::permissions::ApprovalPolicy::Never
        || policy.sandbox == crate::permissions::SandboxMode::DangerFullAccess
    {
        PermissionMode::Allow
    } else {
        PermissionMode::Ask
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
        | "ask"
        | "goal"
        | "todo"
        | "codemode"
        | "codemode_wait"
        | "codemode_terminate"
        | "lsp"
        | "lsp_diagnostics"
        | "list_mcp_resources"
        | "list_mcp_resource_templates"
        | "read_mcp_resource" => false,
        // Treat only output inspection as read-only. Fail closed for missing
        // or future action variants so adding a process operation cannot
        // accidentally bypass the permission guard.
        "process" => !matches!(
            call.input.get("action").and_then(Value::as_str),
            Some("read")
        ),
        "subagent" => !matches!(
            call.input.get("action").and_then(Value::as_str),
            Some("list" | "workspaces" | "status" | "wait" | "result")
        ),
        _ => true,
    }
}

/// Session grants are per action variant for tools whose actions have different
/// side effects. Approving `process terminate` must not authorize `process start`.
fn session_permission_key(call: &ToolCall) -> String {
    match call.name.as_str() {
        "bash" => format!(
            "bash:{}",
            call.input
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
        "write" | "edit" => format!(
            "{}:{}",
            call.name,
            call.input.get("path").and_then(Value::as_str).unwrap_or("")
        ),
        "process" => {
            let action = call
                .input
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("");
            if action == "start" {
                format!(
                    "process:start:{}",
                    call.input
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                )
            } else {
                format!("process:{action}")
            }
        }
        "subagent" => format!(
            "subagent:{}",
            call.input
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("start")
        ),
        _ => call.name.clone(),
    }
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

async fn ask_user(input: &Value, interaction: Option<&InteractionClient>) -> Result<String> {
    let question = string_arg(input, "question")?;
    let choices = match input.get("choices") {
        None => Vec::new(),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .context("ask tool choices must contain only strings")
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => bail!("ask tool field \"choices\" must be an array of strings"),
    };
    let interaction = interaction.ok_or_else(|| {
        anyhow::anyhow!("ask tool requires an interaction frontend, but none is connected")
    })?;
    match interaction
        .request(InteractionKind::Question {
            question: question.to_owned(),
            choices,
        })
        .await
        .context("user question failed; no answer was assumed")?
    {
        InteractionResponse::Answer(answer) => Ok(answer),
        InteractionResponse::Permission(_) => {
            bail!("question request received a permission decision")
        }
        InteractionResponse::Plan(_) => {
            bail!("question request received a plan decision")
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_subagents(
    input: &Value,
    root: &Path,
    workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    config: &SubagentConfig,
    background_subagents: Option<&BackgroundSubagentManager>,
    cancellation: &CancellationToken,
) -> Result<(String, bool)> {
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
            let snapshot = manager.snapshot(background_task_id(input)?)?;
            return Ok((format_background_snapshot(&snapshot, false), false));
        }
        Some("result") => {
            validate_background_control_input(input, "result")?;
            let manager = background_subagents
                .context("background subagent lifecycle is unavailable in this agent")?;
            let snapshot = manager.snapshot(background_task_id(input)?)?;
            let is_error = matches!(
                snapshot.status,
                BackgroundSubagentStatus::Failed
                    | BackgroundSubagentStatus::Cancelled
                    | BackgroundSubagentStatus::Interrupted
            );
            return Ok((format_background_snapshot(&snapshot, true), is_error));
        }
        Some("cancel") => {
            validate_background_control_input(input, "cancel")?;
            let manager = background_subagents
                .context("background subagent lifecycle is unavailable in this agent")?;
            let snapshot = manager.cancel(background_task_id(input)?)?;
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
            let message = input
                .get("message")
                .and_then(Value::as_str)
                .context("subagent message action requires a non-empty message")?;
            let behavior = background_message_behavior(input)?;
            let outcome = manager.message(task_id, message, behavior)?;
            return Ok((
                format_background_message_outcome(task_id, behavior, outcome),
                false,
            ));
        }
        Some("wait") => {
            validate_background_control_input(input, "wait")?;
            let manager = background_subagents
                .context("background subagent lifecycle is unavailable in this agent")?;
            let timeout_ms = input
                .get("timeoutMs")
                .map(|value| {
                    value
                        .as_u64()
                        .filter(|value| *value <= MAX_BACKGROUND_SUBAGENT_WAIT.as_millis() as u64)
                        .context("subagent wait timeoutMs must be an integer from 0 to 30000")
                })
                .transpose()?
                .unwrap_or(MAX_BACKGROUND_SUBAGENT_WAIT.as_millis() as u64);
            let snapshot = manager
                .wait(
                    background_task_id(input)?,
                    cancellation,
                    Some(Duration::from_millis(timeout_ms)),
                )
                .await?;
            let Some(snapshot) = snapshot else {
                let snapshot = manager.snapshot(background_task_id(input)?)?;
                return Ok((
                    format!(
                        "Wait timed out; background subagent task {} is {}.",
                        snapshot.task_id,
                        snapshot.status.as_str()
                    ),
                    false,
                ));
            };
            let is_error = matches!(
                snapshot.status,
                BackgroundSubagentStatus::Failed
                    | BackgroundSubagentStatus::Cancelled
                    | BackgroundSubagentStatus::Interrupted
            );
            return Ok((format_background_snapshot(&snapshot, true), is_error));
        }
        Some("start") | None => {}
        Some(other) => bail!("unknown subagent action {other:?}"),
    }

    let invocation_input = if action == Some("start") {
        let mut invocation = input.clone();
        invocation
            .as_object_mut()
            .context("subagent start input must be a JSON object")?
            .remove("action");
        invocation
    } else {
        input.clone()
    };
    let parsed = parse_subagent_invocation(&invocation_input)?;
    let definitions = discover_agents(
        &config.agent_user_dir,
        &config.agent_project_dir,
        parsed.agent_scope,
    )?
    .into_iter()
    .map(|definition| (definition.id.clone(), definition))
    .collect::<BTreeMap<_, _>>();

    let project_agent_names = if parsed.agent_scope == AgentScope::User {
        HashSet::new()
    } else {
        discover_agents(
            &config.agent_user_dir,
            &config.agent_project_dir,
            AgentScope::Project,
        )?
        .into_iter()
        .map(|definition| definition.id)
        .collect::<HashSet<_>>()
    };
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
            interaction,
            session_allowed_tools,
        )
        .await?;
    }

    let task_count = tasks.len();
    if action == Some("start") {
        let manager = background_subagents
            .context("background subagent lifecycle is unavailable in this agent")?;
        if cancellation.is_cancelled() {
            bail!("background subagent start was cancelled before launch");
        }
        let invocation = parsed.invocation;
        let start = BackgroundSubagentStart::from_invocation(
            &invocation,
            config.request_options.session_id.clone(),
        );
        let config = config.clone();
        let root = root.to_path_buf();
        let workspace = workspace.clone();
        let command_executor = Arc::clone(command_executor);
        let task_id = manager.start(start, move |context| async move {
            let (task_cancellation, inbox) = context.into_parts();
            let (output, is_error) = execute_subagent_work(
                invocation,
                definitions,
                root,
                workspace,
                command_executor,
                config,
                permission_mode,
                None,
                task_cancellation,
                Some(&inbox),
            )
            .await?;
            Ok(BackgroundSubagentResult {
                output: limit_output(output),
                is_error,
            })
        })?;
        return Ok((
            format!(
                "Started background subagent task {task_id} ({task_count} task(s)). Use action `status`, `wait`, `cancel`, or `result` with taskId `{task_id}` to manage it."
            ),
            false,
        ));
    }

    let (output, any_error) = execute_subagent_work(
        parsed.invocation,
        definitions,
        root.to_path_buf(),
        workspace.clone(),
        Arc::clone(command_executor),
        config.clone(),
        permission_mode,
        interaction.cloned(),
        cancellation.clone(),
        None,
    )
    .await?;
    Ok((output, any_error))
}

fn validate_background_control_input(input: &Value, action: &str) -> Result<()> {
    let object = input
        .as_object()
        .context("subagent lifecycle input must be a JSON object")?;
    let allowed_fields: &[&str] = match action {
        "wait" => &["action", "taskId", "timeoutMs"],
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
            "Background subagent task {task_id} is interrupted and cannot receive messages; execution was not resumed after restart."
        ),
        BackgroundSubagentMessageOutcome::NotRunning(status) => format!(
            "Background subagent task {task_id} is {} and cannot receive messages.",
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
    if include_output && let Some(result) = &snapshot.output {
        output.push_str("\n\n");
        output.push_str(result);
    }
    output
}

#[allow(clippy::too_many_arguments)]
async fn execute_subagent_work(
    invocation: SubagentInvocation,
    definitions: BTreeMap<String, SubagentDefinition>,
    root: PathBuf,
    workspace: ToolWorkspace,
    command_executor: Arc<dyn ToolCommandExecutor>,
    config: SubagentConfig,
    permission_mode: PermissionMode,
    interaction: Option<InteractionClient>,
    cancellation: CancellationToken,
    inbox: Option<&AgentQueueHandle>,
) -> Result<(String, bool)> {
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
            let results = execute_subagent_invocation(
                &SubagentInvocation::Parallel(tasks),
                |task| {
                    let definition = definitions.get(&task.agent).cloned();
                    let root = root.clone();
                    let workspace = workspace.clone();
                    let command_executor = Arc::clone(&command_executor);
                    let config = config.clone();
                    let managed_root = managed_root.clone();
                    let interaction = interaction.clone();
                    let cancellation = cancellation.clone();
                    async move {
                        let definition = definition.ok_or_else(|| {
                            anyhow::anyhow!("subagent {:?} was not found", task.agent)
                        })?;
                        let isolated = IsolatedSubagentWorkspace::prepare(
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
                        })?;
                        let result = run_isolated_subagent_task(
                            task,
                            definition,
                            &isolated,
                            &config,
                            permission_mode,
                            interaction.as_ref(),
                            &cancellation,
                            inbox,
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
            let (output, any_error) = format_subagent_results(results);
            Ok((output, any_error))
        }
        invocation @ (SubagentInvocation::Single(_) | SubagentInvocation::Chain(_)) => {
            // Single and chained tasks share one isolated branch. This keeps
            // chain output visible to the next task without exposing the
            // parent's working tree.
            let isolated = IsolatedSubagentWorkspace::prepare(
                &root,
                &workspace,
                &command_executor,
                &managed_root,
            )
            .await
            .context(
                "subagent was not started because an isolated Git worktree could not be created",
            )?;
            let results = execute_subagent_invocation(&invocation, |task| {
                let definition = definitions.get(&task.agent).cloned();
                let isolated = isolated.clone();
                let config = config.clone();
                let interaction = interaction.clone();
                let cancellation = cancellation.clone();
                async move {
                    let definition = definition.ok_or_else(|| {
                        anyhow::anyhow!("subagent {:?} was not found", task.agent)
                    })?;
                    run_isolated_subagent_task(
                        task,
                        definition,
                        &isolated,
                        &config,
                        permission_mode,
                        interaction.as_ref(),
                        &cancellation,
                        inbox,
                    )
                    .await
                }
            })
            .await?;
            let (mut output, mut any_error) = format_subagent_results(results);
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
async fn run_isolated_subagent_task(
    task: SubagentTask,
    definition: SubagentDefinition,
    isolated: &IsolatedSubagentWorkspace,
    config: &SubagentConfig,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    cancellation: &CancellationToken,
    inbox: Option<&AgentQueueHandle>,
) -> Result<String> {
    let (child_root, child_workspace) = isolated.task_workspace(task.cwd.as_deref()).await?;
    run_one_subagent(
        task,
        definition,
        &child_root,
        &child_workspace,
        isolated.command_executor(),
        isolated.worktree_root(),
        config,
        permission_mode,
        interaction,
        cancellation,
        inbox,
    )
    .await
}

fn format_subagent_results(
    results: Vec<crate::subagent_runtime::SubagentExecutionResult<String>>,
) -> (String, bool) {
    let mut any_error = false;
    let mut output = format!("Subagent results ({} task(s)):\n", results.len());
    for (index, result) in results.into_iter().enumerate() {
        output.push_str(&format!("\n{}. {}", index + 1, result.agent));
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

    let definitions = discover_agents(&config.agent_user_dir, &config.agent_project_dir, scope)?;
    let scope_name = match scope {
        AgentScope::User => "user",
        AgentScope::Project => "project",
        AgentScope::Both => "user and project",
    };
    if definitions.is_empty() {
        return Ok((format!("No {scope_name} subagents are configured."), false));
    }

    let project_ids = if scope == AgentScope::Both {
        discover_agents(
            &config.agent_user_dir,
            &config.agent_project_dir,
            AgentScope::Project,
        )?
        .into_iter()
        .map(|definition| definition.id)
        .collect::<HashSet<_>>()
    } else {
        HashSet::new()
    };
    let mut output = format!("Configured {scope_name} subagents:");
    for definition in definitions {
        let source = if scope == AgentScope::Project || project_ids.contains(&definition.id) {
            "project"
        } else {
            "user"
        };
        output.push_str(&format!(
            "\n- `{}` ({source}): {}",
            definition.id, definition.description
        ));
    }
    if scope != AgentScope::User {
        output.push_str("\nProject agents will require your confirmation before they run.");
    }
    Ok((output, false))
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
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
) -> Result<()> {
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
    let response = interaction
        .request(InteractionKind::Permission {
            tool_name: "project subagent".to_owned(),
            input: json!({"agents": ungranted_names, "invocation": invocation}),
        })
        .await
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
        InteractionResponse::Permission(PermissionDecision::Deny) => {
            bail!("user denied execution of project-defined subagents")
        }
        InteractionResponse::Answer(_) => {
            bail!("project subagent confirmation received an answer instead of a permission")
        }
        InteractionResponse::Plan(_) => {
            bail!("project subagent confirmation received a plan decision")
        }
    }
}

fn project_subagent_grant_key(definition: &SubagentDefinition) -> String {
    let mut key = PROJECT_SUBAGENT_GRANT_PREFIX.to_owned();
    append_grant_component(&mut key, &definition.id);
    append_grant_component(&mut key, &definition.name);
    append_grant_component(&mut key, &definition.description);
    key.push_str(&definition.tools.len().to_string());
    key.push(':');
    for tool in &definition.tools {
        append_grant_component(&mut key, tool);
    }
    match &definition.model {
        Some(model) => {
            key.push('1');
            append_grant_component(&mut key, model);
        }
        None => key.push('0'),
    }
    append_grant_component(&mut key, &definition.instructions);
    key
}

fn append_grant_component(key: &mut String, value: &str) {
    key.push_str(&value.len().to_string());
    key.push(':');
    key.push_str(value);
}

#[allow(clippy::too_many_arguments)]
async fn run_one_subagent(
    task: SubagentTask,
    definition: SubagentDefinition,
    child_root: &Path,
    child_workspace: &ToolWorkspace,
    command_executor: &Arc<dyn ToolCommandExecutor>,
    worktree_root: &Path,
    config: &SubagentConfig,
    permission_mode: PermissionMode,
    interaction: Option<&InteractionClient>,
    cancellation: &CancellationToken,
    inbox: Option<&AgentQueueHandle>,
) -> Result<String> {
    if cancellation.is_cancelled() {
        bail!("subagent execution cancelled before start");
    }
    let allowed_tools = if definition.tools.is_empty() {
        definitions()
            .into_iter()
            .filter(|tool| tool.name != "subagent")
            .map(|tool| tool.name.to_owned())
            .collect::<HashSet<_>>()
    } else {
        definition.tools.iter().cloned().collect::<HashSet<_>>()
    };
    // Validate the definition before making a provider request. This also
    // rejects `subagent`, which is deliberately unavailable inside children.
    definitions_for(Some(&allowed_tools))?;
    let provider = config.provider_client(definition.model.as_deref())?;
    let system_prompt = format!(
        "{}\n\nYou are subagent {:?}. {}\nOnly use tools from your definition's allowed tool set. Child agents cannot start subagents. Your writable project copy is the isolated Git worktree at {} (task cwd: {}). Make project changes there. Do not access or modify the original parent checkout, use absolute paths outside this worktree, or merge changes into the parent checkout. The parent receives the branch and diff for review. This is not an OS sandbox: Bash/process can access Git history, the parent checkout via absolute paths or `git -C`, and external resources. Known private paths are filtered from the current working-tree snapshot, but Git history remains reachable; do not treat this as a secrets boundary.",
        config.system_prompt.as_str(),
        definition.name,
        definition.description,
        worktree_root.display(),
        child_root.display(),
    );
    let system_prompt = if definition.instructions.is_empty() {
        system_prompt
    } else {
        format!(
            "{system_prompt}\n\nAdditional instructions:\n{}",
            definition.instructions
        )
    };

    let mut messages = Vec::new();
    let mut child_goal = GoalState::default();
    let mut child_todos = TodoState::default();
    let mut session_allowed_tools = HashSet::new();
    let mut child_mid_convo = crate::agent::MidConvoState::default();
    let mut child_mcp = McpClientManager::empty(child_root.to_path_buf());
    let mut no_persist_message = |_message: &crate::model::Message| Ok(());
    let mut no_persist_goal = |_goal: &GoalState| Ok(());
    let mut no_persist_todos = |_todos: &TodoState| Ok(());
    let mut sink = |_event| Ok(());
    let mut child_permissions = SessionPermissions::new(
        crate::legacy_permission_policy(permission_mode),
        PermissionRules::empty(),
        false,
    );
    let cancelled = crate::agent::run_prompt(
        &provider,
        &mut messages,
        child_root,
        child_workspace,
        command_executor,
        &mut child_permissions,
        config.tool_execution_mode,
        interaction,
        &mut session_allowed_tools,
        &mut child_mcp,
        None,
        "",
        None,
        &mut child_goal,
        &mut child_todos,
        config,
        None,
        &mut child_mid_convo,
        task.task,
        cancellation,
        inbox,
        &system_prompt,
        Some(&allowed_tools),
        &mut no_persist_message,
        &mut no_persist_goal,
        &mut no_persist_todos,
        &config.request_options,
        &mut sink,
    )
    .await?;
    if cancelled || cancellation.is_cancelled() {
        bail!("subagent execution cancelled");
    }

    messages
        .iter()
        .rev()
        .find_map(|message| match message {
            crate::model::Message::Assistant {
                text, tool_calls, ..
            } if tool_calls.is_empty() => Some(text.clone()),
            _ => None,
        })
        .context("subagent completed without a final assistant response")
}

fn error_result(message: String) -> ToolResult {
    finalize_tool_result(ToolResult::text(message, true))
}

struct ReadFileOutput {
    content: String,
    content_blocks: Vec<PiInputContent>,
    details: Option<Value>,
}

impl ReadFileOutput {
    fn text(content: String) -> Self {
        Self {
            content,
            content_blocks: Vec::new(),
            details: None,
        }
    }
}

async fn read_file(
    input: &Value,
    workspace: &ToolWorkspace,
    model_image_resize: Option<&crate::ModelImageResizeOptions>,
    cancellation: &CancellationToken,
) -> Result<ReadFileOutput> {
    let path_arg = string_arg(input, "path")?;
    let path = workspace.resolve_for_read(path_arg).await?;
    let _path_guard = tokio::select! {
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        guard = workspace.lock_path(&path) => guard,
    };
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    let offset = number_arg(input, "offset")?;
    let limit = number_arg(input, "limit")?;
    let start_line_raw = pi_read_start_line(offset);
    let start_line = pi_slice_start_index(start_line_raw);

    let file = workspace
        .file_system
        .open_read(&path)
        .await
        .with_context(|| format!("open {} for reading", path.as_str()))?;
    let file_size_at_open = file.size_at_open;
    let mut remaining = file.size_at_open;
    let mut reader = BufReader::with_capacity(64 * 1024, file.reader);
    let sniffed_bytes =
        read_file_prefix(&mut reader, &mut remaining, path.as_str(), cancellation).await?;
    if let Some(mime_type) = crate::tool_image::detect_supported_image_mime_type(&sniffed_bytes) {
        return read_image_file(
            reader,
            &sniffed_bytes,
            remaining,
            mime_type,
            model_image_resize,
            cancellation,
        )
        .await;
    }

    let (selection, total_file_lines) = if let Some(limit) = limit.filter(|limit| *limit < 0.0) {
        // Pi uses whole-file Array.slice semantics for negative limits. Count once, then reopen
        // and retain only the selected bounded prefix so large files stay streaming and cancellable.
        let mut count_selection = ReadSelection::new(0, u64::MAX);
        let first_digest = read_text_selection(
            &mut reader,
            &mut remaining,
            &sniffed_bytes,
            &mut count_selection,
            path.as_str(),
            cancellation,
            true,
        )
        .await?
        .expect("digest requested for negative-limit read");
        let total_file_lines = count_selection.total_file_lines();
        ensure_read_offset_in_bounds(offset, start_line_raw, total_file_lines)?;

        let end_line = pi_slice_end_index(
            (start_line_raw + limit).min(total_file_lines as f64),
            total_file_lines,
        );
        let reopened = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            file = workspace.file_system.open_read(&path) => file,
        }
        .with_context(|| format!("reopen {} for bounded negative-limit read", path.as_str()))?;
        if reopened.size_at_open != file_size_at_open {
            bail!("File changed while applying a negative read limit; retry the read.");
        }
        let mut reopened_remaining = reopened.size_at_open;
        let mut reopened_reader = BufReader::with_capacity(64 * 1024, reopened.reader);
        let reopened_prefix = read_file_prefix(
            &mut reopened_reader,
            &mut reopened_remaining,
            path.as_str(),
            cancellation,
        )
        .await?;
        if crate::tool_image::detect_supported_image_mime_type(&reopened_prefix).is_some() {
            bail!("File changed while applying a negative read limit; retry the read.");
        }

        let mut selection = ReadSelection::new(start_line, end_line);
        let second_digest = read_text_selection(
            &mut reopened_reader,
            &mut reopened_remaining,
            &reopened_prefix,
            &mut selection,
            path.as_str(),
            cancellation,
            true,
        )
        .await?
        .expect("digest requested for negative-limit read");
        if second_digest != first_digest || selection.total_file_lines() != total_file_lines {
            bail!("File changed while applying a negative read limit; retry the read.");
        }
        (selection, total_file_lines)
    } else {
        let end_line = limit.map_or(u64::MAX, |limit| {
            pi_nonnegative_slice_end_index(start_line_raw + limit)
        });
        let mut selection = ReadSelection::new(start_line, end_line);
        read_text_selection(
            &mut reader,
            &mut remaining,
            &sniffed_bytes,
            &mut selection,
            path.as_str(),
            cancellation,
            false,
        )
        .await?;
        let total_file_lines = selection.total_file_lines();
        ensure_read_offset_in_bounds(offset, start_line_raw, total_file_lines)?;
        (selection, total_file_lines)
    };

    let truncation = selection.truncate();
    let start_line_display = start_line_raw + 1.0;

    if truncation.first_line_exceeds_limit {
        return Ok(ReadFileOutput {
            content: format!(
                "[Line {start_line_display} is {}, exceeds {} limit. Use bash: sed -n '{start_line_display}p' {} | head -c {}]",
                format_size(truncation.first_line_bytes),
                format_size(MAX_READ_OUTPUT_BYTES),
                path_arg,
                MAX_READ_OUTPUT_BYTES,
            ),
            content_blocks: Vec::new(),
            details: truncation_details(
                truncation.total_bytes,
                Some(truncation.total_lines as usize),
                "The full read result was not saved; request additional offset/limit ranges or inspect the long line with a bounded command.",
            ),
        });
    }

    if truncation.truncated {
        let end_line_display = start_line_display + truncation.output_lines as f64 - 1.0;
        let next_offset = end_line_display + 1.0;
        let notice = if truncation.by_lines {
            format!(
                "[Showing lines {start_line_display}-{end_line_display} of {total_file_lines}. Use offset={next_offset} to continue.]"
            )
        } else {
            format!(
                "[Showing lines {start_line_display}-{end_line_display} of {total_file_lines} ({} limit). Use offset={next_offset} to continue.]",
                format_size(MAX_READ_OUTPUT_BYTES)
            )
        };
        return Ok(ReadFileOutput {
            content: format!("{}\n\n{notice}", truncation.content),
            content_blocks: Vec::new(),
            details: truncation_details(
                truncation
                    .total_bytes
                    .saturating_sub(truncation.content.len()),
                Some(
                    truncation
                        .total_lines
                        .saturating_sub(truncation.output_lines as u64)
                        as usize,
                ),
                "The full read result was not saved; request additional offset/limit ranges to read omitted content.",
            ),
        });
    }

    if let Some(limit) = limit {
        let user_limited_lines =
            (start_line_raw + limit).min(total_file_lines as f64) - start_line_raw;
        let user_end_line = start_line_raw + user_limited_lines;
        if user_end_line < total_file_lines as f64 {
            let remaining = total_file_lines as f64 - user_end_line;
            let next_offset = user_end_line + 1.0;
            return Ok(ReadFileOutput::text(format!(
                "{}\n\n[{remaining} more lines in file. Use offset={next_offset} to continue.]",
                truncation.content
            )));
        }
    }

    Ok(ReadFileOutput::text(truncation.content))
}

fn pi_read_start_line(offset: Option<f64>) -> f64 {
    match offset {
        Some(offset) if offset != 0.0 => (offset - 1.0).max(0.0),
        _ => 0.0,
    }
}

fn pi_slice_start_index(start_line: f64) -> u64 {
    start_line.trunc().max(0.0) as u64
}

fn pi_nonnegative_slice_end_index(end_line: f64) -> u64 {
    end_line.trunc().max(0.0) as u64
}

fn pi_slice_end_index(end_line: f64, total_file_lines: u64) -> u64 {
    let end_line = end_line.trunc();
    let total_file_lines = total_file_lines as f64;
    if end_line < 0.0 {
        (total_file_lines + end_line).max(0.0) as u64
    } else {
        end_line.min(total_file_lines).max(0.0) as u64
    }
}

fn ensure_read_offset_in_bounds(
    offset: Option<f64>,
    start_line: f64,
    total_file_lines: u64,
) -> Result<()> {
    if start_line >= total_file_lines as f64 {
        let offset = offset.map_or_else(|| "undefined".to_owned(), |offset| offset.to_string());
        bail!("Offset {offset} is beyond end of file ({total_file_lines} lines total)");
    }
    Ok(())
}

async fn read_file_prefix(
    reader: &mut BufReader<Box<dyn tokio::io::AsyncRead + Send + Unpin>>,
    remaining: &mut Option<u64>,
    path: &str,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>> {
    let mut prefix = vec![0; crate::tool_image::IMAGE_TYPE_SNIFF_BYTES];
    let mut read = 0;
    while read < prefix.len() {
        let capacity = remaining
            .as_ref()
            .map(|remaining| (*remaining).min((prefix.len() - read) as u64) as usize)
            .unwrap_or(prefix.len() - read);
        if capacity == 0 {
            break;
        }
        let bytes_read = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            result = reader.read(&mut prefix[read..read + capacity]) => result,
        }
        .with_context(|| format!("read {path} image header"))?;
        if bytes_read == 0 {
            break;
        }
        read += bytes_read;
        if let Some(remaining) = remaining.as_mut() {
            *remaining = (*remaining).saturating_sub(bytes_read as u64);
        }
    }
    prefix.truncate(read);
    Ok(prefix)
}

async fn read_text_selection(
    reader: &mut BufReader<Box<dyn tokio::io::AsyncRead + Send + Unpin>>,
    remaining: &mut Option<u64>,
    prefix: &[u8],
    selection: &mut ReadSelection,
    path: &str,
    cancellation: &CancellationToken,
    verify_digest: bool,
) -> Result<Option<[u8; 32]>> {
    selection.push_bytes(prefix);
    let mut digest = verify_digest.then(Sha256::new);
    if let Some(digest) = &mut digest {
        digest.update(prefix);
    }
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let capacity = remaining
            .as_ref()
            .map(|remaining| (*remaining).min(buffer.len() as u64) as usize)
            .unwrap_or(buffer.len());
        if capacity == 0 {
            break;
        }
        let bytes_read = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            result = reader.read(&mut buffer[..capacity]) => result,
        }
        .with_context(|| format!("read {path} as UTF-8 text"))?;
        if bytes_read == 0 {
            break;
        }
        if let Some(remaining) = remaining.as_mut() {
            *remaining = (*remaining).saturating_sub(bytes_read as u64);
        }
        if let Some(digest) = &mut digest {
            digest.update(&buffer[..bytes_read]);
        }
        selection.push_bytes(&buffer[..bytes_read]);
    }
    selection.finish_eof();
    Ok(digest.map(|digest| digest.finalize().into()))
}

async fn read_image_file(
    mut reader: BufReader<Box<dyn tokio::io::AsyncRead + Send + Unpin>>,
    sniffed_bytes: &[u8],
    mut remaining: Option<u64>,
    mime_type: &str,
    model_image_resize: Option<&crate::ModelImageResizeOptions>,
    cancellation: &CancellationToken,
) -> Result<ReadFileOutput> {
    let mut bytes = Vec::with_capacity(sniffed_bytes.len().min(MAX_READ_IMAGE_SOURCE_BYTES));
    bytes.extend_from_slice(sniffed_bytes);
    if bytes.len() > MAX_READ_IMAGE_SOURCE_BYTES
        || remaining.is_some_and(|remaining| {
            (bytes.len() as u64).saturating_add(remaining) > MAX_READ_IMAGE_SOURCE_BYTES as u64
        })
    {
        return Ok(omitted_image_output(
            mime_type,
            "[Image omitted: source exceeds the 32 MiB read limit.]",
        ));
    }

    let mut buffer = vec![0; 64 * 1024];
    loop {
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        let remaining_capacity = MAX_READ_IMAGE_SOURCE_BYTES + 1 - bytes.len();
        let read_capacity = remaining
            .map(|remaining| remaining.min(buffer.len() as u64) as usize)
            .unwrap_or(buffer.len())
            .min(remaining_capacity);
        if read_capacity == 0 {
            break;
        }
        let bytes_read = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            result = reader.read(&mut buffer[..read_capacity]) => result,
        }
        .context("read image file")?;
        if bytes_read == 0 {
            break;
        }
        if let Some(remaining) = &mut remaining {
            *remaining -= bytes_read as u64;
        }
        bytes.extend_from_slice(&buffer[..bytes_read]);
        if bytes.len() > MAX_READ_IMAGE_SOURCE_BYTES {
            return Ok(omitted_image_output(
                mime_type,
                "[Image omitted: source exceeds the 32 MiB read limit.]",
            ));
        }
    }

    let mime_type = mime_type.to_owned();
    let worker_mime_type = mime_type.clone();
    let model_image_resize = model_image_resize.cloned();
    let processed = tokio::task::spawn_blocking(move || {
        crate::tool_image::process_image_with_options(
            &bytes,
            &worker_mime_type,
            model_image_resize.as_ref(),
        )
    })
    .await
    .context("image processing task failed")?;
    match processed {
        Ok(image) => {
            let mut text = format!("Read image file [{}]", image.mime_type);
            if !image.hints.is_empty() {
                text.push('\n');
                text.push_str(&image.hints.join("\n"));
            }
            Ok(ReadFileOutput {
                content: text,
                content_blocks: vec![PiInputContent::Image(crate::model::PiImageContent {
                    data: image.data,
                    mime_type: image.mime_type,
                })],
                details: None,
            })
        }
        Err(_) => Ok(omitted_image_output(
            &mime_type,
            "[Image omitted: could not be converted to a supported inline image format.]",
        )),
    }
}

fn omitted_image_output(mime_type: &str, message: &str) -> ReadFileOutput {
    ReadFileOutput::text(format!("Read image file [{mime_type}]\n{message}"))
}

async fn list_directory(
    input: &Value,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
) -> Result<String> {
    let input_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let path = workspace
        .file_system
        .resolve_existing(&workspace.root, input_path)
        .await?;
    if !workspace.file_system.is_directory(&path).await? {
        bail!("Not a directory: {}", path.as_str());
    }
    let effective_limit = number_arg(input, "limit")?
        .unwrap_or(500.0)
        .floor()
        .max(1.0)
        .min(usize::MAX as f64) as usize;
    let (mut names, _) = workspace
        .file_system
        .read_directory_names(&path, usize::MAX, cancellation)
        .await?;
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    names.sort_by_cached_key(|name| name.to_lowercase());
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }

    let mut results = Vec::new();
    let mut entry_limit_reached = false;
    let mut total_bytes = 0usize;
    for name in names {
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        if results.len() >= effective_limit {
            entry_limit_reached = true;
            break;
        }
        // Pi stats only the entries it is about to show and skips entries whose
        // metadata cannot be read.
        let entry_path = workspace.file_system.join_path(&path, &name);
        let is_directory = match workspace.file_system.is_directory(&entry_path).await {
            Ok(is_directory) => is_directory,
            Err(_) => continue,
        };
        let name = if is_directory {
            format!("{name}/")
        } else {
            name
        };
        total_bytes =
            total_bytes.saturating_add(name.len() + if results.is_empty() { 0 } else { 1 });
        results.push(name);
    }
    if results.is_empty() {
        return Ok("(empty directory)".to_owned());
    }

    let mut output = results.join("\n");
    let byte_truncated = total_bytes > MAX_SEARCH_OUTPUT_BYTES;
    truncate_to_complete_lines(&mut output, MAX_SEARCH_OUTPUT_BYTES);
    let mut notices = Vec::new();
    if entry_limit_reached {
        notices.push(format!(
            "{effective_limit} entries limit reached. Use limit={} for more",
            effective_limit.saturating_mul(2)
        ));
    }
    if byte_truncated {
        notices.push(format!(
            "{} limit reached",
            format_size(MAX_SEARCH_OUTPUT_BYTES)
        ));
    }
    append_notices(&mut output, &notices);
    Ok(output)
}

async fn find_files(
    input: &Value,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
) -> Result<String> {
    let pattern = string_arg(input, "pattern")?;
    let input_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let root = workspace
        .file_system
        .resolve_existing(&workspace.root, input_path)
        .await?;
    if !workspace.file_system.is_directory(&root).await? {
        bail!("Not a directory: {input_path}");
    }
    let (matcher, match_basename) = find_glob_matcher(pattern)?;
    let effective_limit = number_arg(input, "limit")?
        .unwrap_or(1000.0)
        .floor()
        .max(1.0)
        .min(usize::MAX as f64) as usize;
    let mut matched_count = 0usize;
    let walk_cancellation = cancellation.clone();
    let walk = workspace
        .file_system
        .walk_entries_until(
            &root,
            MAX_SEARCH_WALK_ENTRIES,
            Box::new(move |entry| {
                if walk_cancellation.is_cancelled() {
                    return ToolWalkAction::Stop;
                }
                let candidate = if match_basename {
                    entry
                        .relative_path
                        .rsplit('/')
                        .next()
                        .unwrap_or(&entry.relative_path)
                } else {
                    &entry.relative_path
                };
                if !matcher.is_match(candidate) {
                    return ToolWalkAction::Skip;
                }
                if matched_count >= effective_limit {
                    return ToolWalkAction::Stop;
                }
                matched_count += 1;
                ToolWalkAction::Include
            }),
        )
        .await?;
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }

    let result_limit_reached = walk.visitor_stopped;
    let scan_truncated = walk.truncated;
    let results = walk
        .entries
        .into_iter()
        .map(|entry| entry.relative_path)
        .collect::<Vec<_>>();
    let total_bytes = results
        .iter()
        .enumerate()
        .fold(0usize, |total, (index, path)| {
            total.saturating_add(path.len() + if index == 0 { 0 } else { 1 })
        });
    if results.is_empty() {
        if scan_truncated {
            return Ok(format!(
                "No files found matching pattern\n\n[search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries; narrow the path or pattern]"
            ));
        }
        return Ok("No files found matching pattern".to_owned());
    }

    let mut output = results.join("\n");
    let byte_truncated = total_bytes > MAX_SEARCH_OUTPUT_BYTES;
    truncate_to_complete_lines(&mut output, MAX_SEARCH_OUTPUT_BYTES);
    let mut notices = Vec::new();
    if result_limit_reached {
        notices.push(format!("{effective_limit} results limit reached"));
    }
    if byte_truncated {
        notices.push(format!(
            "{} limit reached",
            format_size(MAX_SEARCH_OUTPUT_BYTES)
        ));
    }
    if scan_truncated {
        notices.push(format!(
            "search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries; narrow the path or pattern"
        ));
    }
    append_notices(&mut output, &notices);
    Ok(output)
}

async fn grep_files(
    input: &Value,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
) -> Result<(String, Option<Value>)> {
    validate_grep_fields(input)?;
    let raw_pattern = string_arg(input, "pattern")?;
    let literal = input
        .get("literal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ignore_case = input
        .get("ignoreCase")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pattern = if literal {
        regex::escape(raw_pattern)
    } else {
        raw_pattern.to_owned()
    };
    let matcher = RegexBuilder::new(&pattern)
        .case_insensitive(ignore_case)
        .build()
        .context("invalid grep regular expression")?;
    let glob = input
        .get("glob")
        .and_then(Value::as_str)
        .map(compile_grep_glob)
        .transpose()?;
    let context = number_arg(input, "context")?
        .unwrap_or(0.0)
        .floor()
        .clamp(0.0, 10_000.0) as usize;
    let effective_limit = number_arg(input, "limit")?
        .unwrap_or(100.0)
        .floor()
        .max(1.0)
        .min(usize::MAX as f64) as usize;
    let input_path = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let search_path = workspace
        .file_system
        .resolve_existing(&workspace.root, input_path)
        .await?;
    let path_is_directory = workspace.file_system.is_directory(&search_path).await?;
    let mut walk_truncated = false;
    let mut files: BoxStream<'_, Result<GrepWalkEvent>> = if path_is_directory {
        let glob = glob.as_ref();
        let walk = workspace.file_system.walk_entries_stream(
            &search_path,
            MAX_SEARCH_WALK_ENTRIES,
            cancellation,
        );
        Box::pin(walk.map(move |event| {
            event.map(|event| match event {
                ToolWalkStreamEvent::Entry(entry) if !entry.is_directory && !entry.is_symlink => {
                    let matches_glob = glob.is_none_or(|glob| {
                        let candidate = if glob.match_basename {
                            entry
                                .relative_path
                                .rsplit('/')
                                .next()
                                .unwrap_or(&entry.relative_path)
                        } else {
                            &entry.relative_path
                        };
                        glob.matcher.is_match(candidate) != glob.negated
                    });
                    if matches_glob {
                        GrepWalkEvent::File {
                            path: entry.path,
                            display: entry.relative_path,
                        }
                    } else {
                        GrepWalkEvent::Skip
                    }
                }
                ToolWalkStreamEvent::Entry(_) => GrepWalkEvent::Skip,
                ToolWalkStreamEvent::Finished { truncated } => {
                    GrepWalkEvent::Finished { truncated }
                }
            })
        }))
    } else {
        let display = workspace
            .file_system
            .display_path(&workspace.root, &search_path);
        let basename = display
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&display)
            .to_owned();
        let event = if glob
            .as_ref()
            .is_some_and(|glob| glob.matcher.is_match(&basename) == glob.negated)
        {
            GrepWalkEvent::Skip
        } else {
            GrepWalkEvent::File {
                path: search_path,
                display: basename,
            }
        };
        Box::pin(stream::iter(vec![
            Ok(event),
            Ok(GrepWalkEvent::Finished { truncated: false }),
        ]))
    };
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }

    let mut output = SearchOutput::default();
    let mut match_count = 0usize;
    let mut match_limit_reached = false;
    let mut lines_truncated = false;
    let mut overlong_lines_skipped = 0usize;
    let mut stop_search = false;
    let mut last_match_path = String::new();
    let mut last_match_trailing_end = 0u64;

    'files: while let Some(event) = files.next().await {
        let (file_path, display_path) = match event? {
            GrepWalkEvent::File { path, display } => (path, display),
            GrepWalkEvent::Skip => continue,
            GrepWalkEvent::Finished { truncated } => {
                walk_truncated = truncated;
                break;
            }
        };
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        let _path_guard = tokio::select! {
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            guard = workspace.lock_path(&file_path) => guard,
        };
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        let file = workspace
            .file_system
            .open_read(&file_path)
            .await
            .with_context(|| format!("read {display_path}"))?;
        let mut reader = BufReader::new(file.reader);
        let is_binary = reader
            .fill_buf()
            .await
            .with_context(|| format!("read {display_path}"))?
            .iter()
            .take(1024)
            .any(|byte| *byte == 0);
        if is_binary {
            continue;
        }
        let mut line_buffer = Vec::new();
        let mut line_number = 0u64;
        let mut last_output_line = 0u64;
        let mut trailing_end = 0u64;
        let mut before_context = std::collections::VecDeque::<(u64, String)>::new();
        let mut pending_context = Vec::<(u64, String)>::new();
        let mut confirming_context = false;

        loop {
            if cancellation.is_cancelled() {
                bail!("Operation aborted");
            }
            match read_grep_line(&mut reader, &mut line_buffer, cancellation)
                .await
                .with_context(|| format!("read {display_path}"))?
            {
                GrepLineRead::Eof => break,
                GrepLineRead::Line => {}
                GrepLineRead::Skipped => {
                    line_number = line_number.saturating_add(1);
                    overlong_lines_skipped = overlong_lines_skipped.saturating_add(1);
                    continue;
                }
            }
            line_number = line_number.saturating_add(1);
            if line_buffer.last() == Some(&b'\n') {
                line_buffer.pop();
                if line_buffer.last() == Some(&b'\r') {
                    line_buffer.pop();
                }
            }
            let line = String::from_utf8_lossy(&line_buffer).into_owned();
            let is_match = matcher.is_match(&line);
            let context_line = if context > 0 {
                truncate_grep_line(&line).0
            } else {
                String::new()
            };

            if confirming_context {
                output.push_grep_line(
                    &display_path,
                    line_number,
                    &line,
                    false,
                    &mut lines_truncated,
                );
                last_output_line = line_number;
                if line_number >= last_match_trailing_end {
                    stop_search = true;
                    break;
                }
                continue;
            }

            if match_count >= effective_limit && is_match {
                match_limit_reached = true;
                if display_path == last_match_path && line_number <= trailing_end {
                    for (number, text) in pending_context.drain(..) {
                        output.push_grep_line(
                            &display_path,
                            number,
                            &text,
                            false,
                            &mut lines_truncated,
                        );
                        last_output_line = number;
                    }
                    if line_number > last_output_line {
                        output.push_grep_line(
                            &display_path,
                            line_number,
                            &context_line,
                            false,
                            &mut lines_truncated,
                        );
                        last_output_line = line_number;
                    }
                    confirming_context = true;
                    if line_number >= last_match_trailing_end {
                        stop_search = true;
                        break;
                    }
                    continue;
                }
                break 'files;
            }

            if is_match {
                for (number, text) in pending_context.drain(..) {
                    output.push_grep_line(
                        &display_path,
                        number,
                        &text,
                        false,
                        &mut lines_truncated,
                    );
                    last_output_line = number;
                }
                if context > 0 {
                    for (number, text) in &before_context {
                        if *number > last_output_line && *number < line_number {
                            output.push_grep_line(
                                &display_path,
                                *number,
                                text,
                                false,
                                &mut lines_truncated,
                            );
                            last_output_line = *number;
                        }
                    }
                }
                output.push_grep_line(
                    &display_path,
                    line_number,
                    &line,
                    true,
                    &mut lines_truncated,
                );
                last_output_line = line_number;
                match_count += 1;
                trailing_end = line_number.saturating_add(context as u64);
                last_match_path.clone_from(&display_path);
                last_match_trailing_end = trailing_end;
            } else if match_count > 0
                && display_path == last_match_path
                && line_number <= trailing_end
            {
                pending_context.push((line_number, context_line.clone()));
            } else if !pending_context.is_empty() {
                for (number, text) in pending_context.drain(..) {
                    output.push_grep_line(
                        &display_path,
                        number,
                        &text,
                        false,
                        &mut lines_truncated,
                    );
                    last_output_line = number;
                }
            }

            if context > 0 {
                before_context.push_back((line_number, context_line));
                while before_context.len() > context {
                    before_context.pop_front();
                }
            }
            if match_count >= effective_limit
                && display_path == last_match_path
                && line_number > trailing_end
            {
                for (number, text) in pending_context.drain(..) {
                    output.push_grep_line(
                        &display_path,
                        number,
                        &text,
                        false,
                        &mut lines_truncated,
                    );
                    last_output_line = number;
                }
            }
        }
        for (number, text) in pending_context.drain(..) {
            output.push_grep_line(&display_path, number, &text, false, &mut lines_truncated);
            last_output_line = number;
        }
        let _ = last_output_line;
        if stop_search {
            break;
        }
    }

    if match_count == 0 {
        let mut notices = Vec::new();
        if walk_truncated {
            notices.push(format!(
                "search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries; narrow the path or glob"
            ));
        }
        if overlong_lines_skipped > 0 {
            notices.push(overlong_grep_lines_notice(overlong_lines_skipped));
        }
        if notices.is_empty() {
            return Ok(("No matches found".to_owned(), None));
        }
        return Ok((
            format!("No matches found\n\n[{}]", notices.join(". ")),
            None,
        ));
    }
    let (mut text, truncation) = output.finish();
    let byte_truncated = truncation.is_some();
    let mut notices = Vec::new();
    if match_limit_reached {
        notices.push(format!(
            "{effective_limit} matches limit reached. Use limit={} for more, or refine pattern",
            effective_limit.saturating_mul(2)
        ));
    }
    if byte_truncated {
        notices.push(format!(
            "{} limit reached",
            format_size(MAX_SEARCH_OUTPUT_BYTES)
        ));
    }
    if lines_truncated {
        notices.push(format!(
            "Some lines truncated to {MAX_GREP_LINE_CHARS} chars. Use read tool to see full lines"
        ));
    }
    if overlong_lines_skipped > 0 {
        notices.push(overlong_grep_lines_notice(overlong_lines_skipped));
    }
    if walk_truncated {
        notices.push(format!(
            "search stopped after {MAX_SEARCH_WALK_ENTRIES} filesystem entries; narrow the path or glob"
        ));
    }
    append_notices(&mut text, &notices);
    let mut details = json!({});
    if let Some(truncation) = truncation {
        details["truncation"] = truncation;
    }
    if match_limit_reached {
        details["matchLimitReached"] = json!(effective_limit);
    }
    if lines_truncated {
        details["linesTruncated"] = json!(true);
    }
    if overlong_lines_skipped > 0 {
        details["linesSkipped"] = json!(overlong_lines_skipped);
    }
    let details = (!details.as_object().is_some_and(serde_json::Map::is_empty)).then_some(details);
    Ok((text, details))
}

enum GrepLineRead {
    Eof,
    Line,
    Skipped,
}

fn overlong_grep_lines_notice(count: usize) -> String {
    format!("{count} line(s) exceeded the {MAX_GREP_LINE_BYTES}-byte scan limit and were skipped")
}

async fn read_grep_line<R>(
    reader: &mut R,
    line_buffer: &mut Vec<u8>,
    cancellation: &CancellationToken,
) -> Result<GrepLineRead>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    line_buffer.clear();
    let mut skipped = false;
    loop {
        let available = tokio::select! {
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            result = reader.fill_buf() => result.context("read grep line")?,
        };
        if available.is_empty() {
            return Ok(if skipped {
                GrepLineRead::Skipped
            } else if line_buffer.is_empty() {
                GrepLineRead::Eof
            } else {
                GrepLineRead::Line
            });
        }

        let newline = available.iter().position(|byte| *byte == b'\n');
        let chunk_len = newline.map_or(available.len(), |index| index + 1);
        if !skipped && line_buffer.len().saturating_add(chunk_len) > MAX_GREP_LINE_BYTES {
            skipped = true;
            line_buffer.clear();
        }
        if !skipped {
            line_buffer.extend_from_slice(&available[..chunk_len]);
        }
        reader.consume(chunk_len);

        if newline.is_some() {
            return Ok(if skipped {
                GrepLineRead::Skipped
            } else {
                GrepLineRead::Line
            });
        }
    }
}

struct SearchGlob {
    matcher: GlobMatcher,
    match_basename: bool,
    negated: bool,
}

enum GrepWalkEvent {
    File {
        path: crate::tool_fs::ToolPath,
        display: String,
    },
    Skip,
    Finished {
        truncated: bool,
    },
}

fn compile_grep_glob(pattern: &str) -> Result<SearchGlob> {
    let (negated, raw_pattern) = pattern
        .strip_prefix('!')
        .map_or((false, pattern), |pattern| (true, pattern));
    let pattern = normalize_glob_pattern(raw_pattern);
    let match_basename = !pattern.contains('/');
    let matcher = GlobBuilder::new(&pattern)
        .literal_separator(true)
        .build()
        .context("invalid grep glob pattern")?
        .compile_matcher();
    Ok(SearchGlob {
        matcher,
        match_basename,
        negated,
    })
}

fn find_glob_matcher(pattern: &str) -> Result<(GlobMatcher, bool)> {
    let pattern = normalize_glob_pattern(pattern);
    if Path::new(&pattern).is_absolute() {
        bail!("find pattern must be relative to the search directory");
    }
    let match_basename = !pattern.contains('/');
    let ignore_case = pattern.to_lowercase() == pattern;
    let matcher = GlobBuilder::new(&pattern)
        .literal_separator(true)
        .case_insensitive(ignore_case)
        .build()
        .context("invalid find glob pattern")?
        .compile_matcher();
    Ok((matcher, match_basename))
}

fn normalize_glob_pattern(pattern: &str) -> String {
    let pattern = if cfg!(windows) {
        pattern.replace('\\', "/")
    } else {
        pattern.to_owned()
    };
    pattern.trim_start_matches("./").to_owned()
}

#[derive(Default)]
struct SearchOutput {
    lines: Vec<String>,
    total_bytes: usize,
    total_lines: usize,
    first_line_bytes: Option<usize>,
}

impl SearchOutput {
    fn push_grep_line(
        &mut self,
        path: &str,
        line_number: u64,
        text: &str,
        is_match: bool,
        lines_truncated: &mut bool,
    ) {
        let (text, truncated) = truncate_grep_line(text);
        *lines_truncated |= truncated;
        let separator = if is_match { ':' } else { '-' };
        self.push(format!("{path}{separator}{line_number}{separator} {text}"));
    }

    fn push(&mut self, line: String) {
        if self.total_lines == 0 {
            self.first_line_bytes = Some(line.len());
        }
        let separator_bytes = if self.lines.is_empty() { 0 } else { 1 };
        if self.total_bytes.saturating_sub(1) <= MAX_SEARCH_OUTPUT_BYTES {
            self.lines.push(line.clone());
        }
        self.total_bytes = self
            .total_bytes
            .saturating_add(line.len())
            .saturating_add(separator_bytes);
        self.total_lines = self.total_lines.saturating_add(1);
    }

    fn finish(self) -> (String, Option<Value>) {
        let total_bytes = self.total_bytes;
        let total_lines = self.total_lines;
        let first_line_exceeds_limit = self
            .first_line_bytes
            .is_some_and(|bytes| bytes > MAX_SEARCH_OUTPUT_BYTES);
        let mut text = self.lines.join("\n");
        let truncated = total_bytes > MAX_SEARCH_OUTPUT_BYTES;
        truncate_to_complete_lines(&mut text, MAX_SEARCH_OUTPUT_BYTES);
        let details = truncated.then(|| {
            json!({
                "truncated": true,
                "truncatedBy": "bytes",
                "totalLines": total_lines,
                "totalBytes": total_bytes,
                "outputLines": text.lines().count(),
                "outputBytes": text.len(),
                "content": text.clone(),
                "lastLinePartial": false,
                "firstLineExceedsLimit": first_line_exceeds_limit,
                "maxLines": 9_007_199_254_740_991_u64,
                "maxBytes": MAX_SEARCH_OUTPUT_BYTES,
            })
        });
        (text, details)
    }
}

fn truncate_grep_line(line: &str) -> (String, bool) {
    const SUFFIX: &str = "... [truncated]";
    if line
        .strip_suffix(SUFFIX)
        .is_some_and(|head| head.encode_utf16().count() == MAX_GREP_LINE_CHARS)
    {
        return (line.to_owned(), true);
    }
    let mut head = String::new();
    let mut units = 0;
    for ch in line.chars() {
        let char_units = ch.len_utf16();
        if units + char_units > MAX_GREP_LINE_CHARS {
            return (format!("{head}{SUFFIX}"), true);
        }
        units += char_units;
        head.push(ch);
    }
    (head, false)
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

struct ReadTruncation {
    content: String,
    truncated: bool,
    by_lines: bool,
    output_lines: usize,
    total_lines: u64,
    total_bytes: usize,
    first_line_exceeds_limit: bool,
    first_line_bytes: usize,
}

struct ReadSelection {
    start_line: u64,
    end_line: u64,
    file_line: u64,
    selected_line_count: u64,
    selected_bytes: usize,
    last_selected_line_empty: bool,
    first_line_bytes: usize,
    stored_lines: Vec<String>,
    stored_bytes: usize,
    storage_stopped: bool,
    line_raw: Vec<u8>,
    line_raw_bytes: usize,
    line_utf8: LossyUtf8Length,
}

impl ReadSelection {
    fn new(start_line: u64, end_line: u64) -> Self {
        Self {
            start_line,
            end_line,
            file_line: 0,
            selected_line_count: 0,
            selected_bytes: 0,
            last_selected_line_empty: true,
            first_line_bytes: 0,
            stored_lines: Vec::new(),
            stored_bytes: 0,
            storage_stopped: false,
            line_raw: Vec::new(),
            line_raw_bytes: 0,
            line_utf8: LossyUtf8Length::default(),
        }
    }

    fn current_line_is_selected(&self) -> bool {
        self.file_line >= self.start_line && self.file_line < self.end_line
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        let mut start = 0;
        for (index, byte) in bytes.iter().enumerate() {
            if *byte == b'\n' {
                self.push_line_part(&bytes[start..index]);
                self.finish_line();
                start = index + 1;
            }
        }
        self.push_line_part(&bytes[start..]);
    }

    fn push_line_part(&mut self, bytes: &[u8]) {
        if !self.current_line_is_selected() || bytes.is_empty() {
            return;
        }

        self.line_raw_bytes = self.line_raw_bytes.saturating_add(bytes.len());
        self.line_utf8.push(bytes);
        if self.storage_stopped {
            return;
        }
        if self.line_raw_bytes <= MAX_READ_OUTPUT_BYTES {
            self.line_raw.extend_from_slice(bytes);
        } else {
            // Lossy UTF-8 conversion never makes a line shorter in bytes than its input. Once the
            // raw line exceeds the output cap, retain only its measured length.
            self.line_raw.clear();
            self.storage_stopped = true;
        }
    }

    fn finish_line(&mut self) {
        if self.current_line_is_selected() {
            let line_bytes = self.line_utf8.finish();
            let separator_bytes = usize::from(self.selected_line_count > 0);
            self.selected_bytes = self
                .selected_bytes
                .saturating_add(line_bytes)
                .saturating_add(separator_bytes);
            if self.selected_line_count == 0 {
                self.first_line_bytes = line_bytes;
            }
            self.selected_line_count = self.selected_line_count.saturating_add(1);
            self.last_selected_line_empty = line_bytes == 0;

            if !self.storage_stopped {
                if line_bytes <= MAX_READ_OUTPUT_BYTES
                    && self.stored_lines.len() < MAX_READ_LINES + 1
                {
                    let line = String::from_utf8_lossy(&self.line_raw).into_owned();
                    self.stored_bytes = self
                        .stored_bytes
                        .saturating_add(line_bytes)
                        .saturating_add(separator_bytes);
                    self.stored_lines.push(line);
                    if self.stored_bytes > MAX_READ_OUTPUT_BYTES {
                        self.storage_stopped = true;
                    }
                } else {
                    self.storage_stopped = true;
                }
            }
        }

        self.file_line = self.file_line.saturating_add(1);
        self.line_raw.clear();
        self.line_raw_bytes = 0;
        self.line_utf8 = LossyUtf8Length::default();
    }

    fn finish_eof(&mut self) {
        // split('\n') always has a final item, including for an empty file or a trailing newline.
        self.finish_line();
    }

    fn total_file_lines(&self) -> u64 {
        self.file_line
    }

    fn truncate(self) -> ReadTruncation {
        // splitLinesForCounting treats empty text as zero lines and omits only the trailing empty
        // item when counting. The content itself retains its final newline when untruncated.
        let counted_lines = if self.selected_bytes == 0 {
            0
        } else {
            self.selected_line_count - u64::from(self.last_selected_line_empty)
        };
        let truncated =
            counted_lines > MAX_READ_LINES as u64 || self.selected_bytes > MAX_READ_OUTPUT_BYTES;
        if !truncated {
            return ReadTruncation {
                content: self.stored_lines.join("\n"),
                truncated: false,
                by_lines: false,
                output_lines: counted_lines as usize,
                total_lines: counted_lines,
                total_bytes: self.selected_bytes,
                first_line_exceeds_limit: false,
                first_line_bytes: 0,
            };
        }

        if self.first_line_bytes > MAX_READ_OUTPUT_BYTES {
            return ReadTruncation {
                content: String::new(),
                truncated: true,
                by_lines: false,
                output_lines: 0,
                total_lines: counted_lines,
                total_bytes: self.selected_bytes,
                first_line_exceeds_limit: true,
                first_line_bytes: self.first_line_bytes,
            };
        }

        let stored_is_complete = self.stored_lines.len() as u64 == self.selected_line_count;
        let mut lines = self.stored_lines;
        if stored_is_complete && self.selected_bytes > 0 && self.last_selected_line_empty {
            lines.pop();
        }

        let mut output_lines = Vec::new();
        let mut output_bytes = 0usize;
        let mut by_lines = true;
        for (index, line) in lines.iter().enumerate().take(MAX_READ_LINES) {
            let line_bytes = line.len().saturating_add(usize::from(index > 0));
            if output_bytes.saturating_add(line_bytes) > MAX_READ_OUTPUT_BYTES {
                by_lines = false;
                break;
            }
            output_lines.push(line.as_str());
            output_bytes = output_bytes.saturating_add(line_bytes);
        }
        if by_lines && output_lines.len() < MAX_READ_LINES && (lines.len() as u64) < counted_lines {
            // The omitted next line was too large to retain, so the byte cap ended the output.
            by_lines = false;
        }

        ReadTruncation {
            content: output_lines.join("\n"),
            truncated: true,
            by_lines,
            output_lines: output_lines.len(),
            total_lines: counted_lines,
            total_bytes: self.selected_bytes,
            first_line_exceeds_limit: false,
            first_line_bytes: self.first_line_bytes,
        }
    }
}

#[derive(Default)]
struct LossyUtf8Length {
    bytes: usize,
    pending: Vec<u8>,
}

impl LossyUtf8Length {
    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }

        let mut input = Vec::with_capacity(self.pending.len().saturating_add(bytes.len()));
        input.extend_from_slice(&self.pending);
        input.extend_from_slice(bytes);
        self.pending.clear();

        let mut offset = 0;
        while offset < input.len() {
            match std::str::from_utf8(&input[offset..]) {
                Ok(valid) => {
                    self.bytes = self.bytes.saturating_add(valid.len());
                    break;
                }
                Err(error) => {
                    let valid_bytes = error.valid_up_to();
                    self.bytes = self.bytes.saturating_add(valid_bytes);
                    offset += valid_bytes;
                    match error.error_len() {
                        Some(invalid_bytes) => {
                            self.bytes = self.bytes.saturating_add('\u{fffd}'.len_utf8());
                            offset += invalid_bytes;
                        }
                        None => {
                            self.pending.extend_from_slice(&input[offset..]);
                            break;
                        }
                    }
                }
            }
        }
    }

    fn finish(&mut self) -> usize {
        if !self.pending.is_empty() {
            self.bytes = self.bytes.saturating_add('\u{fffd}'.len_utf8());
            self.pending.clear();
        }
        self.bytes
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

struct BashTruncation {
    truncated: bool,
    truncated_by_lines: bool,
    total_lines: usize,
    output_lines: usize,
    total_bytes: u64,
    output_bytes: usize,
    last_line_partial: bool,
    last_line_bytes: usize,
}

impl BashTruncation {
    fn notice(&self, full_output_path: Option<&str>) -> Option<String> {
        if !self.truncated {
            return None;
        }
        let start_line = self.total_lines - self.output_lines + 1;
        let end_line = self.total_lines;
        let full_output = full_output_path
            .map(|path| format!(" Full output: {path}"))
            .unwrap_or_default();
        if self.last_line_partial {
            Some(format!(
                "[Showing last {} of line {end_line} (line is {}).{full_output}]",
                format_size(self.output_bytes),
                format_size(self.last_line_bytes)
            ))
        } else if self.truncated_by_lines {
            Some(format!(
                "[Showing lines {start_line}-{end_line} of {}.{full_output}]",
                self.total_lines
            ))
        } else {
            Some(format!(
                "[Showing lines {start_line}-{end_line} of {} ({} limit).{full_output}]",
                self.total_lines,
                format_size(MAX_BASH_OUTPUT_BYTES)
            ))
        }
    }
}

fn truncate_bash_tail(content: &str) -> (String, BashTruncation) {
    // Pi counts lines without the trailing empty item, but returns the original text if it fits.
    let mut lines = if content.is_empty() {
        Vec::new()
    } else {
        content.split('\n').collect::<Vec<_>>()
    };
    if content.ends_with('\n') {
        lines.pop();
    }
    let total_bytes = content.len();
    let total_lines = lines.len();
    if total_lines <= MAX_BASH_OUTPUT_LINES && total_bytes <= MAX_BASH_OUTPUT_BYTES {
        return (
            content.to_owned(),
            BashTruncation {
                truncated: false,
                truncated_by_lines: false,
                total_lines,
                output_lines: total_lines,
                total_bytes: total_bytes as u64,
                output_bytes: total_bytes,
                last_line_partial: false,
                last_line_bytes: 0,
            },
        );
    }

    let mut output_lines = Vec::new();
    let mut output_bytes = 0usize;
    let mut truncated_by_lines = true;
    let mut last_line_partial = false;
    let mut last_line_bytes = 0usize;
    for index in (0..lines.len()).rev().take(MAX_BASH_OUTPUT_LINES) {
        let line = lines[index];
        let line_bytes = line.len() + usize::from(!output_lines.is_empty());
        if output_bytes + line_bytes > MAX_BASH_OUTPUT_BYTES {
            truncated_by_lines = false;
            if output_lines.is_empty() {
                last_line_bytes = line.len();
                let mut start = line.len().saturating_sub(MAX_BASH_OUTPUT_BYTES);
                while !line.is_char_boundary(start) {
                    start += 1;
                }
                let truncated_line = &line[start..];
                output_lines.push(truncated_line);
                last_line_partial = true;
            }
            break;
        }
        output_lines.push(line);
        output_bytes += line_bytes;
    }
    output_lines.reverse();

    let output = output_lines.join("\n");
    let truncation = BashTruncation {
        truncated: true,
        truncated_by_lines,
        total_lines,
        output_lines: output_lines.len(),
        total_bytes: total_bytes as u64,
        output_bytes: output.len(),
        last_line_partial,
        last_line_bytes,
    };
    (output, truncation)
}

async fn write_file(
    input: &Value,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
) -> Result<String> {
    let path_arg = string_arg(input, "path")?;
    let content = string_arg(input, "content")?;
    let path = workspace
        .file_system
        .resolve_for_write(&workspace.root, path_arg)
        .await?;
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    let write_guard = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        guard = workspace.lock_path(&path) => guard,
    };
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    write_file_with_guard(
        workspace,
        &path,
        content.as_bytes().to_vec(),
        write_guard,
        cancellation,
        true,
    )
    .await?;
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    Ok(format!("Successfully wrote to {path_arg}"))
}

async fn write_file_with_guard(
    workspace: &ToolWorkspace,
    path: &crate::tool_fs::ToolPath,
    contents: Vec<u8>,
    write_guard: tokio::sync::OwnedMutexGuard<()>,
    cancellation: &CancellationToken,
    create_parent_directories: bool,
) -> Result<()> {
    let file_system = Arc::clone(&workspace.file_system);
    let root = workspace.root.clone();
    let path = path.clone();
    let cancellation = cancellation.clone();
    tokio::spawn(async move {
        let _write_guard = write_guard;
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        if create_parent_directories {
            file_system.prepare_write(&root, &path).await?;
        } else {
            // In-place edits must not recreate a vanished parent or follow a
            // symlink swapped in after path resolution.
            file_system.verify_write(&root, &path).await?;
        }
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        file_system
            .write(&path, contents)
            .await
            .with_context(|| format!("write {}", path.as_str()))?;
        if cancellation.is_cancelled() {
            bail!("Operation aborted");
        }
        Ok(())
    })
    .await
    .context("file write worker failed")??;
    Ok(())
}

struct EditFileOutput {
    content: String,
    details: Value,
}

async fn edit_file(
    input: &Value,
    call_id: &str,
    workspace: &ToolWorkspace,
    cancellation: &CancellationToken,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<EditFileOutput> {
    let path_arg = string_arg(input, "path")?;
    let path = workspace
        .file_system
        .resolve_existing(&workspace.root, path_arg)
        .await?;
    let write_guard = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        guard = workspace.lock_path(&path) => guard,
    };
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    let edits = parse_edit_replacements(input)?;
    let raw_content = workspace
        .file_system
        .read_text(&path)
        .await
        .with_context(|| format!("read {} as UTF-8 text", path.as_str()))?;
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    let (bom, edit_content) = raw_content
        .strip_prefix('\u{feff}')
        .map_or(("", raw_content.as_str()), |content| ("\u{feff}", content));
    let normalized = NormalizedFileContent::new(edit_content);
    let content = &normalized.text;
    let normalized_edits = edits
        .iter()
        .map(|(old_text, new_text)| {
            (
                normalize_edit_newlines(old_text),
                normalize_edit_newlines(new_text),
            )
        })
        .collect::<Vec<_>>();

    for (edit_index, (old_text, _)) in normalized_edits.iter().enumerate() {
        if old_text.is_empty() {
            if edits.len() == 1 {
                bail!("oldText must not be empty in {path_arg}.");
            }
            bail!("edits[{edit_index}].oldText must not be empty in {path_arg}.");
        }
    }

    let initial_matches = normalized_edits
        .iter()
        .map(|(old_text, _)| fuzzy_find_text(content, old_text))
        .collect::<Vec<_>>();
    let used_fuzzy_match = initial_matches
        .iter()
        .any(|matched| matched.found && matched.used_fuzzy_match);
    let fuzzy_content = used_fuzzy_match.then(|| normalize_for_fuzzy_match(content));
    let replacement_base = fuzzy_content.as_deref().unwrap_or(content);

    let mut replacements = Vec::with_capacity(normalized_edits.len());
    for (edit_index, (old_text, new_text)) in normalized_edits.iter().enumerate() {
        let matched = fuzzy_find_text(replacement_base, old_text);
        if !matched.found {
            if edits.len() == 1 {
                bail!(
                    "Could not find the exact text in {path_arg}. The old text must match exactly including all whitespace and newlines."
                );
            }
            bail!(
                "Could not find edits[{edit_index}] in {path_arg}. The oldText must match exactly including all whitespace and newlines."
            );
        }

        let occurrences = count_fuzzy_occurrences(replacement_base, old_text);
        if occurrences > 1 {
            if edits.len() == 1 {
                bail!(
                    "Found {occurrences} occurrences of the text in {path_arg}. The text must be unique. Please provide more context to make it unique."
                );
            }
            bail!(
                "Found {occurrences} occurrences of edits[{edit_index}] in {path_arg}. Each oldText must be unique. Please provide more context to make it unique."
            );
        }

        replacements.push(EditReplacement {
            match_index: matched.index,
            match_length: matched.match_length,
            edit_index,
            new_text: new_text.clone(),
        });
    }

    replacements.sort_by_key(|replacement| replacement.match_index);
    for pair in replacements.windows(2) {
        let previous = &pair[0];
        let current = &pair[1];
        if previous.match_index + previous.match_length > current.match_index {
            bail!(
                "edits[{}] and edits[{}] overlap in {path_arg}. Merge them into one edit or target disjoint regions.",
                previous.edit_index,
                current.edit_index
            );
        }
    }

    let base_replacements = if used_fuzzy_match {
        widen_fuzzy_replacements(content, replacement_base, &replacements)?
    } else {
        replacements.clone()
    };
    let new_content = apply_text_replacements(content, &base_replacements);
    if new_content == *content {
        if edits.len() == 1 {
            bail!(
                "No changes made to {path_arg}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
            );
        }
        bail!("No changes made to {path_arg}. The replacements produced identical content.");
    }
    let diff = generate_edit_diff(path_arg, content, &new_content, &base_replacements);
    let details = json!({
        "diff": diff.diff,
        "patch": diff.patch,
        "firstChangedLine": diff.first_changed_line,
        "editDiff": {
            "path": path_arg,
            "replacementCount": edits.len(),
            "addedLines": diff.added_lines,
            "removedLines": diff.removed_lines,
        }
    });
    emit_event(AgentEvent::ToolCallPreview {
        id: call_id.to_owned(),
        details: details.clone(),
    })?;
    let updated_content = format!(
        "{bom}{}",
        apply_edit_replacements_to_original(edit_content, &normalized, &base_replacements)
    );
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    write_file_with_guard(
        workspace,
        &path,
        updated_content.into_bytes(),
        write_guard,
        cancellation,
        false,
    )
    .await?;
    if cancellation.is_cancelled() {
        bail!("Operation aborted");
    }
    Ok(EditFileOutput {
        content: format!(
            "Successfully replaced {} block(s) in {path_arg}.",
            edits.len()
        ),
        details,
    })
}

/// Text used for edit matching, with normalized byte offsets mapped back to the
/// original file so untouched LF and CRLF line endings can be preserved.
struct NormalizedFileContent {
    text: String,
    original_offsets: Vec<usize>,
}

#[derive(Clone)]
struct EditReplacement {
    match_index: usize,
    match_length: usize,
    edit_index: usize,
    new_text: String,
}

struct EditDiff {
    diff: String,
    patch: String,
    added_lines: usize,
    removed_lines: usize,
    first_changed_line: Option<usize>,
}

struct DiffLineSpan {
    text: Range<usize>,
    end: usize,
    terminated: bool,
}

#[derive(Clone, Copy)]
enum EditDiffOpKind {
    Context,
    Added,
    Removed,
}

#[derive(Clone, Copy)]
struct EditDiffOp {
    kind: EditDiffOpKind,
    old_line: usize,
    new_line: usize,
}

struct EditDiffWindow {
    old_lines: Range<usize>,
    new_lines: Range<usize>,
}

const EDIT_DIFF_OUTPUT_CONTEXT_LINES: usize = 4;
const EDIT_DIFF_WINDOW_MARGIN_LINES: usize = 32;
const MAX_EDIT_DIFF_LCS_CELLS: usize = 1_000_000;
const MAX_EDIT_DIFF_MYERS_TRACE_CELLS: usize = 2_000_000;

fn generate_edit_diff(
    path: &str,
    old_content: &str,
    new_content: &str,
    replacements: &[EditReplacement],
) -> EditDiff {
    let old_spans = edit_diff_line_spans(old_content);
    let new_spans = edit_diff_line_spans(new_content);
    let windows = edit_diff_windows(&old_spans, &new_spans, replacements);
    let line_width = old_spans.len().max(new_spans.len()).to_string().len();
    let mut display_lines = Vec::new();
    let mut patch_lines = vec![format!("--- {path}"), format!("+++ {path}")];
    let mut added_lines = 0;
    let mut removed_lines = 0;
    let mut first_changed_line = None;
    let skip_marker = format!(" {:>line_width$} ...", "", line_width = line_width);

    for (window_index, window) in windows.iter().enumerate() {
        let operations =
            edit_diff_operations(old_content, new_content, &old_spans, &new_spans, window);
        if window_index > 0 {
            push_edit_diff_skip_marker(&mut display_lines, &skip_marker);
        }

        let hunks = edit_diff_hunk_ranges(&operations, EDIT_DIFF_OUTPUT_CONTEXT_LINES);
        let mut previous_hunk_end = 0;
        for hunk in hunks {
            if hunk.start > previous_hunk_end {
                push_edit_diff_skip_marker(&mut display_lines, &skip_marker);
            }
            let hunk_operations = &operations[hunk.clone()];
            let first_operation = hunk_operations
                .first()
                .expect("edit diff hunk contains a change");
            let old_count = hunk_operations
                .iter()
                .filter(|operation| !matches!(operation.kind, EditDiffOpKind::Added))
                .count();
            let new_count = hunk_operations
                .iter()
                .filter(|operation| !matches!(operation.kind, EditDiffOpKind::Removed))
                .count();
            let old_start = if old_count == 0 {
                first_operation.old_line
            } else {
                first_operation.old_line + 1
            };
            let new_start = if new_count == 0 {
                first_operation.new_line
            } else {
                first_operation.new_line + 1
            };
            patch_lines.push(format!(
                "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
            ));

            for operation in hunk_operations {
                match operation.kind {
                    EditDiffOpKind::Context => {
                        let old_line = &old_spans[operation.old_line];
                        let line_number = operation.old_line + 1;
                        let body = &old_content[old_line.text.clone()];
                        display_lines.push(format!(
                            " {:>line_width$} {body}",
                            line_number,
                            line_width = line_width
                        ));
                        patch_lines.push(format!(" {body}"));
                        if !old_line.terminated {
                            patch_lines.push("\\ No newline at end of file".to_owned());
                        }
                    }
                    EditDiffOpKind::Removed => {
                        let old_line = &old_spans[operation.old_line];
                        let line_number = operation.old_line + 1;
                        let body = &old_content[old_line.text.clone()];
                        first_changed_line.get_or_insert(operation.new_line + 1);
                        removed_lines += 1;
                        display_lines.push(format!(
                            "-{line_number:>line_width$} {body}",
                            line_width = line_width
                        ));
                        patch_lines.push(format!("-{body}"));
                        if !old_line.terminated {
                            patch_lines.push("\\ No newline at end of file".to_owned());
                        }
                    }
                    EditDiffOpKind::Added => {
                        let new_line = &new_spans[operation.new_line];
                        let line_number = operation.new_line + 1;
                        let body = &new_content[new_line.text.clone()];
                        first_changed_line.get_or_insert(line_number);
                        added_lines += 1;
                        display_lines.push(format!(
                            "+{line_number:>line_width$} {body}",
                            line_width = line_width
                        ));
                        patch_lines.push(format!("+{body}"));
                        if !new_line.terminated {
                            patch_lines.push("\\ No newline at end of file".to_owned());
                        }
                    }
                }
            }
            previous_hunk_end = hunk.end;
        }
        if previous_hunk_end < operations.len() {
            push_edit_diff_skip_marker(&mut display_lines, &skip_marker);
        }
    }

    EditDiff {
        diff: display_lines.join("\n"),
        patch: patch_lines.join("\n"),
        added_lines,
        removed_lines,
        first_changed_line,
    }
}

fn push_edit_diff_skip_marker(lines: &mut Vec<String>, marker: &str) {
    if lines.last().is_none_or(|line| line != marker) {
        lines.push(marker.to_owned());
    }
}

fn edit_diff_hunk_ranges(operations: &[EditDiffOp], context_lines: usize) -> Vec<Range<usize>> {
    let mut changes = operations
        .iter()
        .enumerate()
        .filter(|(_, operation)| !matches!(operation.kind, EditDiffOpKind::Context))
        .map(|(index, _)| index);
    let Some(mut first_change) = changes.next() else {
        return Vec::new();
    };
    let mut last_change = first_change;
    let mut hunks = Vec::new();
    // Merge changes when their context ranges overlap or touch.
    let context_gap_limit = context_lines.saturating_mul(2);

    for change in changes {
        let unchanged_lines = change.saturating_sub(last_change + 1);
        if unchanged_lines <= context_gap_limit {
            last_change = change;
            continue;
        }
        hunks.push(
            first_change.saturating_sub(context_lines)
                ..(last_change + 1 + context_lines).min(operations.len()),
        );
        first_change = change;
        last_change = change;
    }
    hunks.push(
        first_change.saturating_sub(context_lines)
            ..(last_change + 1 + context_lines).min(operations.len()),
    );
    hunks
}

fn edit_diff_line_spans(content: &str) -> Vec<DiffLineSpan> {
    let mut spans = Vec::new();
    let mut start = 0;
    for (index, byte) in content.bytes().enumerate() {
        if byte == b'\n' {
            spans.push(DiffLineSpan {
                text: start..index,
                end: index + 1,
                terminated: true,
            });
            start = index + 1;
        }
    }
    if start < content.len() {
        spans.push(DiffLineSpan {
            text: start..content.len(),
            end: content.len(),
            terminated: false,
        });
    }
    spans
}

fn edit_diff_line_at(spans: &[DiffLineSpan], offset: usize) -> usize {
    spans
        .iter()
        .position(|line| line.end > offset)
        .unwrap_or_else(|| spans.len().saturating_sub(1))
}

fn edit_diff_windows(
    old_spans: &[DiffLineSpan],
    new_spans: &[DiffLineSpan],
    replacements: &[EditReplacement],
) -> Vec<EditDiffWindow> {
    let mut windows: Vec<EditDiffWindow> = Vec::new();
    let mut byte_delta = 0_isize;
    for replacement in replacements {
        let old_start_line = edit_diff_line_at(old_spans, replacement.match_index);
        let old_end_line = edit_diff_line_at(
            old_spans,
            replacement.match_index + replacement.match_length - 1,
        );
        let new_start_offset = replacement.match_index.saturating_add_signed(byte_delta);
        let new_end_offset = new_start_offset + replacement.new_text.len().saturating_sub(1);
        let new_start_line = edit_diff_line_at(new_spans, new_start_offset);
        let new_end_line = edit_diff_line_at(new_spans, new_end_offset);
        let window = EditDiffWindow {
            old_lines: old_start_line.saturating_sub(EDIT_DIFF_WINDOW_MARGIN_LINES)
                ..(old_end_line + 1 + EDIT_DIFF_WINDOW_MARGIN_LINES).min(old_spans.len()),
            new_lines: new_start_line.saturating_sub(EDIT_DIFF_WINDOW_MARGIN_LINES)
                ..(new_end_line + 1 + EDIT_DIFF_WINDOW_MARGIN_LINES).min(new_spans.len()),
        };
        if let Some(previous) = windows.last_mut()
            && window.old_lines.start <= previous.old_lines.end
        {
            previous.old_lines.end = previous.old_lines.end.max(window.old_lines.end);
            previous.new_lines.end = previous.new_lines.end.max(window.new_lines.end);
        } else {
            windows.push(window);
        }
        byte_delta += replacement.new_text.len() as isize - replacement.match_length as isize;
    }

    windows
}

fn edit_diff_operations(
    old_content: &str,
    new_content: &str,
    old_spans: &[DiffLineSpan],
    new_spans: &[DiffLineSpan],
    window: &EditDiffWindow,
) -> Vec<EditDiffOp> {
    let old_lines = &old_spans[window.old_lines.clone()];
    let new_lines = &new_spans[window.new_lines.clone()];
    let old_count = old_lines.len();
    let new_count = new_lines.len();
    let mut operations = Vec::with_capacity(old_count + new_count);
    let cells = old_count.saturating_mul(new_count);

    if cells > MAX_EDIT_DIFF_LCS_CELLS {
        if let Some(operations) =
            edit_diff_myers_operations(old_content, new_content, old_lines, new_lines, window)
        {
            return operations;
        }

        operations.extend((0..old_count).map(|index| EditDiffOp {
            kind: EditDiffOpKind::Removed,
            old_line: window.old_lines.start + index,
            new_line: window.new_lines.start,
        }));
        operations.extend((0..new_count).map(|index| EditDiffOp {
            kind: EditDiffOpKind::Added,
            old_line: window.old_lines.end,
            new_line: window.new_lines.start + index,
        }));
        return operations;
    }

    let width = new_count + 1;
    let mut lcs = vec![0_usize; (old_count + 1) * width];
    for old_index in (0..old_count).rev() {
        for new_index in (0..new_count).rev() {
            let old_line = &old_lines[old_index];
            let new_line = &new_lines[new_index];
            let old_text = &old_content[old_line.text.clone()];
            let new_text = &new_content[new_line.text.clone()];
            lcs[old_index * width + new_index] = if old_text == new_text
                && old_line.terminated == new_line.terminated
            {
                lcs[(old_index + 1) * width + new_index + 1] + 1
            } else {
                lcs[(old_index + 1) * width + new_index].max(lcs[old_index * width + new_index + 1])
            };
        }
    }

    let (mut old_index, mut new_index) = (0, 0);
    while old_index < old_count || new_index < new_count {
        if old_index < old_count
            && new_index < new_count
            && old_content[old_lines[old_index].text.clone()]
                == new_content[new_lines[new_index].text.clone()]
            && old_lines[old_index].terminated == new_lines[new_index].terminated
        {
            operations.push(EditDiffOp {
                kind: EditDiffOpKind::Context,
                old_line: window.old_lines.start + old_index,
                new_line: window.new_lines.start + new_index,
            });
            old_index += 1;
            new_index += 1;
        } else if old_index < old_count
            && (new_index == new_count
                || lcs[(old_index + 1) * width + new_index]
                    >= lcs[old_index * width + new_index + 1])
        {
            operations.push(EditDiffOp {
                kind: EditDiffOpKind::Removed,
                old_line: window.old_lines.start + old_index,
                new_line: window.new_lines.start + new_index,
            });
            old_index += 1;
        } else {
            operations.push(EditDiffOp {
                kind: EditDiffOpKind::Added,
                old_line: window.old_lines.start + old_index,
                new_line: window.new_lines.start + new_index,
            });
            new_index += 1;
        }
    }
    operations
}

fn edit_diff_myers_operations(
    old_content: &str,
    new_content: &str,
    old_lines: &[DiffLineSpan],
    new_lines: &[DiffLineSpan],
    window: &EditDiffWindow,
) -> Option<Vec<EditDiffOp>> {
    let old_count = old_lines.len();
    let new_count = new_lines.len();
    let max_distance = old_count.checked_add(new_count)?;
    let mut trace = vec![vec![Some(0)]];
    let mut trace_cells = 1usize;
    let mut common_prefix = 0usize;
    while common_prefix < old_count
        && common_prefix < new_count
        && edit_diff_lines_equal(
            old_content,
            new_content,
            old_lines,
            new_lines,
            common_prefix,
            common_prefix,
        )
    {
        common_prefix += 1;
    }
    trace[0][0] = Some(common_prefix);
    if common_prefix == old_count && common_prefix == new_count {
        return Some(
            (0..common_prefix)
                .map(|index| EditDiffOp {
                    kind: EditDiffOpKind::Context,
                    old_line: window.old_lines.start + index,
                    new_line: window.new_lines.start + index,
                })
                .collect(),
        );
    }

    for distance in 1..=max_distance {
        let level_cells = distance.checked_add(1)?;
        trace_cells = trace_cells.checked_add(level_cells)?;
        if trace_cells > MAX_EDIT_DIFF_MYERS_TRACE_CELLS {
            return None;
        }

        let distance_signed = isize::try_from(distance).ok()?;
        let previous = trace.last()?;
        let mut current = Vec::with_capacity(level_cells);
        let mut diagonal = -distance_signed;
        while diagonal <= distance_signed {
            let remove_x = edit_diff_myers_frontier_x(previous, distance - 1, diagonal - 1)
                .filter(|x| *x < old_count);
            let add_x =
                edit_diff_myers_frontier_x(previous, distance - 1, diagonal + 1).and_then(|x| {
                    let previous_y = isize::try_from(x).ok()? - (diagonal + 1);
                    let new_count = isize::try_from(new_count).ok()?;
                    (previous_y >= 0 && previous_y < new_count).then_some(x)
                });

            let use_add = match (remove_x, add_x) {
                (None, None) => {
                    current.push(None);
                    diagonal += 2;
                    continue;
                }
                (None, Some(_)) => true,
                (Some(_), None) => false,
                (Some(remove), Some(add)) => remove < add,
            };
            let (mut x, y) = if use_add {
                let x = add_x?;
                let y = isize::try_from(x).ok()? - diagonal;
                (x, y)
            } else {
                let x = remove_x?.checked_add(1)?;
                let y = isize::try_from(x).ok()? - diagonal;
                (x, y)
            };
            if y < 0 {
                current.push(None);
                diagonal += 2;
                continue;
            }
            let mut y = usize::try_from(y).ok()?;

            while x < old_count
                && y < new_count
                && edit_diff_lines_equal(old_content, new_content, old_lines, new_lines, x, y)
            {
                x += 1;
                y += 1;
            }

            if x > old_count || y > new_count {
                current.push(None);
                diagonal += 2;
                continue;
            }

            if x == old_count && y == new_count {
                return Some(edit_diff_myers_backtrack(
                    old_lines, new_lines, window, &trace, distance, x, y,
                ));
            }

            current.push(Some(x));
            diagonal += 2;
        }
        trace.push(current);
    }

    None
}

fn edit_diff_myers_frontier_x(
    frontier: &[Option<usize>],
    distance: usize,
    diagonal: isize,
) -> Option<usize> {
    let distance = isize::try_from(distance).ok()?;
    if diagonal < -distance || diagonal > distance || (distance - diagonal).rem_euclid(2) != 0 {
        return None;
    }
    let index = usize::try_from((diagonal + distance) / 2).ok()?;
    frontier.get(index).copied().flatten()
}

fn edit_diff_lines_equal(
    old_content: &str,
    new_content: &str,
    old_lines: &[DiffLineSpan],
    new_lines: &[DiffLineSpan],
    old_index: usize,
    new_index: usize,
) -> bool {
    old_content[old_lines[old_index].text.clone()] == new_content[new_lines[new_index].text.clone()]
        && old_lines[old_index].terminated == new_lines[new_index].terminated
}

fn edit_diff_myers_backtrack(
    old_lines: &[DiffLineSpan],
    new_lines: &[DiffLineSpan],
    window: &EditDiffWindow,
    trace: &[Vec<Option<usize>>],
    distance: usize,
    mut x: usize,
    mut y: usize,
) -> Vec<EditDiffOp> {
    let mut reversed = Vec::with_capacity(old_lines.len() + new_lines.len());
    for current_distance in (1..=distance).rev() {
        let previous_distance = current_distance - 1;
        let diagonal =
            isize::try_from(x).unwrap_or(isize::MAX) - isize::try_from(y).unwrap_or(isize::MAX);
        let previous = &trace[previous_distance];
        let remove_x = edit_diff_myers_frontier_x(previous, previous_distance, diagonal - 1)
            .filter(|old_x| *old_x < old_lines.len());
        let add_x =
            edit_diff_myers_frontier_x(previous, previous_distance, diagonal + 1).filter(|old_x| {
                let previous_y = isize::try_from(*old_x).unwrap_or(isize::MAX) - (diagonal + 1);
                previous_y >= 0
                    && previous_y < isize::try_from(new_lines.len()).unwrap_or(isize::MAX)
            });
        let use_add = match (remove_x, add_x) {
            (None, Some(_)) => true,
            (Some(_), None) | (None, None) => false,
            (Some(remove), Some(add)) => remove < add,
        };
        if use_add {
            let previous_x = add_x.expect("selected an available add frontier");
            let previous_y =
                usize::try_from(isize::try_from(previous_x).unwrap_or(isize::MAX) - (diagonal + 1))
                    .expect("add frontier has a nonnegative new position");
            while x > previous_x && y > previous_y + 1 {
                x -= 1;
                y -= 1;
                reversed.push(EditDiffOp {
                    kind: EditDiffOpKind::Context,
                    old_line: window.old_lines.start + x,
                    new_line: window.new_lines.start + y,
                });
            }
            reversed.push(EditDiffOp {
                kind: EditDiffOpKind::Added,
                old_line: window.old_lines.start + previous_x,
                new_line: window.new_lines.start + previous_y,
            });
            x = previous_x;
            y = previous_y;
        } else {
            let previous_x = remove_x.expect("selected an available remove frontier");
            let previous_y =
                usize::try_from(isize::try_from(previous_x).unwrap_or(isize::MAX) - (diagonal - 1))
                    .expect("remove frontier has a nonnegative new position");
            while x > previous_x + 1 && y > previous_y {
                x -= 1;
                y -= 1;
                reversed.push(EditDiffOp {
                    kind: EditDiffOpKind::Context,
                    old_line: window.old_lines.start + x,
                    new_line: window.new_lines.start + y,
                });
            }
            reversed.push(EditDiffOp {
                kind: EditDiffOpKind::Removed,
                old_line: window.old_lines.start + previous_x,
                new_line: window.new_lines.start + previous_y,
            });
            x = previous_x;
            y = previous_y;
        }
    }

    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        reversed.push(EditDiffOp {
            kind: EditDiffOpKind::Context,
            old_line: window.old_lines.start + x,
            new_line: window.new_lines.start + y,
        });
    }
    reversed.reverse();
    reversed
}

impl NormalizedFileContent {
    fn new(original: &str) -> Self {
        let mut text = String::with_capacity(original.len());
        let mut original_offsets = vec![0; 1];
        let mut chars = original.char_indices().peekable();

        while let Some((original_start, ch)) = chars.next() {
            let original_end = if ch == '\r' {
                if chars.peek().is_some_and(|(_, next)| *next == '\n') {
                    chars
                        .next()
                        .map_or(original_start + ch.len_utf8(), |(index, next)| {
                            index + next.len_utf8()
                        })
                } else {
                    original_start + ch.len_utf8()
                }
            } else {
                original_start + ch.len_utf8()
            };
            let normalized_char = if ch == '\r' { '\n' } else { ch };
            let normalized_start = text.len();
            text.push(normalized_char);
            let normalized_end = text.len();
            if original_offsets.len() <= normalized_end {
                original_offsets.resize(normalized_end + 1, original_end);
            }
            original_offsets[normalized_start] = original_start;
            original_offsets[normalized_start + 1..normalized_end].fill(original_start);
            original_offsets[normalized_end] = original_end;
        }

        Self {
            text,
            original_offsets,
        }
    }
}

fn normalize_edit_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

#[derive(Clone, Copy)]
struct FuzzyMatch {
    found: bool,
    index: usize,
    match_length: usize,
    used_fuzzy_match: bool,
}

fn fuzzy_find_text(content: &str, old_text: &str) -> FuzzyMatch {
    if let Some(index) = content.find(old_text) {
        return FuzzyMatch {
            found: true,
            index,
            match_length: old_text.len(),
            used_fuzzy_match: false,
        };
    }

    let fuzzy_content = normalize_for_fuzzy_match(content);
    let fuzzy_old_text = normalize_for_fuzzy_match(old_text);
    match fuzzy_content.find(&fuzzy_old_text) {
        Some(index) => FuzzyMatch {
            found: true,
            index,
            match_length: fuzzy_old_text.len(),
            used_fuzzy_match: true,
        },
        None => FuzzyMatch {
            found: false,
            index: usize::MAX,
            match_length: 0,
            used_fuzzy_match: false,
        },
    }
}

fn normalize_for_fuzzy_match(text: &str) -> String {
    let normalized = text.nfkc().collect::<String>();
    normalized
        .split('\n')
        .map(|line| {
            let normalized = line.chars().map(normalize_fuzzy_char).collect::<String>();
            normalized
                .trim_end_matches(is_javascript_whitespace)
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalize_fuzzy_char(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' => '\'',
        '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{201f}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        '\u{00a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        other => other,
    }
}

fn is_javascript_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'
            | '\u{000a}'
            | '\u{000b}'
            | '\u{000c}'
            | '\u{000d}'
            | '\u{0020}'
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

fn count_fuzzy_occurrences(content: &str, old_text: &str) -> usize {
    let fuzzy_content = normalize_for_fuzzy_match(content);
    let fuzzy_old_text = normalize_for_fuzzy_match(old_text);
    if fuzzy_old_text.is_empty() {
        return fuzzy_content.encode_utf16().count().saturating_sub(1);
    }
    fuzzy_content.match_indices(&fuzzy_old_text).count()
}

fn apply_text_replacements(content: &str, replacements: &[EditReplacement]) -> String {
    let mut result = content.to_owned();
    for replacement in replacements.iter().rev() {
        let start = replacement.match_index;
        result.replace_range(
            start..start + replacement.match_length,
            &replacement.new_text,
        );
    }
    result
}

fn text_line_spans(content: &str) -> Vec<(usize, usize)> {
    let mut offset = 0;
    content
        .split_inclusive('\n')
        .map(|line| {
            let span = (offset, offset + line.len());
            offset = span.1;
            span
        })
        .collect()
}

fn replacement_line_range(
    lines: &[(usize, usize)],
    replacement: &EditReplacement,
) -> Result<(usize, usize)> {
    let replacement_start = replacement.match_index;
    let replacement_end = replacement.match_index + replacement.match_length;
    let start_line = lines
        .iter()
        .position(|(start, end)| replacement_start >= *start && replacement_start < *end)
        .context("fuzzy edit match is outside the normalized content")?;
    let mut end_line = start_line;
    while end_line < lines.len() && lines[end_line].1 < replacement_end {
        end_line += 1;
    }
    if end_line >= lines.len() {
        bail!("fuzzy edit range is outside the normalized content");
    }
    Ok((start_line, end_line + 1))
}

fn widen_fuzzy_replacements(
    original_content: &str,
    fuzzy_content: &str,
    replacements: &[EditReplacement],
) -> Result<Vec<EditReplacement>> {
    let original_lines = text_line_spans(original_content);
    let fuzzy_lines = text_line_spans(fuzzy_content);
    if original_lines.len() != fuzzy_lines.len() {
        bail!("Cannot preserve unchanged lines because fuzzy matching changed the line count.");
    }

    let mut groups: Vec<(usize, usize, Vec<EditReplacement>)> = Vec::new();
    let mut sorted_replacements = replacements.to_vec();
    sorted_replacements.sort_by_key(|replacement| replacement.match_index);
    for replacement in sorted_replacements {
        let (start_line, end_line) = replacement_line_range(&fuzzy_lines, &replacement)?;
        if let Some((_, current_end, current_replacements)) = groups.last_mut()
            && start_line < *current_end
        {
            *current_end = (*current_end).max(end_line);
            current_replacements.push(replacement);
        } else {
            groups.push((start_line, end_line, vec![replacement]));
        }
    }

    let mut widened = Vec::with_capacity(groups.len());
    for (start_line, end_line, group_replacements) in groups {
        let fuzzy_start = fuzzy_lines[start_line].0;
        let fuzzy_end = fuzzy_lines[end_line - 1].1;
        let mut new_text = fuzzy_content[fuzzy_start..fuzzy_end].to_owned();
        for replacement in group_replacements.iter().rev() {
            let start = replacement.match_index - fuzzy_start;
            new_text.replace_range(
                start..start + replacement.match_length,
                &replacement.new_text,
            );
        }
        let original_start = original_lines[start_line].0;
        let original_end = original_lines[end_line - 1].1;
        widened.push(EditReplacement {
            match_index: original_start,
            match_length: original_end - original_start,
            edit_index: group_replacements[0].edit_index,
            new_text,
        });
    }
    Ok(widened)
}

fn apply_edit_replacements_to_original(
    original: &str,
    normalized: &NormalizedFileContent,
    replacements: &[EditReplacement],
) -> String {
    let mut result = original.to_owned();
    for replacement in replacements.iter().rev() {
        let original_start = normalized.original_offsets[replacement.match_index];
        let original_end =
            normalized.original_offsets[replacement.match_index + replacement.match_length];
        let line_ending = edit_line_ending_at(original, original_start);
        let new_text = normalize_edit_newlines(&replacement.new_text).replace('\n', line_ending);
        result.replace_range(original_start..original_end, &new_text);
    }
    result
}

fn edit_line_ending_at(content: &str, offset: usize) -> &str {
    let bytes = content.as_bytes();
    let next_lf = bytes
        .get(offset..)
        .and_then(|remaining| remaining.iter().position(|byte| *byte == b'\n'))
        .map(|relative| offset + relative);
    let previous_lf = bytes
        .get(..=offset.min(bytes.len().saturating_sub(1)))
        .and_then(|prefix| prefix.iter().rposition(|byte| *byte == b'\n'));
    let line_feed = next_lf.or(previous_lf);
    match line_feed {
        Some(index) if index > 0 && bytes[index - 1] == b'\r' => "\r\n",
        Some(_) => "\n",
        None if bytes.contains(&b'\r') => "\r",
        None => "\n",
    }
}

fn parse_edit_replacements(input: &Value) -> Result<Vec<(String, String)>> {
    let input = input
        .as_object()
        .context("edit tool input must be an object")?;
    if !input.get("path").is_some_and(Value::is_string) {
        bail!("edit input requires string field \"path\"");
    }
    for name in input.keys() {
        if !matches!(
            name.as_str(),
            "path" | "edits" | "oldText" | "newText" | "old_text" | "new_text"
        ) {
            bail!("edit tool input contains unknown field {name:?}");
        }
    }

    let has_camel_legacy = input.get("oldText").is_some() || input.get("newText").is_some();
    let has_snake_legacy = input.get("old_text").is_some() || input.get("new_text").is_some();
    if has_camel_legacy && has_snake_legacy {
        bail!("provide either camelCase or snake_case legacy edit fields, not both");
    }

    let legacy_replacement = if has_camel_legacy {
        Some((
            input
                .get("oldText")
                .and_then(Value::as_str)
                .context("edit input requires string field \"oldText\"")?
                .to_owned(),
            input
                .get("newText")
                .and_then(Value::as_str)
                .context("edit input requires string field \"newText\"")?
                .to_owned(),
        ))
    } else if has_snake_legacy {
        Some((
            input
                .get("old_text")
                .and_then(Value::as_str)
                .context("edit input requires string field \"old_text\"")?
                .to_owned(),
            input
                .get("new_text")
                .and_then(Value::as_str)
                .context("edit input requires string field \"new_text\"")?
                .to_owned(),
        ))
    } else {
        None
    };

    let mut replacements = if let Some(raw_edits) = input.get("edits") {
        let parsed;
        let edits = match raw_edits {
            Value::Array(edits) => edits.as_slice(),
            Value::String(json) => {
                parsed = serde_json::from_str::<Value>(json)
                    .context("`edits` string must contain a JSON array or edit object")?;
                match &parsed {
                    Value::Array(edits) => edits.as_slice(),
                    Value::Object(_) => std::slice::from_ref(&parsed),
                    _ => bail!("`edits` must be an array of edit objects"),
                }
            }
            Value::Object(_) => std::slice::from_ref(raw_edits),
            _ => bail!("`edits` must be an array of edit objects"),
        };
        edits
            .iter()
            .enumerate()
            .map(|(index, edit)| {
                let edit = edit
                    .as_object()
                    .with_context(|| format!("edits[{index}] must be an object"))?;
                for name in edit.keys() {
                    if !matches!(name.as_str(), "oldText" | "newText") {
                        bail!("edits[{index}] contains unknown field {name:?}");
                    }
                }
                let old_text = edit
                    .get("oldText")
                    .and_then(Value::as_str)
                    .with_context(|| format!("edits[{index}] requires string field \"oldText\""))?;
                let new_text = edit
                    .get("newText")
                    .and_then(Value::as_str)
                    .with_context(|| format!("edits[{index}] requires string field \"newText\""))?;
                Ok((old_text.to_owned(), new_text.to_owned()))
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        Vec::new()
    };

    if let Some(legacy_replacement) = legacy_replacement {
        replacements.push(legacy_replacement);
    }
    if replacements.is_empty() {
        bail!("Edit tool input is invalid. edits must contain at least one replacement.");
    }
    Ok(replacements)
}

async fn run_shell(
    input: &Value,
    root: &Path,
    executor: &dyn ToolCommandExecutor,
    cancellation: &CancellationToken,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    let command_text = string_arg(input, "command")?;
    let timeout = bash_timeout(input)?;
    let sandbox_permissions = sandbox_permissions_arg(input)?;
    validate_escalation(input, sandbox_permissions)?;
    let started_at = Instant::now();
    let working_directory = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        result = executor.working_directory(root) => result?,
    };
    let yield_wait = bash_yield(input)?;
    let tty = tty_arg(input)?;
    run_shell_with_session(
        command_text,
        working_directory,
        timeout,
        yield_wait,
        tty,
        sandbox_permissions,
        started_at,
        executor,
        cancellation,
        call_id,
        emit_event,
    )
    .await
}

/// Run a command in a persistent session and yield its session ID when it is
/// still running after `yield_wait`. This keeps a long command from holding the
/// conversation: the model can keep working and use the `process` tool to read
/// output, write stdin, or terminate the process.
#[allow(clippy::too_many_arguments)]
async fn run_shell_with_session(
    command_text: &str,
    working_directory: crate::tool_fs::ToolPath,
    timeout: Option<Duration>,
    yield_wait: Duration,
    tty: bool,
    sandbox_permissions: SandboxPermissions,
    started_at: Instant,
    executor: &dyn ToolCommandExecutor,
    cancellation: &CancellationToken,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    let mut output = BashOutputAccumulator::default();
    let mut decoder = LossyUtf8Stream::default();
    let mut output_events = ToolOutputEventEmitter::new(call_id);
    let mut discarded_bytes = 0usize;

    let mut snapshot = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            // The model never received a session ID, so report the same abort
            // result as the running path instead of a permission-style error.
            return Ok(tool_error_result("Command aborted".to_owned(), None));
        }
        result = executor.start_session(ToolCommandSessionStart {
            command: command_text.to_owned(),
            working_directory,
            initial_wait: Duration::ZERO,
            timeout,
            tty,
            sandbox_permissions,
        }) => result?,
    };
    let session_id = snapshot.id.clone();
    push_session_output(
        &mut snapshot,
        &mut decoder,
        &mut output,
        &mut output_events,
        &mut discarded_bytes,
        emit_event,
    )?;

    let yield_deadline = Instant::now() + yield_wait;
    let mut aborted = false;
    while matches!(snapshot.status, ToolCommandSessionStatus::Running) {
        let remaining = yield_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let wait = remaining.min(BASH_YIELD_POLL);
        snapshot = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                aborted = true;
                break;
            }
            result = executor.read_session(&session_id, wait) => result?,
        };
        push_session_output(
            &mut snapshot,
            &mut decoder,
            &mut output,
            &mut output_events,
            &mut discarded_bytes,
            emit_event,
        )?;
    }

    if aborted {
        // The model never received this session ID, so terminate the process
        // group instead of leaving an unreachable background process.
        if let Ok(mut final_snapshot) = executor.terminate_session(&session_id).await {
            push_session_output(
                &mut final_snapshot,
                &mut decoder,
                &mut output,
                &mut output_events,
                &mut discarded_bytes,
                emit_event,
            )?;
        }
        let final_chunk = decoder.finish();
        output.push(&final_chunk);
        output_events.push(&final_chunk, emit_event)?;
        output_events.finish(emit_event)?;
        let (mut combined, truncation, full_output_path, full_output_error) = output.finish(true);
        if let Some(notice) = truncation.notice(full_output_path.as_deref()) {
            combined.push_str("\n\n");
            combined.push_str(&notice);
        }
        if truncation.truncated && full_output_path.is_none() {
            let full_output_notice = match full_output_error.as_deref() {
                Some(error) => format!("[Full output unavailable: {error}]"),
                None => "[Full output unavailable]".to_owned(),
            };
            combined.push_str(&format!("\n\n{full_output_notice}"));
        }
        append_bash_status(&mut combined, "Command aborted");
        let unavailable_reason = full_output_error
            .as_deref()
            .map(|error| format!("Full output could not be saved: {error}"))
            .unwrap_or_else(|| "Bash output is retained as a bounded tail.".to_owned());
        return Ok(tool_error_result(
            combined,
            bash_output_truncation_details(
                &truncation,
                full_output_path.as_deref(),
                &unavailable_reason,
            ),
        ));
    }

    let running = matches!(snapshot.status, ToolCommandSessionStatus::Running);
    if !running {
        let final_chunk = decoder.finish();
        output.push(&final_chunk);
        output_events.push(&final_chunk, emit_event)?;
    }
    output_events.finish(emit_event)?;

    let (mut combined, truncation, full_output_path, full_output_error) = output.finish(true);
    let raw_display_output = combined.clone();
    if let Some(notice) = truncation.notice(full_output_path.as_deref()) {
        combined.push_str("\n\n");
        combined.push_str(&notice);
    }
    if truncation.truncated && full_output_path.is_none() {
        let full_output_notice = match full_output_error.as_deref() {
            Some(error) => format!("[Full output unavailable: {error}]"),
            None => "[Full output unavailable]".to_owned(),
        };
        combined.push_str(&format!("\n\n{full_output_notice}"));
    }
    if discarded_bytes > 0 {
        combined.push_str(&format!(
            "\n[{discarded_bytes} earlier output bytes were dropped by the process session buffer]"
        ));
    }
    let unavailable_reason = if running {
        "The command is still running; the file contains output received before the process session handoff.".to_owned()
    } else {
        full_output_error
            .as_deref()
            .map(|error| format!("Full output could not be saved: {error}"))
            .unwrap_or_else(|| "Bash output is retained as a bounded tail.".to_owned())
    };
    let mut details = bash_output_truncation_details(
        &truncation,
        full_output_path.as_deref(),
        &unavailable_reason,
    );

    match snapshot.status {
        ToolCommandSessionStatus::Running => {
            if combined.is_empty() {
                combined.push_str("(no output yet)");
            }
            combined.push_str(&format!(
                "\n\nCommand still running as process session `{session_id}`. Use the process tool with sessionId `{session_id}` to read more output, write stdin, or terminate it."
            ));
            let structured_output = json!({
                "output": raw_display_output,
                "truncated": truncation.truncated,
                "session_id": session_id,
                "wall_time_seconds": (started_at.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            });
            let details = details.get_or_insert_with(|| json!({}));
            details["sessionId"] = structured_output["session_id"].clone();
            details["status"] = json!("running");
            Ok(ToolResult {
                content: combined,
                is_error: false,
                content_blocks: Vec::new(),
                details: Some(details.clone()),
                usage: None,
                ordered_content: None,
                codemode_value: Some(structured_output),
            })
        }
        ToolCommandSessionStatus::Exited { exit_code } => {
            if snapshot.timed_out {
                if combined.is_empty() {
                    combined.push_str("(no output)");
                }
                append_bash_status(&mut combined, &bash_timeout_status(timeout));
                return Ok(tool_error_result(combined, details));
            }
            let structured_output = exit_code.map(|exit_code| {
                build_bash_structured_output(
                    raw_display_output,
                    full_output_path.as_deref(),
                    truncation.truncated,
                    exit_code,
                    started_at.elapsed(),
                )
            });
            if exit_code != Some(0) {
                let status = exit_code.map_or_else(
                    || "Command terminated without an exit code".to_owned(),
                    |code| format!("Command exited with code {code}"),
                );
                if combined.is_empty() {
                    combined.push_str("(no output)");
                }
                append_bash_status(&mut combined, &status);
                return Ok(match structured_output {
                    Some(value) => tool_error_result_with_codemode(combined, details, value),
                    None => tool_error_result(combined, details),
                });
            }
            if combined.is_empty() {
                combined.push_str("(no output)");
            }
            Ok(ToolResult {
                content: combined,
                is_error: false,
                content_blocks: Vec::new(),
                details,
                usage: None,
                ordered_content: None,
                codemode_value: structured_output,
            })
        }
    }
}

/// Feed one drained session snapshot into the bounded bash accumulator and the
/// running-output event stream. Snapshots only contain output produced since
/// the previous read, so every byte reaches the model exactly once.
fn push_session_output(
    snapshot: &mut ToolCommandSessionSnapshot,
    decoder: &mut LossyUtf8Stream,
    output: &mut BashOutputAccumulator,
    output_events: &mut ToolOutputEventEmitter,
    discarded_bytes: &mut usize,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<()> {
    *discarded_bytes = discarded_bytes
        .saturating_add(snapshot.stdout_truncated_bytes)
        .saturating_add(snapshot.stderr_truncated_bytes);
    snapshot.stdout_truncated_bytes = 0;
    snapshot.stderr_truncated_bytes = 0;
    if let Some(decoded) = snapshot.combined_output_text.take() {
        output.push(&decoded);
        return output_events.push(&decoded, emit_event);
    }
    let bytes = snapshot.combined_output.take().unwrap_or_else(|| {
        let mut bytes = std::mem::take(&mut snapshot.stdout);
        bytes.append(&mut snapshot.stderr);
        bytes
    });
    if bytes.is_empty() {
        return Ok(());
    }
    let decoded = decoder.push(&bytes);
    output.push(&decoded);
    output_events.push(&decoded, emit_event)
}

fn bash_yield(input: &Value) -> Result<Duration> {
    match input.get("yieldMs") {
        None => Ok(BASH_YIELD_DEFAULT),
        Some(value) => {
            let milliseconds = value
                .as_u64()
                .context("bash field `yieldMs` must be an integer from 0 to 30000")?;
            if milliseconds > BASH_YIELD_MAX_MS {
                bail!("bash field `yieldMs` must be from 0 to {BASH_YIELD_MAX_MS}");
            }
            Ok(Duration::from_millis(milliseconds))
        }
    }
}

fn tool_error_result(content: String, details: Option<Value>) -> ToolResult {
    ToolResult {
        content,
        is_error: true,
        content_blocks: Vec::new(),
        details,
        usage: None,
        ordered_content: None,
        codemode_value: None,
    }
}

fn tool_error_result_with_codemode(
    content: String,
    details: Option<Value>,
    codemode_value: Value,
) -> ToolResult {
    ToolResult {
        content,
        is_error: true,
        content_blocks: Vec::new(),
        details,
        usage: None,
        ordered_content: None,
        codemode_value: Some(codemode_value),
    }
}

fn append_bash_status(output: &mut String, status: &str) {
    if output.is_empty() {
        output.push_str(status);
    } else {
        output.push_str("\n\n");
        output.push_str(status);
    }
}

fn bash_timeout_status(timeout: Option<Duration>) -> String {
    match timeout {
        Some(timeout) => format!(
            "Command timed out after {} seconds",
            format_timeout_seconds(timeout)
        ),
        None => "Command timed out".to_owned(),
    }
}

fn format_timeout_seconds(timeout: Duration) -> String {
    let seconds = timeout.as_secs_f64();
    if seconds.fract() == 0.0 {
        format!("{}", seconds as u64)
    } else {
        format!("{seconds}")
    }
}

const STRUCTURED_BASH_OUTPUT_MAX_BYTES: usize = 1024 * 1024;

fn build_bash_structured_output(
    display_output: String,
    full_output_path: Option<&str>,
    display_truncated: bool,
    exit_code: i32,
    wall_time: Duration,
) -> Value {
    let (output, truncated) = match full_output_path {
        Some(path) if display_truncated => {
            read_structured_output(path, STRUCTURED_BASH_OUTPUT_MAX_BYTES)
                .unwrap_or((display_output, false))
        }
        _ => (display_output, false),
    };
    let mut value = json!({
        "output": output,
        "truncated": truncated,
        "exit_code": exit_code,
        "wall_time_seconds": (wall_time.as_secs_f64() * 10.0).round() / 10.0,
    });
    if truncated && let Some(path) = full_output_path {
        value["full_output_path"] = json!(path);
    }
    value
}

fn read_structured_output(path: &str, max_bytes: usize) -> std::io::Result<(String, bool)> {
    let bytes = std::fs::read(path)?;
    if bytes.len() <= max_bytes {
        return Ok((String::from_utf8_lossy(&bytes).into_owned(), false));
    }
    let head_bytes = max_bytes / 2;
    let tail_bytes = max_bytes - head_bytes;
    let head = String::from_utf8_lossy(&bytes[..head_bytes]);
    let tail = &bytes[bytes.len() - tail_bytes..];
    let mut tail_start = 0;
    while tail_start < tail.len() && (tail[tail_start] & 0xc0) == 0x80 {
        tail_start += 1;
    }
    let tail = String::from_utf8_lossy(&tail[tail_start..]);
    let omitted = bytes.len() - head_bytes - tail_bytes;
    Ok((
        format!("{head}\n\n[... {omitted} bytes omitted ...]\n\n{tail}"),
        true,
    ))
}

fn bash_output_truncation_details(
    truncation: &BashTruncation,
    full_output_path: Option<&str>,
    reason: &str,
) -> Option<Value> {
    let mut details = truncation_details(
        usize::try_from(truncation.total_bytes)
            .unwrap_or(usize::MAX)
            .saturating_sub(truncation.output_bytes),
        Some(
            truncation
                .total_lines
                .saturating_sub(truncation.output_lines),
        ),
        reason,
    )?;
    if let Some(path) = full_output_path {
        details["truncation"]["fullOutput"] = json!({"available": true, "path": path});
    }
    Some(details)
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

/// Run a user-requested RPC bash command, streaming every observed output
/// chunk to the client while retaining a Pi-sized tail in session context.
pub(crate) async fn run_rpc_bash<F>(
    command: &str,
    root: &Path,
    executor: &dyn ToolCommandExecutor,
    cancellation: &CancellationToken,
    on_output: &mut F,
) -> Result<BashExecutionResult>
where
    F: FnMut(&str) -> Result<()> + Send,
{
    let working_directory = executor.working_directory(root).await?;
    let mut output = BashOutputAccumulator::default();
    let mut decoder = LossyUtf8Stream::default();
    let execution = {
        let mut stream_output = |bytes: &[u8]| -> Result<()> {
            let decoded = decoder.push(bytes);
            output.push(&decoded);
            if !decoded.is_empty() {
                on_output(&decoded)?;
            }
            Ok(())
        };
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => None,
            result = executor.execute_combined_stream(
                ToolCommandRequest {
                    command: command.to_owned(),
                    working_directory,
                    timeout: None,
                    sandbox_permissions: SandboxPermissions::UseDefault,
                },
                &mut stream_output as &mut ToolCommandOutputCallback<'_>,
            ) => Some(result),
        }
    };
    let final_chunk = decoder.finish();
    output.push(&final_chunk);
    if !final_chunk.is_empty() {
        on_output(&final_chunk)?;
    }

    let (exit_code, cancelled) = match execution {
        None => (None, true),
        Some(Ok(exit_code)) => (exit_code, false),
        Some(Err(error)) => return Err(error),
    };
    let (output, truncation, full_output_path, _) = output.finish(true);
    Ok(BashExecutionResult {
        output,
        exit_code,
        cancelled,
        truncated: truncation.truncated,
        full_output_path,
    })
}

#[derive(Default)]
struct BashOutputAccumulator {
    tail: String,
    full_output_prefix: String,
    full_output_file: Option<NamedTempFile>,
    full_output_error: Option<String>,
    total_bytes: u64,
    newlines: u64,
    ends_with_newline: bool,
    tail_starts_mid_line: bool,
    current_line_bytes: u64,
    last_completed_line_bytes: u64,
}

impl BashOutputAccumulator {
    fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(text.len() as u64);
        self.newlines = self
            .newlines
            .saturating_add(text.bytes().filter(|byte| *byte == b'\n').count() as u64);
        if let Some(last_newline) = text.rfind('\n') {
            let previous_newline = text[..last_newline].rfind('\n');
            let bytes_before_last_newline = previous_newline.map_or_else(
                || self.current_line_bytes.saturating_add(last_newline as u64),
                |previous| (last_newline - previous - 1) as u64,
            );
            self.last_completed_line_bytes = bytes_before_last_newline;
            self.current_line_bytes = (text.len() - last_newline - 1) as u64;
        } else {
            self.current_line_bytes = self.current_line_bytes.saturating_add(text.len() as u64);
        }
        self.ends_with_newline = text.ends_with('\n');
        self.append_full_output(text);
        self.tail.push_str(text);
        if self.tail.len() > MAX_BASH_OUTPUT_BYTES {
            let mut remove = self.tail.len() - MAX_BASH_OUTPUT_BYTES;
            while !self.tail.is_char_boundary(remove) {
                remove += 1;
            }
            self.tail_starts_mid_line = !self.tail[..remove].ends_with('\n');
            self.tail.drain(..remove);
        }
    }

    fn total_lines(&self) -> u64 {
        if self.total_bytes == 0 {
            0
        } else if self.ends_with_newline {
            self.newlines
        } else {
            self.newlines.saturating_add(1)
        }
    }

    fn append_full_output(&mut self, text: &str) {
        if self.full_output_error.is_some() {
            return;
        }
        if self.full_output_file.is_some() {
            let result = self
                .full_output_file
                .as_mut()
                .expect("full-output file was checked")
                .as_file_mut()
                .write_all(text.as_bytes());
            if let Err(error) = result {
                self.full_output_file = None;
                self.full_output_error = Some(error.to_string());
            }
            return;
        }

        if self.total_bytes > MAX_BASH_OUTPUT_BYTES as u64
            || self.total_lines() > MAX_BASH_OUTPUT_LINES as u64
        {
            let mut file = match TempFileBuilder::new()
                .prefix("vanora-bash-")
                .suffix(".log")
                .tempfile()
            {
                Ok(file) => file,
                Err(error) => {
                    self.full_output_prefix.clear();
                    self.full_output_error = Some(error.to_string());
                    return;
                }
            };
            let write_result = file
                .as_file_mut()
                .write_all(self.full_output_prefix.as_bytes());
            let write_result =
                write_result.and_then(|()| file.as_file_mut().write_all(text.as_bytes()));
            self.full_output_prefix.clear();
            match write_result {
                Ok(()) => self.full_output_file = Some(file),
                Err(error) => self.full_output_error = Some(error.to_string()),
            }
        } else {
            self.full_output_prefix.push_str(text);
        }
    }

    fn keep_full_output_file(&mut self) -> Option<String> {
        let mut file = self.full_output_file.take()?;
        if let Err(error) = file.as_file_mut().flush() {
            self.full_output_error = Some(error.to_string());
            return None;
        }
        match file.keep() {
            Ok((file, path)) => {
                drop(file);
                Some(path.to_string_lossy().into_owned())
            }
            Err(error) => {
                self.full_output_error = Some(error.error.to_string());
                None
            }
        }
    }

    fn finish(
        mut self,
        keep_full_output: bool,
    ) -> (String, BashTruncation, Option<String>, Option<String>) {
        let total_lines = self.total_lines();
        let full_output_path = if keep_full_output {
            self.keep_full_output_file()
        } else {
            None
        };
        let full_output_error = if keep_full_output {
            self.full_output_error.clone()
        } else {
            None
        };
        let was_truncated = self.total_bytes > MAX_BASH_OUTPUT_BYTES as u64
            || total_lines > MAX_BASH_OUTPUT_LINES as u64;
        let mut tail = self.tail;
        let mut last_line_partial = false;
        if self.tail_starts_mid_line {
            let newline_count = tail.bytes().filter(|byte| *byte == b'\n').count();
            if newline_count == 0 || (newline_count == 1 && tail.ends_with('\n')) {
                // The buffer contains only the suffix of an oversized final line.
                if tail.ends_with('\n') {
                    tail.pop();
                }
                last_line_partial = true;
            } else if let Some(first_newline) = tail.find('\n') {
                // The initial fragment is from a line whose beginning fell out
                // of the rolling buffer. Keep only complete lines after it.
                tail.drain(..=first_newline);
            }
        }

        let (mut output, mut truncation) = truncate_bash_tail(&tail);
        truncation.total_bytes = self.total_bytes;
        if was_truncated && !last_line_partial && output.ends_with('\n') {
            output.pop();
        }
        let output_lines = bash_line_count(&output);
        let output_bytes = output.len();
        let truncated = was_truncated || truncation.truncated || last_line_partial;
        let truncated_by_lines = if last_line_partial {
            false
        } else if truncation.truncated {
            truncation.truncated_by_lines
        } else {
            total_lines > output_lines as u64 && output_lines >= MAX_BASH_OUTPUT_LINES
        };
        let last_line_bytes = if self.ends_with_newline {
            self.last_completed_line_bytes
        } else {
            self.current_line_bytes
        };
        truncation.truncated = truncated;
        truncation.truncated_by_lines = truncated_by_lines;
        truncation.total_lines = total_lines.min(usize::MAX as u64) as usize;
        truncation.output_lines = output_lines;
        truncation.output_bytes = output_bytes;
        truncation.last_line_partial = last_line_partial;
        truncation.last_line_bytes = last_line_bytes.min(usize::MAX as u64) as usize;
        (output, truncation, full_output_path, full_output_error)
    }
}

fn bash_line_count(output: &str) -> usize {
    if output.is_empty() {
        0
    } else if output.ends_with('\n') {
        output.bytes().filter(|byte| *byte == b'\n').count()
    } else {
        output.bytes().filter(|byte| *byte == b'\n').count() + 1
    }
}

#[derive(Default)]
struct LossyUtf8Stream {
    pending: Vec<u8>,
}

impl LossyUtf8Stream {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut output = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    output.push_str(text);
                    self.pending.clear();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        output.push_str(
                            std::str::from_utf8(&self.pending[..valid])
                                .expect("valid UTF-8 prefix"),
                        );
                    }
                    if let Some(invalid_len) = error.error_len() {
                        output.push('\u{fffd}');
                        self.pending.drain(..valid + invalid_len);
                    } else {
                        self.pending.drain(..valid);
                        break;
                    }
                }
            }
        }
        output
    }

    fn finish(&mut self) -> String {
        let output = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        output
    }
}

async fn run_process(
    input: &Value,
    root: &Path,
    executor: &dyn ToolCommandExecutor,
    cancellation: &CancellationToken,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    let action = string_arg(input, "action")?;
    let wait = process_wait(input)?;
    match action {
        "start" => {
            validate_process_fields(
                input,
                &[
                    "action",
                    "command",
                    "waitMs",
                    "timeout",
                    "tty",
                    "sandboxPermissions",
                    "justification",
                ],
            )?;
            let command = string_arg(input, "command")?;
            let timeout = bash_timeout(input)?;
            let tty = tty_arg(input)?;
            let sandbox_permissions = sandbox_permissions_arg(input)?;
            validate_escalation(input, sandbox_permissions)?;
            let working_directory = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                result = executor.working_directory(root) => result?,
            };
            let snapshot = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                result = executor.start_session(ToolCommandSessionStart {
                    command: command.to_owned(),
                    working_directory,
                    initial_wait: wait,
                    timeout,
                    tty,
                    sandbox_permissions,
                }) => result?,
            };
            if cancellation.is_cancelled() {
                let _ = executor.terminate_session(&snapshot.id).await;
                bail!("Operation aborted");
            }
            process_snapshot_result(snapshot, call_id, emit_event)
        }
        "read" => {
            validate_process_fields(input, &["action", "sessionId", "waitMs"])?;
            let session_id = string_arg(input, "sessionId")?;
            let snapshot = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!("Operation aborted"),
                result = executor.read_session(session_id, wait) => result?,
            };
            process_snapshot_result(snapshot, call_id, emit_event)
        }
        "write" => {
            validate_process_fields(input, &["action", "sessionId", "input"])?;
            let session_id = string_arg(input, "sessionId")?;
            let text = string_arg(input, "input")?;
            let snapshot = tokio::select! {
                biased;
                _ = cancellation.cancelled() => bail!(
                    "Operation aborted; input may have been partially delivered"
                ),
                result = executor.write_session(session_id, text.as_bytes().to_vec()) => result?,
            };
            process_snapshot_result(snapshot, call_id, emit_event)
        }
        "terminate" => {
            validate_process_fields(input, &["action", "sessionId"])?;
            let session_id = string_arg(input, "sessionId")?;
            // Termination settles even when the turn is cancelled so an
            // aborted turn cannot leave the process group running.
            let snapshot = executor.terminate_session(session_id).await?;
            process_snapshot_result(snapshot, call_id, emit_event)
        }
        _ => bail!("process action must be `start`, `read`, `write`, or `terminate`"),
    }
}

fn process_wait(input: &Value) -> Result<Duration> {
    match input.get("waitMs") {
        None => Ok(Duration::from_secs(1)),
        Some(value) => {
            let max_milliseconds = MAX_PROCESS_WAIT.as_millis();
            let milliseconds = value.as_u64().with_context(|| {
                format!("process field `waitMs` must be an integer from 0 to {max_milliseconds}")
            })?;
            if u128::from(milliseconds) > max_milliseconds {
                bail!("process field `waitMs` must be from 0 to {max_milliseconds}");
            }
            Ok(Duration::from_millis(milliseconds))
        }
    }
}

fn validate_process_fields(input: &Value, allowed: &[&str]) -> Result<()> {
    let object = input
        .as_object()
        .context("process input must be a JSON object")?;
    if let Some(field) = object
        .keys()
        .find(|field| !allowed.contains(&field.as_str()))
    {
        bail!("unknown process field {field:?}");
    }
    Ok(())
}

fn process_snapshot_result(
    snapshot: ToolCommandSessionSnapshot,
    call_id: &str,
    emit_event: &mut impl FnMut(AgentEvent) -> Result<()>,
) -> Result<ToolResult> {
    let (content, output, details) = format_process_snapshot(snapshot);
    if let Some(output) = output {
        let mut output_events = ToolOutputEventEmitter::new(call_id);
        output_events.push(&output, emit_event)?;
        output_events.finish(emit_event)?;
    }
    Ok(ToolResult {
        content,
        is_error: false,
        content_blocks: Vec::new(),
        details,
        usage: None,
        ordered_content: None,
        codemode_value: None,
    })
}

fn format_process_snapshot(
    mut snapshot: ToolCommandSessionSnapshot,
) -> (String, Option<String>, Option<Value>) {
    let combined = snapshot.combined_output_text.take().unwrap_or_else(|| {
        let bytes = snapshot.combined_output.take().unwrap_or_else(|| {
            let mut bytes = snapshot.stdout;
            bytes.extend_from_slice(&snapshot.stderr);
            bytes
        });
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let (mut output, truncation) = truncate_bash_tail(&combined);
    if let Some(notice) = truncation.notice(None) {
        output.push_str("\n\n");
        output.push_str(&notice);
    }
    let discarded_bytes = snapshot
        .stdout_truncated_bytes
        .saturating_add(snapshot.stderr_truncated_bytes);
    if discarded_bytes > 0 {
        output.push_str(&format!(
            "\n[{discarded_bytes} earlier output bytes discarded]"
        ));
    }
    let output_for_event = if output.is_empty() {
        None
    } else {
        Some(output.clone())
    };
    if output.is_empty() {
        output.push_str("(no new output)");
    }
    output.push_str("\n\n");
    match snapshot.status {
        ToolCommandSessionStatus::Running if snapshot.timed_out => output.push_str(&format!(
            "Process session `{}` reached its timeout and is being terminated.",
            snapshot.id
        )),
        ToolCommandSessionStatus::Running => output.push_str(&format!(
            "Process session `{}` is running. Use `process` with this sessionId to read output, write input, or terminate it.",
            snapshot.id
        )),
        ToolCommandSessionStatus::Exited { exit_code } if snapshot.timed_out => {
            output.push_str(&format!(
                "Process session `{}` was terminated after reaching its timeout.",
                snapshot.id
            ));
            if let Some(code) = exit_code {
                output.push_str(&format!(" Exit code: {code}."));
            }
        }
        ToolCommandSessionStatus::Exited { exit_code: Some(code) } => output.push_str(&format!(
            "Process session `{}` exited with code {code}.",
            snapshot.id
        )),
        ToolCommandSessionStatus::Exited { exit_code: None } => output.push_str(&format!(
            "Process session `{}` exited without a normal exit code.",
            snapshot.id
        )),
    }
    let details = if truncation.truncated || discarded_bytes > 0 {
        truncation_details(
            usize::try_from(truncation.total_bytes)
                .unwrap_or(usize::MAX)
                .saturating_sub(truncation.output_bytes)
                .saturating_add(discarded_bytes),
            (discarded_bytes == 0).then(|| {
                truncation
                    .total_lines
                    .saturating_sub(truncation.output_lines)
            }),
            "Process sessions retain only bounded recent output; discarded output was not saved.",
        )
    } else {
        None
    };
    (output, output_for_event, details)
}

fn tty_arg(input: &Value) -> Result<bool> {
    match input.get("tty") {
        None => Ok(false),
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
        Some("with_additional_permissions") => Ok(SandboxPermissions::WithAdditionalPermissions),
        Some(other) => bail!(
            "sandboxPermissions must be use_default, require_escalated, or with_additional_permissions; got {other:?}"
        ),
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

fn validate_grep_fields(input: &Value) -> Result<()> {
    let object = input
        .as_object()
        .context("grep input must be a JSON object")?;
    const ALLOWED: &[&str] = &[
        "pattern",
        "path",
        "glob",
        "ignoreCase",
        "literal",
        "context",
        "limit",
    ];
    if let Some(field) = object
        .keys()
        .find(|field| !ALLOWED.contains(&field.as_str()))
    {
        bail!("unknown grep field {field:?}");
    }
    for name in ["pattern", "path", "glob"] {
        if let Some(value) = object.get(name)
            && !value.is_string()
        {
            bail!("grep field {name:?} must be a string");
        }
    }
    if !object.get("pattern").is_some_and(Value::is_string) {
        bail!("grep input requires string field \"pattern\"");
    }
    for name in ["ignoreCase", "literal"] {
        if let Some(value) = object.get(name)
            && !value.is_boolean()
        {
            bail!("grep field {name:?} must be a boolean");
        }
    }
    for name in ["context", "limit"] {
        if let Some(value) = object.get(name)
            && value.as_f64().is_none()
        {
            bail!("grep field {name:?} must be a number");
        }
    }
    Ok(())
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

        let mut custom = ToolWorkspace::new(local.root.clone(), Arc::new(LocalToolFileSystem));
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
        tool_command::{LocalToolCommandExecutor, ToolCommandSessionSnapshot},
    };

    use super::*;

    fn tool_call(name: &str, input: Value) -> ToolCall {
        ToolCall {
            id: format!("call-{name}"),
            name: name.to_owned(),
            input,
            arguments_error: None,
        }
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

    fn process_session_id(content: &str) -> String {
        content
            .split('`')
            .nth(1)
            .expect("process output names its session")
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
                "yieldMs": 50
            }),
            &root,
            &executor,
            &cancellation,
            "call-bash-utf8",
            &mut emit,
        )
        .await?;
        let session_id = process_session_id(&start.content);
        let mut output = start.content;
        for _ in 0..5 {
            let read = run_process(
                &json!({"action": "read", "sessionId": session_id, "waitMs": 250}),
                &root,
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
    async fn process_reads_keep_a_split_utf8_sequence() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let executor = LocalToolCommandExecutor::default();
        let cancellation = CancellationToken::new();
        let mut emit = |_event: AgentEvent| Ok(());
        let start = run_process(
            &json!({
                "action": "start",
                "command": "printf '\\342'; sleep 0.4; printf '\\202\\254'; sleep 0.2",
                "waitMs": 100
            }),
            &root,
            &executor,
            &cancellation,
            "call-process-split-start",
            &mut emit,
        )
        .await?;
        let session_id = process_session_id(&start.content);
        let mut output = start.content;
        for _ in 0..5 {
            let read = run_process(
                &json!({"action": "read", "sessionId": session_id, "waitMs": 250}),
                &root,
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
        SessionPermissions::new(
            crate::legacy_permission_policy(mode),
            PermissionRules::empty(),
            false,
        )
    }

    #[tokio::test]
    async fn plan_mode_allows_reads_and_exit_but_denies_mutation() {
        let mut permissions = SessionPermissions::new(
            crate::permissions::PermissionPreset::Plan.policy(),
            PermissionRules::empty(),
            false,
        );
        permissions.plan.activate(&mut permissions.policy);
        let mut allowed = HashSet::new();
        authorize(
            &tool_call("read", json!({"path": "src/main.rs"})),
            &mut permissions,
            None,
            &mut allowed,
            &CancellationToken::new(),
        )
        .await
        .expect("read is allowed in plan mode");
        authorize(
            &tool_call("exit_plan_mode", json!({"plan": "1. Wire it"})),
            &mut permissions,
            None,
            &mut allowed,
            &CancellationToken::new(),
        )
        .await
        .expect("exit_plan_mode is allowed in plan mode");

        for name in ["write", "edit", "bash"] {
            let mut plan_permissions = permissions.clone();
            let error = match authorize(
                &tool_call(name, json!({"path": "src/main.rs", "command": "true"})),
                &mut plan_permissions,
                None,
                &mut HashSet::new(),
                &CancellationToken::new(),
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

    #[tokio::test]
    async fn control_tools_need_no_prompt_in_ask_or_read_only() {
        for name in ["goal", "todo", "codemode"] {
            for mode in [PermissionMode::Ask, PermissionMode::ReadOnly] {
                let mut allowed = HashSet::new();
                let mut permissions = test_permissions(mode);
                authorize(
                    &tool_call(name, json!({})),
                    &mut permissions,
                    None,
                    &mut allowed,
                    &CancellationToken::new(),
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
                    &mut permissions,
                    None,
                    &mut HashSet::new(),
                    &CancellationToken::new(),
                )
                .await
                {
                    Ok(_) => panic!("{name} was authorized in {mode} mode without a frontend"),
                    Err(error) => error,
                };
                let expected = if mode == PermissionMode::Ask {
                    "requires permission"
                } else {
                    "read-only"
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
            &mut permissions,
            None,
            &mut HashSet::new(),
            &CancellationToken::new(),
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
            &mut permissions,
            Some(&client),
            &mut HashSet::new(),
            &CancellationToken::new(),
        )
        .await
        .expect("approved escalation must run");
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn unknown_tools_are_side_effecting_under_ask() {
        let mut allowed = HashSet::new();
        let mut permissions = test_permissions(PermissionMode::Ask);
        let error = match authorize(
            &tool_call("future_tool", json!({})),
            &mut permissions,
            None,
            &mut allowed,
            &CancellationToken::new(),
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
    async fn allow_session_is_scoped_to_the_process_action() {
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
        let terminate = tool_call("process", json!({"action": "terminate", "sessionId": "x"}));
        authorize(
            &terminate,
            &mut permissions,
            Some(&client),
            &mut allowed,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        responder.await.unwrap();
        assert_eq!(allowed, HashSet::from([session_permission_key(&terminate)]));
        let start = tool_call("process", json!({"action": "start", "command": "true"}));
        let error = match authorize(
            &start,
            &mut permissions,
            None,
            &mut allowed,
            &CancellationToken::new(),
        )
        .await
        {
            Ok(_) => panic!("process start reused the terminate grant"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("requires permission"),
            "authorization error was {error:?}"
        );
    }
}
