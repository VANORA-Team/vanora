# Subagents

Vanora discovers Markdown subagent definitions from the user and project
directories. The `subagent` tool can list definitions, inspect retained
workspaces, run work synchronously, or start a background invocation.

## Background tasks

Use `{"action":"start", ...}` to run a single, parallel, or chained invocation
in the background. The returned `taskId` is used with `status`, `wait`,
`cancel`, `result`, and `message`. At most eight background invocations run at
once, and up to 64 task records are retained. The task continues when `wait`
times out; cancelling a wait only stops waiting.

## Sending messages to a running task

Use `{"action":"message","taskId":"...","message":"..."}` to add input to a
running background task. The optional `mode` is `steer` (the default) or
`follow_up`:

- `steer` input is queued and drained at the child run's next turn boundary,
after the current assistant/tool turn and before the next model request. It
does not abort an in-flight provider request.
- `follow_up` input is queued and drained when the child would otherwise stop,
so it starts another turn instead of completing the task.

Delivery uses the same queue semantics as a session's `AgentQueueHandle`. The
input joins the child agent's conversation, so it stays inside the task's
isolated worktree and permission context and cannot change the child's tool
allowlist. Messages are in-memory only: they are not written to the task store
and do not survive a restart. A task that is cancelling, already finished, or
restored as `interrupted` returns `interrupted`/`not-running` instead of
accepting the message; an unknown `taskId` is an error. Cancelling a task
discards its pending messages. Parallel invocations share one task inbox, so
whichever child run reaches a boundary first consumes the queued input;
chained invocations deliver it to the currently running child.

Each background task record includes its ID, invocation kind (`single`,
`parallel`, or `chain`), status, requested agents and prompts, optional working
directories, parent session ID when available, start/end timestamps, and a
truncated result or error summary. Worktree branch/path and delivery details
continue to live in the managed `subagent-worktrees` delivery manifest.

## Persistence and interruption

Task metadata is written atomically to
`<workspace>/.vanora/subagents/tasks.json`. The file is bounded to the same 64
records; when it grows, the oldest terminal records are pruned. Persisted
prompts and results are capped at 4,000 characters each.

On startup the task store is loaded into the new session. A task persisted as
`running` or `cancelling` is restored as `interrupted`: `status` and `result`
show the retained metadata and an explanatory error, but the task is not
resumed, and its process and workspace work are not restarted. Terminal
records (`completed`, `failed`, `cancelled`, and `interrupted`) are restored as
is.

A malformed or unreadable store is ignored with a warning rather than blocking
the session. Writes are best effort: a persistence failure emits a warning and
does not prevent the background job from running.

## Task options

Each task in `tasks` or `chain` accepts `owns` and `context`.

- `owns` lists repository-relative paths or prefixes the lane expects to change.
  Overlapping values produce a warning; they do not block the run.
- `context: "fork"` starts the child from the parent conversation instead of a
  fresh context. The default is `fresh`. Forked children still cannot start
  subagents.

Ignored files can be copied into a child worktree by listing them in
`.worktreeinclude` at the repository root. At most eight child agents run at
once across a session; a new run that would exceed the cap fails before its
worktree is created.

`subagent({action:"list"})` reports built-in roles. `/tasks` in the TUI lists
live and finished runs with their agents, models, and status.
A definition may set `isolation: none` to run without a worktree. This is only
accepted when `tools` is a non-empty read-only list (`read`, `grep`, `find`,
`ls`, `lsp`, `lsp_diagnostics`). The default is `isolation: worktree`.

`schema` on a task is a JSON Schema object. The child is told to return only
JSON matching it, and the runtime rejects the task when the final response is
not valid JSON or misses the schema's required fields/types.

`subagents.notifyParent` (default `false`) queues a short completion notice into
the parent session when a background run settles. It is delivered at the next
turn boundary; it does not start a turn by itself.
