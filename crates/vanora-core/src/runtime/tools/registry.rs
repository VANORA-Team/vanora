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
        "independently assess a proposed tool action or inspect recent reviews",
    ),
    (
        "ls",
        "list entries in a single directory (prefer over bash ls)",
    ),
    (
        "lsp",
        "semantic symbol navigation: definitions, references, hover, and symbols",
    ),
    (
        "lsp_diagnostics",
        "compiler and language-server diagnostics for specific files",
    ),
    (
        "todo",
        "multi-step session checklist that survives compaction",
    ),
    ("goal", "persistent user-requested objective across turns"),
    (
        "ask",
        "structured questions to the user for genuine ambiguities or decisions",
    ),
    (
        "agent",
        "delegate any task, parallel tasks batch, or chain to general-purpose or role subagents with explicit isolation (direct or worktree)",
    ),
    (
        "list_agents",
        "list available subagent roles and descriptions",
    ),
    (
        "agent_workspaces",
        "preview, integrate, discard, or defer isolated subagent Git worktree changes",
    ),
    (
        "workflow",
        "custom JS orchestration for dependent implementation stages, parallel branches, retries, and shared verification",
    ),
    (
        "send_message",
        "steer or follow up with a running or resumable subagent (or Team member)",
    ),
    (
        "task_get",
        "inspect progress, results, or errors for a subagent or batch by taskId",
    ),
    ("task_stop", "cancel a running subagent or batch by taskId"),
    (
        "task_list",
        "list subagent run IDs and statuses for this session",
    ),
    (
        "team_task_create",
        "shared board for task ownership, dependencies and handoffs across independent sessions and repositories",
    ),
    (
        "team_task_update",
        "update Team task fields, assign owner, or link a saved dispatch run",
    ),
    (
        "team_task_claim",
        "claims an unassigned Team task for this session once prerequisites are complete",
    ),
    (
        "team_task_list",
        "list Team board tasks, owners, status, and dependencies",
    ),
    (
        "team_session_list",
        "registered teammates, their workspaces, availability and how sessions join",
    ),
    (
        "team_session_create",
        "open a new independent teammate session in this session's team (spawn teammates)",
    ),
    (
        "codemode",
        "scripted JS to batch, filter, or aggregate 3+ structured tool calls in one round-trip",
    ),
    (
        "session_search",
        "recover prior conversation context in this session or across saved sessions",
    ),
    (
        "image_generate",
        "generate an image from text with a configured image provider and save a PNG",
    ),
    ("web_search", "find current public information on the web"),
    (
        "web_fetch",
        "read a known public http(s) URL as bounded text",
    ),
    (
        "create_preview",
        "interactive HTML previews for comparing UI designs, layouts, and before/after changes",
    ),
    (
        crate::protocol::browser_use::TOOL_NAME,
        "inspect or test a live web UI in the managed browser",
    ),
    (
        "computer_use",
        "observe and operate an authorized graphical desktop",
    ),
    (
        "host_tasks",
        "discover, select, and delegate tasks to configured remote Hosts",
    ),
];

pub(crate) fn send_message_spec(team: bool) -> ToolSpec {
    let mut description = String::from(
        "Sends follow-up instructions or steers a running or resumable child run by taskId mid-flight; prefer steering or continuing an existing subagent over spawning a duplicate. Default steer mode redirects at a turn boundary. follow_up can start another turn. A batch shares an inbox. A child reference targets one recipient.",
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
        "{} Use for builds, tests, git, package managers, and commands without a dedicated tool — not for reading, searching, or editing files (use read, grep, find, ls, edit, apply_patch, write). For ordinary workspace calls, pass just `command`. Omitted permissions default to `use_default`. If the user, a reviewer, or host policy refuses an operation, stop attempting it while that refusal is in force. It waits up to `yieldMs` for the command to finish, and returns a session ID when the command is still running. A backgrounded command reports its exit automatically when background delivery is enabled; end the turn after handing off unless you have independent work. `expectedMs` optionally schedules one progress check-in after handoff — set it only when intermediate output matters, never repeatedly. Use write_stdin with the session ID to collect output, send input or stop the process group. ps lists this session's background shell processes and their status. A PTY supports terminal-oriented programs, while the default uses separate pipes. timeout is optional and measured in seconds; the process group is terminated when it expires. Output is limited to the last 2000 lines or 50KB; when a completed command's output is truncated, the complete output is saved in a temporary file and its path is returned.",
        shell.bash_tool_summary()
    )
}

