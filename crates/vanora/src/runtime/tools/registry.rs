//! Built-in tool definitions and per-session catalog composition.

use std::collections::HashSet;

use anyhow::{Result, bail};
use serde_json::json;

use crate::runtime::{
    ConstrainedSampling, StrictSampling, html_preview, model::ToolSpec, plugins::PluginManager,
};

use super::{
    SESSION_SEARCH_TOOL_NAME, ask, host_coordination, is_mcp_resource_tool, session_search,
};

/// Session catalog summaries also contribute to capability search.
pub(crate) const DEFERRED_TOOL_HINTS: &[(&str, &str)] = &[
    (
        crate::runtime::action_review::TOOL_NAME,
        "independently assess a proposed action or inspect recent reviews",
    ),
    ("lsp", "resolve symbol definitions, references, or types"),
    (
        "lsp_diagnostics",
        "get language-server diagnostics for specific files",
    ),
    ("todo", "track progress on a multi-step task"),
    ("goal", "track a user-requested goal across turns"),
    ("ask", "questions with deferred or blocking replies"),
    (
        "agent",
        "parallel investigations or assignments in separate child contexts can reduce elapsed time at the cost of extra model usage and handoff",
    ),
    ("list_agents", "find a suitable subagent role"),
    (
        "workflow",
        "script concurrent steps, dependencies and branches across subagents at the cost of script setup",
    ),
    (
        "team_session_list",
        "existing sessions with a shared mailbox and task board",
    ),
    (
        "codemode",
        "combine tool calls or aggregate results inside JavaScript",
    ),
    (
        "session_search",
        "recover prior conversation context in this workspace",
    ),
    ("web_search", "find current public information"),
    ("web_fetch", "read a known URL"),
    ("create_preview", "publish an interactive HTML preview"),
    (
        crate::protocol::browser_use::TOOL_NAME,
        "test or inspect a live web UI",
    ),
    ("computer_use", "operate an authorized desktop"),
    ("host_tasks", "coordinate with the connected Host"),
];

