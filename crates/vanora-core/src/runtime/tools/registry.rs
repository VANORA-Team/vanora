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
    (
        "todo",
        "this session's checklist, to plan work with several steps and track its progress",
    ),
    (
        "goal",
        "a user-requested objective that persists across turns",
    ),
    ("ask", "questions with deferred or blocking replies"),
    (
        "agent",
        "bounded assignments in this session, including read-only planning with the planner role, parallel investigations and isolated implementations",
    ),
    ("list_agents", "available subagent roles"),
    (
        "agent_workspaces",
        "preview, integrate, discard or defer the changes of isolated subagents",
    ),
    (
        "workflow",
        "scripted stages, parallel branches and shared verification with subagents",
    ),
    (
        "team_task_create",
        "shared board for task ownership, dependencies and handoffs across independent sessions and repositories",
    ),
    (
        "team_task_claim",
        "claims an unassigned Team task for this session once prerequisites are complete",
    ),
    (
        "team_session_list",
        "registered teammates, their workspaces, availability and how sessions join",
    ),
    (
        "team_session_create",
        "open a new teammate session in this session's team, in a directory",
    ),
    (
        "codemode",
        "combine tool calls or aggregate results inside JavaScript",
    ),
    (
        "session_search",
        "recover prior conversation context in this workspace",
    ),
    (
        "image_generate",
        "generate an image from text with Vanora API and save a PNG",
    ),
    ("web_search", "find current public information"),
    ("web_fetch", "read a known URL"),
    (
        "create_preview",
        "interactive HTML previews for comparing UI designs, layouts, and before/after changes",
    ),
    (
        crate::protocol::browser_use::TOOL_NAME,
        "test or inspect a live web UI",
    ),
    ("computer_use", "operate an authorized desktop"),
    ("host_tasks", "coordinate with the connected Host"),
];

pub(crate) fn send_message_spec(team: bool) -> ToolSpec {
    let mut description = String::from(
        "Sends input to a child run by taskId. The default steer mode redirects at a turn boundary. follow_up can start another turn. A batch shares an inbox. A child reference targets one recipient.",
    );
    let mut input_schema = json!({
        "type":"object",
        "properties":{
            "taskId":{"type":"string","minLength":1},
            "message":{"type":"string","minLength":1},
            "mode":{"type":"string","enum":["steer","follow_up"],"default":"steer"}
        },
        "required":["message"],
        "additionalProperties":false
    });
    if team {
        description.push_str(" The alternative session field addresses a Team member by ID or unique name. This registers the sender in the workspace Team if unjoined. Idle members wake when background delivery is enabled or read mail on their next run.");
        input_schema["properties"]["session"] = json!({"type":"string","minLength":1});
        input_schema["oneOf"] = json!([{"required":["taskId"]},{"required":["session"]}]);
    } else {
        input_schema["required"] = json!(["message", "taskId"]);
    }
    ToolSpec {
        name: "send_message".to_owned(),
        description,
        input_schema,
        constrained_sampling: None,
        execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
    }
}

/// The `bash` tool description for commands that run in `shell`. Which shell
/// that is can change with the session's permissions, so a request replaces
/// the registry's description with the one for its current shell.
pub(crate) fn bash_description(shell: &crate::runtime::tool_shell::ToolShell) -> String {
    format!(
        "{} For ordinary workspace calls, pass just `command`. Omitted permissions default to `use_default`. If the user, a reviewer, or host policy refuses an operation, stop attempting it while that refusal is in force. It waits up to `yieldMs` for the command to finish, and returns a session ID when the command is still running. A backgrounded command reports its exit automatically when background delivery is enabled; end the turn after handing off unless you have independent work. `expectedMs` optionally schedules one progress check-in after handoff — set it only when intermediate output matters, never repeatedly. Use write_stdin with the session ID to collect output, send input or stop the process group. ps lists this session's background shell processes and their status. A PTY supports terminal-oriented programs, while the default uses separate pipes. timeout is optional and measured in seconds; the process group is terminated when it expires. Output is limited to the last 2000 lines or 50KB; when a completed command's output is truncated, the complete output is saved in a temporary file and its path is returned.",
        shell.bash_tool_summary()
    )
}