pub(crate) fn definitions() -> Vec<ToolSpec> {
    let max_subagent_tasks = crate::runtime::subagent_runtime::MAX_SUBAGENT_TASKS;
    let subagent_task = json!({
        "type":"object",
        "properties":{
            "agent":{"type":"string","minLength":1,"description":"Required role from the available subagent roles (`general`, `explorer`, `planner`, `reviewer`, `worker`, or a custom role). All roles are peers—match the role to the delegation intent: choose `general` (all-capable superset with full parent tools) for autonomous end-to-end objectives or multi-capability work; choose a built-in specialist (`explorer`, `planner`, `reviewer`, `worker`) for a single stage benefiting from its tool guardrail, SOP, or role model; choose a custom role when the assignment matches its preset workflow or capabilities."},
            "task":{"type":"string","minLength":1},
            "cwd":{"type":"string","minLength":1},
            "isolation":{"type":"string","enum":["direct","worktree"],"description":"Required working-tree decision for this task: `direct` operates in place in cwd/workspace (for reads, non-conflicting edits, builds, packaging, tests, or non-Git folders); `worktree` creates an isolated Git worktree branch for concurrent conflicting edits."},
            "owns":{"type":"array","items":{"type":"string","minLength":1}},
            "context":{"type":"string","enum":["fresh","fork"],"description":"fresh starts with the assignment. fork also includes the available parent conversation."},
            "schema":{"type":"object"},
            "model":{"type":"string","minLength":1,"description":"Optional configured model selector for this task. Overrides role and session defaults."}
        },
        "required":["agent","task","isolation"],
        "additionalProperties":false
    });
    vec![
        ToolSpec {
            name: crate::runtime::action_review::TOOL_NAME.to_owned(),
            description: "Independently assesses a proposed tool action for risk or policy compliance without executing it. Without `tool` or `arguments`, lists recent reviews.".to_owned(),
            input_schema: json!({"type":"object","properties":{"tool":{"type":"string"},"arguments":{"type":"object","additionalProperties":true}},"additionalProperties":false}),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema { strict: StrictSampling::Prefer }),
            execution_mode: None,
        },
        ToolSpec {
            name: "read".to_owned(),
            description: "Read a text file or image (jpg, png, gif, webp, bmp). Prefer this over bash (cat, head, tail, sed). Reading an existing file in this session is required before edit, apply_patch, or overwriting it with write. Images are sent as attachments. Text output is truncated to 2000 lines or 50KB (whichever is hit first); use offset and limit for targeted slices of large files, and read the full file before overwriting it whole with write. Paths are subject to the current file access policy.".to_owned(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string","description":"Path to the file to read (relative or absolute)."},"offset":{"type":"number","description":"Line number to start reading from (1-indexed)."},"limit":{"type":"number","description":"Maximum number of lines to read."}},"required":["path"],"additionalProperties":false}),
            constrained_sampling: Some(ConstrainedSampling::JsonSchema {
                strict: StrictSampling::Prefer,
            }),
            execution_mode: None,
        },
        ToolSpec {
            name: "grep".to_owned(),
            description: "Search file contents with a regular expression or literal string. Prefer this over bash (grep, rg). Returns matching lines with file paths and line numbers. Paths are relative to the working directory, or absolute outside it. Respects ignore rules and includes hidden files. Output is capped at 100 matches or 50KB; a directory walk examines at most 100000 entries. Context is capped at 10000 lines on each side. Lines longer than 1 MiB are skipped with a notice; shorter output lines are shortened.".to_owned(),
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
            description: "Find files and directories by glob pattern relative to the search directory. Prefer this over bash (find, fd); use ls for a single directory listing. Returned paths are relative to the working directory, or absolute outside it. Respects ignore rules and includes hidden files. Output is capped at 1000 results or 50KB; a directory walk examines at most 100000 entries.".to_owned(),
            input_schema: json!({"type":"object","properties":{"pattern":{"type":"string","description":"Glob pattern relative to the search directory, e.g. 'src/**/*.ts'. Without '/', e.g. '*.ts', it matches file names at any depth."},"path":{"type":"string","description":"Directory to search in (default: current directory)."},"limit":{"type":"number","description":"Maximum number of results (default: 1000)."}},"required":["pattern"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "ls".to_owned(),
            description: "List entries in a single directory in case-insensitive alphabetical order. Prefer this over bash (ls); use find for recursive glob discovery. Includes dotfiles and marks directories with a trailing slash. Output is capped at 500 entries or 50KB; metadata is read only for the entries that will be shown.".to_owned(),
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
            description: "Accesses a bash session by ID. `chars` sends exact input, including any newline; empty or omitted `chars` reads newly produced output once without writing. Use `waitMs` for a bounded wait for exit at a check-in, or `expectedMs` to schedule the next check-in if the process is still running. Background commands notify automatically when they exit, so continue independent work or end the turn instead of busy-polling. `terminate` stops the process group.".to_owned(),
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
            description: "Query a language server for semantic code intelligence: definition, references, hover, document symbols, or workspace symbols. Prefer over text grep for symbol navigation and type queries. `path` selects the language server by file extension and must stay inside the workspace. `line` and `character` are 1-based; `character` counts Unicode characters, not bytes. Definitions and references return at most `limit` locations (default 100). `workspace_symbols` searches every file handled by that server and needs `query`. Servers come from ~/.vanora/lsp.json; built-in presets cover Rust, C/C++, TypeScript/JavaScript, Python, Go, and Lua. Read-only: never edits files.".to_owned(),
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
            description: "Report compiler and language-server diagnostics for one file (`path`) or up to 50 files (`paths`). Prefer over grep for type and syntax errors; use targeted builds/tests for full project verification. Uses pull diagnostics when the server supports them, otherwise waits for published diagnostics; the first call can take as long as the server needs to start. `severity` is errors, warnings (errors and warnings), or all. Runs only when called; edits do not trigger it automatically.".to_owned(),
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
            description: "Edit an existing file using one or more exact, unique text replacements; prefer over rewriting whole files with write. Read the target file first in this session. Each replacement is matched against the original file and replacements must not overlap. Unrelated changes elsewhere on disk apply silently; an error is returned with guidance only if oldText no longer matches. Paths are subject to the current file access policy.".to_owned(),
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
                "Apply a Codex patch atomically to one or more files. Prefer over chained edit calls for multi-hunk, multi-file edits, renames, or deletes. Read existing target files first in this session. Send the complete patch as text in `input`, starting at '*** Begin Patch' and without code fences.\n",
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
            description: "Create a new text file or overwrite an existing one. Prefer edit or apply_patch for modifying existing files. Overwriting an existing file requires having read the full file first in this session, and fails if the file changed on disk since that read. Relative paths are resolved from the working directory. Automatically creates missing parent directories. Paths are subject to the current file access policy.".to_owned(),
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
            description: "Manages a persistent, long-horizon user-requested objective that continues automatically across turns (promoted directly when active, otherwise discoverable via tool_search). Creation and pausing require an explicit user request. A request to pause, stop, or wait is one for the pause action, since ending the turn leaves the goal running. A budget requires a user-specified token limit. Completion requires evidence for the full objective and, for budgeted goals, a final usage report. Blocking requires the same impasse on three consecutive goal turns. Only the user can resume, replace, or clear an unfinished goal.".to_owned(),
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
            description: "Replaces the full session checklist, including completed and pending steps. Use for multi-step tasks so progress survives compaction; skip for trivial 1-2 step tasks. Mark a step in_progress when it starts and completed once its result is verified, add steps you discover, and remove obsolete ones. Concurrent steps, such as delegated agents, may all be in_progress. An empty list clears the checklist.".to_owned(),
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
                "Delegates session-owned work—investigation, coding, builds, packaging, testing, scripts, background processes, research, verification, or any arbitrary task—to child agents and returns results to this session. ",
                "Choose the right coordination layer: use codemode to batch deterministic tool calls without LLM subagents; use agent for direct single-task, flat parallel `tasks`, or linear `chain` delegation integrated by this session; use workflow when multi-stage subagent pipelines need JS control flow (conditionals, loops, retries, structured `schema` handoffs) without round-tripping through this context; use team_* when work belongs to independent peer sessions (including across repositories) tracked on a shared task board. ",
                "Every task requires `agent` (a peer role from the available subagent roles) and `isolation` (`\"direct\"` or `\"worktree\"`). All available roles are peers with no hierarchy: choose `general` (the all-capable superset inheriting full parent tools) for autonomous end-to-end objectives, builds/packaging, runtime or external-tool operations, or multi-stage closures; choose a built-in specialist (`explorer`, `planner`, `reviewer`, `worker`) for a focused single stage benefiting from tool/read-only guardrails, domain SOP, or a role-configured model; choose a user/project custom role when the assignment specifically matches its preset workflow or capabilities. Optional `model` overrides role and session defaults. ",
                "There is no default isolation, so explicitly decide for each task: pass `\"direct\"` to work in place in `cwd`/workspace (including non-Git directories and keeping build/package outputs on disk, using `owns` for disjoint file boundaries), or pass `\"worktree\"` to isolate concurrent conflicting edits in a separate Git worktree branch (settled afterward via `agent_workspaces`). ",
                "`task` defines one assignment, `tasks` runs N assignments in parallel (shared run ID and inbox), and `chain` passes each output to the next step. Context can be `fresh` or `fork`. Call `planner` when task breakdown helps. Project-defined roles require confirmation. Child agents cannot spawn subagents. ",
                "A launch returns `taskId` immediately while children run in the background with automatic completion notification — continue independent work or end the turn instead of polling `task_get`. `send_message` steers or follows up mid-flight (prefer over spawning duplicates), `task_stop` cancels, and `resume` continues a saved run.",
            ).to_owned(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "agent":{"type":"string","minLength":1,"description":"Required role from the available subagent roles (`general`, `explorer`, `planner`, `reviewer`, `worker`, or a custom role). All roles are peers—match the role to the delegation intent: choose `general` (all-capable superset with full parent tools) for autonomous end-to-end objectives or multi-capability work; choose a built-in specialist (`explorer`, `planner`, `reviewer`, `worker`) for a single stage benefiting from its tool guardrail, SOP, or role model; choose a custom role when the assignment matches its preset workflow or capabilities."},
                    "task":{"type":"string","minLength":1},
                    "resume":{"type":"string","minLength":1,"description":"Reference returned by task_get for a subagent to resume from its conversation and worktree. A completed subagent requires a new task. The dispatch ID resumes the dispatch as a whole."},
                    "tasks":{"type":"array","description":"Concurrent assignments with one shared run ID and inbox.","minItems":1,"maxItems":max_subagent_tasks,"items":subagent_task},
                    "chain":{"type":"array","description":"Ordered assignments. Each receives the previous output.","minItems":1,"maxItems":max_subagent_tasks,"items":subagent_task},
                    "cwd":{"type":"string","minLength":1},
                    "isolation":{"type":"string","enum":["direct","worktree"],"description":"Required working-tree decision for this task: `direct` operates in place in cwd/workspace (for reads, non-conflicting edits, builds, packaging, tests, or non-Git folders); `worktree` creates an isolated Git worktree branch for concurrent conflicting edits."},
                    "owns":{"type":"array","items":{"type":"string","minLength":1}},
                    "context":{"type":"string","enum":["fresh","fork"],"description":"fresh starts with the assignment. fork also includes the available parent conversation."},
                    "schema":{"type":"object"},
                    "agentScope":{"type":"string","enum":["user","project","both"]},
                    "model":{"type":"string","minLength":1,"description":"Optional configured model selector for a new launch. A resumed run keeps its saved model."}
                },
                "oneOf":[
                    {"required":["agent","task","isolation"],"not":{"anyOf":[{"required":["resume"]},{"required":["tasks"]},{"required":["chain"]}]}},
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
            description: "Lists subagent run IDs and statuses for this session. Use task_get for progress and results of a specific run.".to_owned(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "task_get".to_owned(),
            description: "Reads progress, results, and errors for the subagent or batch identified by taskId (batches list each child's reference). Watched background runs notify automatically on completion, so do not loop-poll task_get; call it when needed or after notification. Optional timeoutMs waits briefly.".to_owned(),
            input_schema: json!({"type":"object","properties":{"taskId":{"type":"string","minLength":1},"timeoutMs":{"type":"integer","minimum":0,"maximum":30000}},"required":["taskId"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "task_stop".to_owned(),
            description: "Requests cancellation of the running subagent or batch identified by taskId.".to_owned(),
            input_schema: json!({"type":"object","properties":{"taskId":{"type":"string","minLength":1}},"required":["taskId"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        send_message_spec(true),
        ToolSpec {
            name: "list_agents".to_owned(),
            description: "Lists configured subagent roles and descriptions for this session so you can pick the right role for agent or workflow.".to_owned(),
            input_schema: json!({"type":"object","properties":{"agentScope":{"type":"string","enum":["user","project","both"]}},"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: Some(crate::runtime::ToolExecutionMode::Sequential),
        },
        ToolSpec {
            name: "agent_workspaces".to_owned(),
            description: concat!(
                "Inspect, diff, integrate, discard, or defer changes delivered by subagents from isolated Git worktrees after parallel editing runs finish. ",
                "list shows pending deliveries. preview shows what a delivery changes and any conflicts with current files. integrate merges changes into current files, keeps uncommitted work, and does not commit; if a file conflicts, nothing is written unless conflicts is markers. ",
                "discard drops the changes. defer keeps them until the session reopens. After integrate or discard, the worktree and branch are removed while a patch stays for some days.",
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
            name: "image_generate".to_owned(),
            description: "Generate one image from text using a configured image provider and save it to a new PNG file. Use only when the user requests image generation. The prompt is sent to the provider and may incur charges; keep secrets out of prompts. Returns the path and actual dimensions; use read to inspect the result.".to_owned(),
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
            description: "Fetch a known public http(s) URL and return its bounded text (read-only). Use web_search to discover URLs. HTML is converted to plain text, every call requests the URL again, and private or local addresses are refused.".to_owned(),
            input_schema: json!({"type":"object","properties":{"url":{"type":"string","minLength":1}},"required":["url"],"additionalProperties":false}),
            constrained_sampling: None,
            execution_mode: None,
        },
        ToolSpec {
            name: "web_search".to_owned(),
            description: "Search the web for current public information and return titles, URLs, and snippets. Use web_fetch to read a known URL. The configured external search service receives the query; keep secrets and private content out of queries.".to_owned(),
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
                "Runs custom multi-step JavaScript orchestration (await, Promise.all, loops, conditionals, retries, fan-out/fan-in) to automate dependent implementation stages, parallel branches, and shared verification. Use agent for single or flat parallel task batches, and codemode for batching deterministic tool calls without subagent reasoning. ",
                "Use `await agent({task: 'Build and verify package', isolation: 'direct'})` for a full-capability general-purpose subagent, or add `agent: 'reviewer'` for role-scoped permissions. Set `background: true` to receive a launch receipt. ",
                "Call the planner role when planning or partitioning helps. Supply a schema for any structured data the script consumes. ",
                "`await parallel(steps.map(step => agent(step)))` runs promises concurrently and returns results in input order (`{status: 'failed', error}` on failure). `await pipeline(items, item => agent(item))` waits for each mapped step before starting the next. ",
                "`phase('Review')` labels progress and `args` holds supplied input. Use `text(ALL_TOOLS)` to see callable tools and their input schemas. Pass one object to a tool, as in `await tools.read({path: 'report.md'})`, or omit the argument when an empty object is valid. ",
                "`isolation` (`'direct'` or `'worktree'`) is required on every `agent({...})` step: choose `'direct'` for in-place reads, builds, packaging, tests, non-Git directories, or disjoint edits, and `'worktree'` (requires a Git repository with a commit) with `owns` boundaries when isolating concurrent conflicting edits onto branches. ",
                "cwd selects a step's directory, including an earlier step's delivered worktree. schema describes structured output. A changed worktree step returning an object includes branch, path, patch, source_snapshot, and changed_paths under _worktree. Delivered worktrees are removed when the workflow completes; branches keep changes until agent_workspaces settles them. ",
                "Re-entrant: a session can start any number of workflows, sequentially or concurrently. Start another workflow whenever later stages need orchestration. ",
                "Start returns a run_id and runs with automatic completion notification — continue independent work or end the turn instead of loop-polling status/result. Queued runs are waiting for a worker. status reports progress, result collects output, cancel requests cancellation, and resume continues saved progress.",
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
            description: "Find deferred tools by exact name, select:name1,name2, or short English keywords. Deferred matches become callable on the next model request.".to_owned(),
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
            description: "Invoke a deferred tool returned by an earlier tool_search. Supply both name and arguments (use {} for tools with no parameters). Call direct tools directly.".to_owned(),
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
            && !is_mcp_resource_tool(name)
            && !name.starts_with("mcp__")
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
            && !is_mcp_resource_tool(name)
            && !name.starts_with("mcp__")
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