pub(crate) fn definitions() -> Vec<ToolSpec> {
    let shell = crate::runtime::tool_shell::tool_shell();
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
            name: crate::runtime::action_review::TOOL_NAME.to_owned(),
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
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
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
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "agent".to_owned(),
            description: concat!(
                "Delegate a bounded task to a subagent, or resume a cancelled, interrupted, failed, or completed subagent run by passing resume with its taskId. Match the role to the task: explorer for read-only investigation, worker for scoped edits once target files and interfaces are known, reviewer for read-only review, or call list_agents to inspect configured roles. ",
                "Explore unknown code paths before dispatching workers; do not use worker for read-only exploration or bundle open-ended investigation into a worker task. ",
                "For substantial work, pass ready independent assignments together in one tasks batch with separate write scopes. Use agent and task for a single assignment, or chain when each assignment needs the previous result. ",
                r#"Build fresh task objects for agent calls, even when the assignments came from a todo checklist. For example, submit {"tasks":[{"agent":"explorer","task":"Read the guide"},{"agent":"explorer","task":"Check the examples"}]}. Keep todo fields such as activeForm in the checklist. "#,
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
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "task_list".to_owned(),
            description: "List runs started in this session and their status. Use task_get with the taskId when you need a particular result.".to_owned(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "task_get".to_owned(),
            description: "Read a subagent by taskId, including its progress and available results. An optional timeoutMs waits briefly for the result without cancelling the task.".to_owned(),
            input_schema: json!({"type":"object","properties":{"taskId":{"type":"string","minLength":1},"timeoutMs":{"type":"integer","minimum":0,"maximum":30000}},"required":["taskId"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "task_stop".to_owned(),
            description: "Request cancellation of a running subagent task.".to_owned(),
            input_schema: json!({"type":"object","properties":{"taskId":{"type":"string","minLength":1}},"required":["taskId"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "send_message".to_owned(),
            description: "Queue input for a running subagent (taskId) or an independent Team session (session from team_session_list). Steer redirects at a turn boundary and is the default; use follow_up to start another turn when the target would otherwise stop. Keep subagent messages within that agent's role and assigned scope—do not append new exploration work to a worker. Parallel tasks runs share one inbox (whichever running child reaches a turn boundary next consumes queued input), so start tasks separately when they may need individual steering. An idle Team session wakes automatically when a message arrives (or reads queued messages on its next run when background delivery is unavailable).".to_owned(),
            input_schema: json!({"type":"object","properties":{"taskId":{"type":"string","minLength":1},"session":{"type":"string","minLength":1},"message":{"type":"string","minLength":1},"mode":{"type":"string","enum":["steer","follow_up"],"default":"steer"}},"required":["message"],"oneOf":[{"required":["taskId"]},{"required":["session"]}],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "list_agents".to_owned(),
            description: "List configured subagent definitions. Call this before agent when you do not know which role fits the task.".to_owned(),
            input_schema: json!({"type":"object","properties":{"agentScope":{"type":"string","enum":["user","project","both"]}},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "agent_workspaces".to_owned(),
            description: "List persisted isolated subagent worktrees.".to_owned(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "exit_plan_mode".to_owned(),
            description: "Leave plan mode by presenting the complete implementation plan for approval. Only available while plan mode is active. The user can approve and run, approve with automatic workspace edits, keep planning, or reject the plan. Do not call this tool before the plan is complete.".to_owned(),
            input_schema: json!({"type":"object","properties":{"plan":{"type":"string","minLength":1,"description":"The complete plan to execute, including the steps and files involved."}},"required":["plan"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "web_fetch".to_owned(),
            description: "Fetch an http(s) URL and return bounded text. HTML is converted to plain text, responses are cached for 15 minutes, and private or local addresses are refused. Read-only.".to_owned(),
            input_schema: json!({"type":"object","properties":{"url":{"type":"string","minLength":1}},"required":["url"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "web_search".to_owned(),
            description: "Search the web and return titles, URLs, and snippets. Sends the query to the configured search service; do not include secrets or private content.".to_owned(),
            input_schema: json!({"type":"object","properties":{"query":{"type":"string","minLength":1},"limit":{"type":"integer","minimum":1,"maximum":20}},"required":["query"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_session_list".to_owned(),
            description: "List the registered independent sessions in the local Team mailbox, including their session IDs, names, status, and workspace paths so teammates can see whether they share a checkout or work in separate Git worktrees. Linked Git worktrees of the same repository share the default repository team automatically.".to_owned(),
            input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_create".to_owned(),
            description: "Create a shared task for coordination across independent Team sessions. Use depends_on for prerequisite task IDs. Find teammates and their workspaces with team_session_list and coordinate through send_message with session. For parallel editing work, keep each teammate in an independent Git worktree and branch instead of editing the same checkout concurrently, and record owned files, branch, or worktree expectations in details. Teammates can claim ready tasks with team_task_claim and report completion with team_task_update.".to_owned(),
            input_schema: json!({"type":"object","properties":{"title":{"type":"string","minLength":1},"details":{"type":"string"},"depends_on":{"type":"array","items":{"type":"string"}}},"required":["title"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_update".to_owned(),
            description: "Update a shared team task's status, owner, title, or details. When completing an editing task from an independent Git worktree, include the branch name, worktree path, and verification summary in details or a handoff message.".to_owned(),
            input_schema: json!({"type":"object","properties":{"id":{"type":"string","minLength":1},"status":{"type":"string","enum":["pending","in_progress","completed","blocked"]},"owner":{"type":"string","minLength":1},"title":{"type":"string","minLength":1},"details":{"type":"string"}},"required":["id"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_claim".to_owned(),
            description: "Claim a pending, unowned shared team task whose dependencies are complete.".to_owned(),
            input_schema: json!({"type":"object","properties":{"id":{"type":"string","minLength":1}},"required":["id"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_list".to_owned(),
            description: "List shared team tasks, their owners, status, and dependencies.".to_owned(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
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
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "codemode".to_owned(),
            description: crate::runtime::codemode::create_description(&[], None, None),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "code":{"type":"string","minLength":1}
                },
                "required":["code"],
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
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
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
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
    crate::protocol::browser_use::TOOL_NAME,
];

/// Resolve legacy entries in configured tool lists without registering alias tools.
pub(crate) fn normalize_tool_names(mut tools: HashSet<String>) -> HashSet<String> {
    if tools.remove("process") {
        tools.extend(["bash".to_owned(), "write_stdin".to_owned()]);
    }
    let mut browser = false;
    tools.retain(|name| {
        let matches = crate::protocol::browser_use::canonical_tool_name(name)
            == crate::protocol::browser_use::TOOL_NAME;
        browser |= matches;
        !matches
    });
    if browser {
        tools.insert(crate::protocol::browser_use::TOOL_NAME.to_owned());
    }
    tools
}

pub(crate) fn definitions_for(allowed_tools: Option<&HashSet<String>>) -> Result<Vec<ToolSpec>> {
    let definitions = definitions();
    let Some(allowed_tools) = allowed_tools else {
        return Ok(definitions);
    };

    for name in allowed_tools {
        if PARENT_ONLY_TOOL_NAMES.contains(&crate::protocol::browser_use::canonical_tool_name(name))
        {
            bail!("child agents cannot invoke orchestration tool {name:?}");
        }
        if name != crate::runtime::computer_use::TOOL_NAME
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
        || normalized.eq_ignore_ascii_case(crate::runtime::computer_use::TOOL_NAME)
        || crate::protocol::browser_use::canonical_tool_name(normalized)
            == crate::protocol::browser_use::TOOL_NAME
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
        if PARENT_ONLY_TOOL_NAMES.contains(&crate::protocol::browser_use::canonical_tool_name(name))
        {
            bail!("child agents cannot invoke the parent-only tool {name:?}");
        }
        if name != crate::runtime::computer_use::TOOL_NAME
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_aliases_share_one_allowlist_entry_and_remain_parent_only() {
        let names = HashSet::from([
            "browser".to_owned(),
            "browser_use".to_owned(),
            "read".to_owned(),
        ]);
        assert_eq!(
            normalize_tool_names(names),
            HashSet::from(["browser_use".to_owned(), "read".to_owned()])
        );
        for name in ["browser", "browser_use"] {
            assert!(is_reserved_builtin_tool_name(name));
            let allowed = HashSet::from([name.to_owned()]);
            let error = definitions_for(Some(&allowed)).expect_err("both aliases are parent-only");
            assert!(error.to_string().contains("child agents cannot invoke"));
        }
    }
}
