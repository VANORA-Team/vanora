# Subagents

Vanora discovers TOML subagent definitions from `~/.vanora/agents/*.toml` and
`<workspace>/.vanora/agents/*.toml`. Project definitions override user
definitions with the same name, and both override the built-in roles
`default`, `worker`, `explorer`, and `reviewer`.

The model sees flat tools: `agent` starts a run, `task_list`, `task_get`,
`task_stop`, and `send_message` manage task IDs, `list_agents` lists roles, and
`agent_workspaces` lists retained worktrees. `agent` takes a single task, a
parallel `tasks` array, or a ordered `chain`; each task names an `agent` and a
`task`.

## Definitions

A definition is a TOML file:

```toml
name = "reviewer"
description = "Review a change for correctness"
tools = ["read", "grep", "find", "ls"]
disallowed_tools = ["bash"]
model = "provider/model"
model_reasoning_effort = "high"
permission_mode = "read-only"
max_turns = 12
isolation = "worktree"

developer_instructions = """
Read the diff and report defects. Do not edit files.
"""
```

`name` and `description` are required. `tools` is the allowlist; an empty list
inherits every tool the parent may use. `disallowed_tools` is removed after the
allowlist is resolved. `isolation` is `worktree` (default) or `none`; `none` is
accepted only when `tools` is a non-empty read-only list (`read`, `grep`,
`find`, `ls`, `lsp`, `lsp_diagnostics`, `web_fetch`, `web_search`).
`permission_mode` is `default`, `accept-edits`, `plan`, or `read-only`.

Child agents cannot invoke orchestration tools (`agent`, task tools,
`workflow`, `list_agents`, `agent_workspaces`); a definition that names one is
rejected. `codemode` can be granted, but its script manifest also excludes
orchestration tools. Fork mode does not lift this restriction.

## Permissions

A child inherits the parent session's permission axes (sandbox mode, approval
policy, and the automatic-review flag) and its permission rules. The child's
own command executor decides whether its commands are really confined: a
sandboxed parent hands each child an isolated sandbox, while an unconfined
parent (full access, or a sandbox that failed to start) gives the child
unconfined commands. The child's permissions instructions report what that
executor actually enforces.

## Coordinating multiple tasks

Several independent deliverables can start together in one `agent` `tasks`
batch. If the user adds an independent task while work is running, start a
separate lane and keep the existing work active. Give each lane a deliverable,
verification criteria, and disjoint ownership for edits. Use `chain` for simple
ordered handoffs, or `workflow` when parallel stages feed a later stage.

Use Team tasks when active independent sessions need to share ownership,
dependencies, and updates over multiple turns. The top-level agent advances independent work while delegated tasks run,
then reviews and integrates their results when the work needs them.

## Team sessions

`team_session_list` shows independent sessions registered in the shared Team
mailbox. Use their session IDs with `send_message` and its `session` field.
Both Team messages and subagent messages default to `steer`. Set `follow_up`
when the target should finish its current work first. A Team message waits in
the mailbox until the target can process another turn.

Team sessions stay registered while running and remain discoverable for five
minutes after their last refresh. `list_agents` lists subagent definitions.
`agent_workspaces` lists their worktrees.

## Background tasks

`agent` returns a `task_id` for background work. At most eight background
invocations run at once, and up to 64 task records are retained. Use
`task_list` to enumerate records, `task_get` for one record, and `task_stop` to
cancel. A stopped task keeps its record and releases its worktree according to
the retention policy.

Live parent sessions receive a completion notification for background tasks
started from the agent loop. Continue independent work while the task runs and
use `task_get` to collect its result after the notification arrives.

Each record includes its ID, invocation kind (`single`, `parallel`, or
`chain`), status, requested agents and tasks, optional working directories,
parent session ID when available, start/end timestamps, and a truncated result
or error summary. Worktree branch/path and delivery details live in the managed
`subagent-worktrees` delivery manifest.

Task metadata is written atomically to
`<workspace>/.vanora/subagents/tasks.json`. The file is bounded to 64 records;
the oldest terminal records are pruned first. Persisted tasks and results are
capped at 4,000 characters each.

On startup the store is loaded into the new session. A task persisted as
`running` or `cancelling` is restored as `interrupted`: `task_get` returns the
retained metadata and an explanatory error, but the task is not resumed. A
malformed store is ignored with a warning; persistence failures do not stop the
background job.

## Messages

`send_message` adds input to a running task. `mode` is `steer` (the default) or
`follow_up`:

- `steer` input is queued and drained at the child's next turn boundary, after
the current assistant/tool turn and before the next model request. It does not
abort an in-flight provider request.
- `follow_up` input is queued and drained when the child would otherwise stop,
so it starts another turn.

Delivery uses the session queue semantics and stays inside the task's worktree
and permission context; it cannot change the child's tool allowlist. Messages
are in-memory only and do not survive a restart. A cancelling, finished, or
restored task returns `not-running`; an unknown task ID is an error. Stopping a
task discards its pending messages. Parallel runs share one inbox, so whichever
child reaches a boundary first consumes queued input.

## Task options

Each task in `tasks` or `chain` accepts `owns` and `context`.

- `owns` lists repository-relative paths or prefixes the lane expects to change.
  Overlapping values produce a warning; they do not block the run.
- `context: "fork"` starts the child from the parent conversation instead of a
  fresh context. The default is `fresh`.

Ignored files can be copied into a child worktree by listing them in
`.worktreeinclude` at the repository root. At most eight child agents run at
once across a session; a new run that would exceed the cap fails before its
worktree is created.

`schema` on a task is a JSON Schema object. The child is told to return only
JSON matching it, and the runtime rejects the task when the final response is
not valid JSON or misses the schema's required fields/types.

`subagents.notifyParent` (default `false`) queues a short completion notice into
the parent session when a background run settles. It is delivered at the next
turn boundary; it does not start a turn by itself.

In the TUI sidebar, `Ctrl-B` focuses the run list, `Up`/`Down` select a run,
`Enter` previews its output, and `s` steers a running run: type the message in
the prompt and submit it. `Esc` cancels the selection or the steer draft.

## Workflow and web tools

`workflow` runs a JavaScript orchestration script with `agent`, `parallel`,
`pipeline`, `phase`, and the read-only tools; it cannot edit files, run shell
commands, or fetch arbitrary URLs outside `web_fetch`/`web_search`. Scripts
receive `args`. The script `agent()` helper waits for the child result so
`parallel` and `pipeline` can compose it; the top-level `agent` tool still
starts background runs by default. Runs appear in `/workflows` and use the
same cell registry as codemode.

`web_fetch` fetches an HTTP(S) URL without a system proxy. It checks the addresses
used for each connection, including after redirects, and rejects localhost and
private or link-local addresses. It limits the response to 2 MiB and converts
HTML to text.
`web_search` posts `{"query", "limit"}` to `VANORA_SEARCH_URL` and reads
`{"results":[{"title","url","snippet"}]}`; `VANORA_SEARCH_API_KEY` is sent as a
bearer token. Without `VANORA_SEARCH_URL`, `web_search` reports that the
backend is not configured.