pub(crate) fn definitions() -> Vec<ToolSpec> {
    let subagent_task = json!({
        "type":"object",
        "properties":{
            "agent":{"type":"string","minLength":1,"description":"Configured role name, such as explorer, reviewer, worker or default."},
            "task":{"type":"string","minLength":1},
            "cwd":{"type":"string","minLength":1},
            "isolation":{"type":"string","enum":["direct","worktree"]},
            "owns":{"type":"array","items":{"type":"string","minLength":1}},
            "context":{"type":"string","enum":["fresh","fork"],"description":"fresh starts with the assignment. fork also includes the available parent conversation."},
            "schema":{"type":"object"}
        },
        "required":["agent","task"],
        "additionalProperties":false
    });
    vec![
        ToolSpec {
            name: crate::runtime::action_review::TOOL_NAME.to_owned(),
            description: "Independently review a proposed tool action without executing it. Without tool or arguments it lists recent reviews.".to_owned(),
            input_schema: json!({"type":"object","properties":{"tool":{"type":"string"},"arguments":{"type":"object","additionalProperties":true}},"additionalProperties":false}),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema { strict: StrictSampling::Prefer }),
            execution_mode: None,
        },
        ToolSpec {
            name: "read".to_owned(),
            description: "Read a text file or image (jpg, png, gif, webp, bmp). Images are sent as attachments. Text output is truncated to 2000 lines or 50KB (whichever is hit first); offset and limit select a range within the file. Paths are subject to the current file access policy.".to_owned(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string","description":"Path to the file to read (relative or absolute)."},"offset":{"type":"number","description":"Line number to start reading from (1-indexed)."},"limit":{"type":"number","description":"Maximum number of lines to read."}},"required":["path"],"additionalProperties":false}),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema {
                strict: StrictSampling::Prefer,
            }),
            execution_mode: None,
        },
        ToolSpec {
            name: "grep".to_owned(),
            description: "Search file contents with a regular expression or literal string. Returns matching lines with file paths and line numbers. Paths are relative to the working directory, or absolute outside it. Respects ignore rules and includes hidden files. Output is capped at 100 matches or 50KB; a directory walk examines at most 100000 entries. Context is capped at 10000 lines on each side. Lines longer than 1 MiB are skipped with a notice; shorter output lines are shortened.".to_owned(),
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
            description: "Find files and directories by a glob pattern relative to the search directory. Returned paths are relative to the working directory, or absolute outside it. Respects ignore rules and includes hidden files. Output is capped at 1000 results or 50KB; a directory walk examines at most 100000 entries.".to_owned(),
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
            description: bash_description(crate::runtime::tool_shell::tool_shell()),
            input_schema: json!({"type":"object","properties":{"command":{"type":"string","minLength":1},"desktopSessionId":{"anyOf":[{"type":"string","minLength":1},{"type":"null"}],"description":"Only for launching in an active, launch-enabled computer_use test desktop. Absent or null selects an ordinary shell command."},"timeout":{"type":"number","description":"Optional timeout in seconds; the process group is terminated when it expires. Defaults to no timeout."},"yieldMs":{"type":"integer","minimum":250,"maximum":30000,"description":"Wait before yielding a running session ID. Defaults to 10000 ms (250 to 30000 ms)."},"expectedMs":{"type":"integer","minimum":1000,"maximum":600000,"description":"Schedules one progress check-in after background handoff if the process is still running. The exit is reported automatically regardless; set this only when intermediate progress matters, and never rearm it repeatedly while waiting. Defaults to 600000 ms."},"tty":{"type":"boolean","description":"Allocate a PTY for the command. Defaults to false (separate stdout/stderr pipes)."},"sandboxPermissions":{"type":"string","enum":["use_default","require_escalated"],"description":"use_default uses the current sandbox when active. require_escalated requests execution outside it and requires a non-empty justification and approval or automatic review."},"justification":{"type":"string","description":"Why this command needs extra access. Required for any permissions beyond use_default."},"prefixRule":{"anyOf":[{"type":"array","items":{"type":"string"},"minItems":2,"maxItems":8},{"type":"null"}],"description":"Optional literal executable and subcommand for a session approval. Omit or use null for a resource request."}},"required":["command"],"additionalProperties":false}),
            // Strict sampling requires keys even for mutually exclusive approval options.
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "write_stdin".to_owned(),
            description: "Accesses a bash session by ID. Read output, send exact input with chars, or stop the process group with terminate. Use waitMs for a bounded wait for exit at a check-in. The session reports exits automatically, so checking is optional; use expectedMs only when intermediate progress matters, never repeatedly while waiting. ps lists this session's background shell processes and their status.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "sessionId": {"type": "string", "description": "Session ID returned by bash."},
                    "chars": {"type": "string", "description": "Exact input to send. Empty or omitted reads without writing."},
                    "yieldMs": {"type": "integer", "minimum": 0, "maximum": 300000, "description": "Time to wait for output (capped at 30000 ms). Defaults to 250 ms when sending chars and 1000 ms when reading."},
                    "waitMs": {"type": "integer", "minimum": 0, "maximum": 30000, "description": "Time to wait for process exit. Returns current status and any buffered output when the process exits or this wait expires. Incompatible with non-empty chars, yieldMs, and termination."},
                    "expectedMs": {"type": "integer", "minimum": 1000, "maximum": 600000, "description": "Schedule one progress check-in this many milliseconds after this call returns a still-running watched process. The exit is reported automatically regardless; set this only when intermediate progress matters, and never rearm it repeatedly while waiting. Replaces its previous estimate."},
                    "terminate": {"type": "boolean", "description": "Stops the process group. Incompatible with non-empty chars, positive yieldMs, waitMs, and expectedMs."}
                },
                "required": ["sessionId"],
                "additionalProperties": false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "ps".to_owned(),
            description: "Lists this session's background shell processes started by bash: session ID, status, exit code, elapsed time, working directory, and command. Use write_stdin with a session ID to read output, send input, or stop a running process. Exited processes are retained briefly; use this when you need a session ID you no longer have.".to_owned(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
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
            name: super::APPLY_PATCH_TOOL_NAME.to_owned(),
            description: concat!(
                "Apply a Codex patch to one or more files. Send the complete patch as text in `input`, starting at '*** Begin Patch' and without code fences.\n",
                "*** Begin Patch\n",
                "*** Add File: src/config.rs\n",
                "+pub const TIMEOUT: u64 = 60;\n",
                "*** Update File: src/main.rs\n",
                "@@ fn main\n",
                "-    let timeout = 30;\n",
                "+    let timeout = 60;\n",
                "*** Update File: src/old.rs\n",
                "*** Move to: src/new.rs\n",
                "@@\n",
                "-old\n",
                "+new\n",
                "*** Delete File: src/obsolete.rs\n",
                "*** End Patch\n",
                "Every Add File line starts with '+'. Each Update File hunk lists context lines (leading space), ",
                "removed lines ('-') and added lines ('+'); hunks apply in file order and must match the file exactly. ",
                "'@@ text' is a hint that starts the hunk after the next line containing `text`, and is ignored when no line contains it. ",
                "'*** End of File' requires the hunk to end the file. ",
                "A Move to is written before the old file is removed. Nothing is written unless the whole patch parses and every hunk matches, ",
                "and every path follows the same rules as write and edit."
            ).to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "input": {
                        "type": "string",
                        "description": "The complete patch, from '*** Begin Patch' through '*** End Patch'."
                    }
                },
                "required": ["input"],
                "additionalProperties": false
            }),
            constrained_sampling: Some(ConstrainedSampling::Grammar {
                openai_lark: Some(
                    crate::runtime::apply_patch::OPENAI_LARK_GRAMMAR.to_owned(),
                ),
                openai_regex: None,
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
            description: "A persistent goal continues automatically across turns. Creation and pausing require an explicit user request. A request to pause, stop or wait is one for the pause action, since ending the turn leaves the goal running. A budget requires a user-specified token limit. Completion requires evidence for the full objective and, for budgeted goals, a final usage report. Blocking requires the same impasse on three consecutive goal turns. Only the user can resume, replace or clear an unfinished goal.".to_owned(),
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
            description: "Replaces the full session checklist, including completed and pending steps. It is the plan of work with several steps, so keep it true while you work: mark a step in_progress when it starts and completed once its result is verified, add steps you discover and remove ones no longer needed. Steps that run at the same time, such as those delegated to agents, can all be in_progress. An empty list clears the checklist.".to_owned(),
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
                "Delegates work to child agents and returns results to this session. Each child adds model usage. A configured role supplies instructions, tool access and optional model settings. ",
                "agent and task define one assignment. A tasks batch runs in parallel. A chain passes each result to the next assignment. Each child receives its own task text, which can include shared interface requirements. cwd selects the directory and owns describes expected edit paths. Overlapping writes can conflict. ",
                "Call planner when planning input would help, such as comparing approaches or proposing dependencies and role assignments. Include available roles when asking for assignments. ",
                "Context can be fresh or forked. Explorer and planner read in place by default. Writable built-in roles default to isolated Git worktrees. Direct isolation works in the specified directory. ",
                "Worktree results include the branch and diff for the parent. A completed child's worktree is removed, and its changes wait on a branch until agent_workspaces integrates or discards them. Project-defined roles require confirmation. Child agents cannot spawn agents. ",
                "A launch returns a taskId once registered, while the children continue running. task_get reads progress and results, send_message delivers input and task_stop requests cancellation. Resume continues a saved run from its conversation and worktree.",
            ).to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "agent":{"type":"string","minLength":1,"description":"Configured role name, such as explorer, planner, reviewer, worker or default."},
                    "task":{"type":"string","minLength":1},
                    "resume":{"type":"string","minLength":1,"description":"Reference returned by task_get for a subagent to resume from its conversation and worktree. A completed subagent requires a new task. The dispatch ID resumes the dispatch as a whole."},
                    "tasks":{"type":"array","description":"Concurrent assignments with one shared run ID and inbox.","minItems":1,"maxItems":8,"items":subagent_task},
                    "chain":{"type":"array","description":"Ordered assignments. Each receives the previous output.","minItems":1,"maxItems":8,"items":subagent_task},
                    "cwd":{"type":"string","minLength":1},
                    "isolation":{"type":"string","enum":["direct","worktree"]},
                    "owns":{"type":"array","items":{"type":"string","minLength":1}},
                    "context":{"type":"string","enum":["fresh","fork"],"description":"fresh starts with the assignment. fork also includes the available parent conversation."},
                    "schema":{"type":"object"},
                    "agentScope":{"type":"string","enum":["user","project","both"]},
                    "model":{"type":"string","minLength":1,"description":"Optional configured model selector for a new launch. A resumed run keeps its saved model."}
                },
                "oneOf":[
                    {"required":["agent","task"],"not":{"anyOf":[{"required":["resume"]},{"required":["tasks"]},{"required":["chain"]}]}},
                    {"required":["tasks"],"not":{"anyOf":[{"required":["resume"]},{"required":["agent"]},{"required":["task"]},{"required":["chain"]},{"required":["cwd"]},{"required":["isolation"]},{"required":["owns"]},{"required":["context"]},{"required":["schema"]}]}},
                    {"required":["chain"],"not":{"anyOf":[{"required":["resume"]},{"required":["agent"]},{"required":["task"]},{"required":["tasks"]},{"required":["cwd"]},{"required":["isolation"]},{"required":["owns"]},{"required":["context"]},{"required":["schema"]}]}},
                    {"required":["resume"],"not":{"anyOf":[{"required":["agent"]},{"required":["tasks"]},{"required":["chain"]},{"required":["cwd"]},{"required":["isolation"]},{"required":["owns"]},{"required":["context"]},{"required":["schema"]},{"required":["model"]}]}}
                ],
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "task_list".to_owned(),
            description: "Lists run IDs and status for this session. Per-run progress and results are available by taskId through task_get.".to_owned(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "task_get".to_owned(),
            description: "Returns progress, results and errors for the subagent or batch identified by taskId. The batch lists each subagent's reference. Optional timeoutMs waits briefly for the requested result.".to_owned(),
            input_schema: json!({"type":"object","properties":{"taskId":{"type":"string","minLength":1},"timeoutMs":{"type":"integer","minimum":0,"maximum":30000}},"required":["taskId"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "task_stop".to_owned(),
            description: "Requests cancellation of the subagent or batch identified by taskId.".to_owned(),
            input_schema: json!({"type":"object","properties":{"taskId":{"type":"string","minLength":1}},"required":["taskId"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        send_message_spec(true),
        ToolSpec {
            name: "list_agents".to_owned(),
            description: "Lists the roles configured for this session and their descriptions.".to_owned(),
            input_schema: json!({"type":"object","properties":{"agentScope":{"type":"string","enum":["user","project","both"]}},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "agent_workspaces".to_owned(),
            description: concat!(
                "Lists and settles the changes that subagents delivered from isolated Git worktrees. ",
                "preview shows what a delivery changes and where it conflicts with the current files. integrate merges it into the current files, keeps uncommitted work and does not commit. If a file conflicts, nothing is written unless conflicts is markers. ",
                "discard drops the changes. defer keeps them until the session reopens. After integrate or discard the worktree and its branch are removed, and a patch stays for some days.",
            ).to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "action":{"type":"string","enum":["list","preview","integrate","discard","defer"],"default":"list"},
                    "task":{"type":"string","minLength":1,"description":"taskId or child reference from agent, task_get or list. A batch ID selects all of its children. Required except for list."},
                    "paths":{"type":"array","items":{"type":"string","minLength":1},"minItems":1,"description":"For preview and integrate: only these files, named as preview lists them."},
                    "conflicts":{"type":"string","enum":["fail","markers"],"description":"For integrate: markers writes conflicting files with conflict markers to resolve."},
                    "reason":{"type":"string","minLength":1,"description":"Why the changes are deferred or discarded. Required for defer."}
                },
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "exit_plan_mode".to_owned(),
            description: "Leave plan mode by presenting the complete implementation plan for approval. Only available while plan mode is active. The user can approve and run, approve with automatic workspace edits, keep planning, or reject the plan.".to_owned(),
            input_schema: json!({"type":"object","properties":{"plan":{"type":"string","minLength":1,"description":"The complete plan to execute, including the steps and files involved."}},"required":["plan"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "image_generate".to_owned(),
            description: "Generate one image from text using a configured image provider and save it to a new PNG file. Use only when the user requests image generation. The prompt is sent to the provider and may incur charges. Keep secrets out of prompts. Returns the path and actual dimensions. Use read to inspect the result.".to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "prompt":{"type":"string","minLength":1},
                    "path":{"type":"string","description":"New PNG path, e.g. assets/cover.png. Existing files are never overwritten."},
                    "model":{"type":"string","description":"Image model ID. Omit to use the first available image model."},
                    "size":{"type":"string","description":"Requested dimensions, e.g. 1024x1024, 1536x1024, 1024x1536, or auto."},
                    "quality":{"type":"string","enum":["auto","low","medium","high"]}
                },
                "required":["prompt","path"],"additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "web_fetch".to_owned(),
            description: "Fetch an http(s) URL and return its current bounded text. HTML is converted to plain text, every call requests the URL again, and private or local addresses are refused. Read-only.".to_owned(),
            input_schema: json!({"type":"object","properties":{"url":{"type":"string","minLength":1}},"required":["url"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "web_search".to_owned(),
            description: "Search the web and return titles, URLs, and snippets. The configured external search service receives the query. Secrets and private content are outside its allowed scope.".to_owned(),
            input_schema: json!({"type":"object","properties":{"query":{"type":"string","minLength":1},"limit":{"type":"integer","minimum":1,"maximum":20}},"required":["query"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "team_session_list".to_owned(),
            description: concat!(
                "Lists other registered Team sessions by ID, name, status and workspace without joining. An empty list means no other members here.\n",
                "In the TUI, /new opens an independent session. /team join selects the default Team shared by linked worktrees. /team join <name> selects a named Team across workspaces.",
            ).to_owned(),
            input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_session_create".to_owned(),
            description: concat!(
                "Opens a new independent session that joins the Team this session is in, and returns its ID. The teammate is a session like this one, with its own tools, permissions and agents, and it is saved at once, so /resume lists it.\n",
                "workspace is the directory it works in and defaults to this session's directory. name is how it reads to its teammates. task is delivered as this session's first message to it; without one it waits for work. Use it for work an independent session should own; a child agent is for work this session integrates itself.",
            ).to_owned(),
            input_schema: json!({"type": "object", "properties": {
                "name": {"type": "string", "minLength": 1},
                "workspace": {"type": "string", "minLength": 1},
                "task": {"type": "string", "minLength": 1}
            }, "additionalProperties": false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_create".to_owned(),
            description: concat!(
                "Creates a pending, unowned task on the current Team board. If unjoined, this session joins its workspace Team. Independent sessions can coordinate multiple repositories on a named Team (/team join <name> in the TUI).\n",
                "Each Team has its own board. depends_on lists prerequisite task IDs checked at claim time. Notes in details are not sent to workers. Creating a task does not launch work or isolate a checkout.",
            ).to_owned(),
            input_schema: json!({"type":"object","properties":{"title":{"type":"string","minLength":1},"details":{"type":"string"},"depends_on":{"type":"array","items":{"type":"string"}}},"required":["title"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_update".to_owned(),
            description: concat!(
                "Updates specified fields of a Team task by id. Setting owner to a registered session ID does not check dependencies, notify the owner or start work.\n",
                "The optional dispatch field shares a saved run (taskId or individual child reference). The dispatching session must already own the task before this update. Linking does not change task status.",
            ).to_owned(),
            input_schema: json!({"type":"object","properties":{"id":{"type":"string","minLength":1},"status":{"type":"string","enum":["pending","in_progress","completed","blocked"]},"owner":{"type":"string","minLength":1},"title":{"type":"string","minLength":1},"details":{"type":"string"},"dispatch":{"type":"string","minLength":1}},"required":["id"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_claim".to_owned(),
            description: "Claims a pending, unassigned Team task for this session once its dependencies are complete. The task moves to in_progress without starting execution.".to_owned(),
            input_schema: json!({"type":"object","properties":{"id":{"type":"string","minLength":1}},"required":["id"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "team_task_list".to_owned(),
            description: "Lists Team task IDs, titles, owners, status and dependencies without joining. Members also see linked subagent progress, results and errors.".to_owned(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "workflow".to_owned(),
            description: concat!(
                "Runs dependent implementation stages in JavaScript. A script can pass outputs to later steps, branch on results or join parallel work for shared verification. ",
                "Use `await agent({agent: 'reviewer', task: 'Review the report'})` to wait for a child under its role permissions. `await agent('Review the report')` uses the default role. Set `background: true` in the object to receive a launch receipt. ",
                "A script can call the planner role when it needs a plan or suggestions for how to divide the work. Supply a schema for any structured data the script needs to consume. ",
                "`await parallel(steps.map(step => agent(step)))` takes an array of promises and returns results in input order, using `{status: 'failed', error}` for failures. `await pipeline(items, item => agent(item))` waits for each mapped step before starting the next. ",
                "`phase('Review')` labels progress and `args` holds the supplied input. Use `text(ALL_TOOLS)` to see callable tools and their input schemas. Pass one object to a tool, as in `await tools.read({path: 'report.md'})`, or omit the argument if an empty object is valid. ",
                "Git worktree steps return isolated output for parent integration. Explorer and planner read in place by default. Writable built-in roles use worktrees in Git repositories with a commit, falling back to direct elsewhere. Explicit isolation: 'worktree' requires Git. ",
                "cwd selects a step's directory, including an earlier step's delivered worktree. schema describes structured output. A changed worktree step returning an object includes branch, path, patch, source_snapshot and changed_paths under _worktree. Delivered worktrees are removed when the workflow completes. Their branches keep the changes until agent_workspaces settles them. ",
                "A session can start any number of workflows, one after another or at the same time. When a result leads to more staged or parallel work, start another one for it. ",
                "Start returns a run_id. Queued runs are waiting for a worker. Status reports progress, result collects output, cancel requests cancellation and resume continues saved progress.",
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
            description: crate::runtime::codemode::CODEMODE_DESCRIPTION.to_owned(),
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
            description: "Find tools by name or capability. Translate the user's intent into exact tool names or short English keywords from the catalog. Deferred matches become callable on the next model request.".to_owned(),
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
        ToolSpec {
            name: "tool_call".to_owned(),
            description: "Call a tool returned by an earlier tool_search. Supply both name and arguments, even for a tool with no parameters. Call top-level tools directly.".to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "name":{"type":"string","minLength":1,"description":"Exact tool name from tool_search."},
                    "arguments":{"type":"object","additionalProperties":true,"description":r#"Nest target fields here, e.g. {"name":"web_search","arguments":{"query":"Rust"}}. Use an empty object for no parameters."#}
                },
                "required":["name","arguments"],
                "additionalProperties":false
            }),
            constrained_sampling: None,
            execution_mode: None,
        },
        html_preview::tool_spec(),
    ]
}

/// Tools only the top-level coordinator may call. Messaging and run inspection
/// stay available to children so sibling agents can coordinate.
pub(crate) const PARENT_ONLY_TOOL_NAMES: &[&str] = &[
    "request_permissions",
    "agent",
    "task_stop",
    "agent_workspaces",
    "workflow",
    "subagent",
    "team_session_list",
    "team_session_create",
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
        || normalized.eq_ignore_ascii_case(crate::runtime::agent::persistent::CLOCK_TOOL)
        || normalized.eq_ignore_ascii_case("request_permissions")
        || normalized.eq_ignore_ascii_case(host_coordination::TOOL_NAME)
        || normalized.eq_ignore_ascii_case(crate::runtime::computer_use::TOOL_NAME)
        || crate::protocol::browser_use::canonical_tool_name(normalized)
            == crate::protocol::browser_use::TOOL_NAME
        || matches!(
            lower.as_str(),
            "glob" | "process" | "subagent" | "history" | "workflow_directory"
        )
        || lower == super::INTEGRATE_APPROVAL_NAME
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
