# Agent goals and TODOs

Vanora keeps the session's overall objective separate from its actionable
checklist. The model can update both through built-in tools, and the runtime
persists changes with the session so they survive a restart and resume.

## Goal

Create a persistent goal when the user explicitly requests one. The `goal` tool
tracks one objective attached to the conversation.
Define the outcome and, when available, its success condition, verification
surface, and constraints:

```json
{"action":"set","title":"Implement the provider retry policy","description":"Preserve streaming behavior and retry-after handling.","success_criteria":"Transient failures retry within the configured limit.","verification":"Provider adapter tests and a recorded HTTP retry trace.","constraints":"Do not retry non-idempotent tool effects.","token_budget":200000}
{"action":"update","progress":"Request classification is implemented; retry handling remains."}
{"action":"get"}
{"action":"complete","summary":"Retry policy is implemented and reviewed.","evidence":"The adapter tests pass and the retry trace shows the configured Retry-After delay."}
```

The goal is session-scoped and persists across resume. Lifecycle states are
`active`, `paused`, `blocked`, `usage_limited`, `budget_limited`, and
`completed`. The runtime continues an `active` goal automatically: when a run
settles with no queued user input, it starts another turn from the current
transcript. Plan mode suppresses automatic continuation, and interrupting a run
that belongs to a goal pauses the goal until the user resumes it. That turn is a hidden developer message, not a user message, so it
does not appear in the transcript; it carries the objective, the completion
audit, the blocked audit, and the current token budget.

While a goal is active, every request's system prompt carries the objective,
success criteria, verification surface, constraints, and current progress.
The runtime accounts for elapsed time and token usage. Cached input reads are
excluded from the goal budget.

The model can set, update, read, complete, block, and pause a goal:

- `complete` requires an evidence statement and marks an unfinished goal
  `completed`, including goals that are paused, blocked, or limited.
- `block` requires the same blocking condition to repeat for at least three
  consecutive goal turns. A resumed blocked goal starts a fresh audit.
- `pause` is only for an explicit user request.
- `resume` and `clear` are user decisions; the goal tool rejects them.

If configured, `maxGoalTokenBudget` supplies the default token budget and caps
explicit budgets. Without it, a new goal can have an unlimited budget. When
usage reaches the budget the runtime publishes
`budget_limited`, appends a wrap-up instruction, and stops automatic
continuation. Resuming preserves both the budget and the recorded usage. To
continue a budget-limited goal, the session owner can raise its budget above
recorded usage through RPC, for example
`{"type":"set_goal","input":{"action":"edit","token_budget":200000}}`.

`automatic_turn_limit` caps runtime-started turns, including the first turn
started by setting a goal. Three consecutive empty automatic turns also block
the goal. Text, reasoning, and tool calls count as activity. Three turns with
failed CodeMode executions and no intervening successful tool also block it.
Resuming a stopped goal starts a fresh audit. An ordinary user turn does not
consume the automatic turn cap.

Provider failures follow the session's retry policy. A terminal usage or billing
error sets `usage_limited`, including when the same turn exhausts the goal's
token budget. Other terminal provider errors stop an active goal as `blocked`.
An automatic goal that cannot start also becomes `blocked`, for example when
the session needs a model selection.
Interrupting an active goal pauses it. In each case the user controls when work
resumes. An explicit `/goal resume` on an already active goal is safe.

## TODO checklist

Use the `todo` tool to track concrete steps under the broader goal:

```json
{"action":"add","title":"Map provider retry headers"}
{"action":"add","title":"Handle retry delay","details":"Respect Retry-After and cancellation."}
{"action":"list"}
{"action":"update","id":2,"status":"in_progress"}
{"action":"update","id":2,"status":"completed"}
{"action":"remove","id":1}
{"action":"clear"}
```

Each item has a stable session-local ID, optional details, and one of `pending`,
`in_progress`, `completed`, or `blocked` statuses. `get_state` returns the
current list under `todos`; the tool's result is also visible in the assistant
transcript. The TUI displays the state but does not provide direct checklist
editing controls.

The TUI shows a compact goal/TODO status line; `Alt+O` toggles the detailed
goal and plan view. `/todos` opens the read-only checklist panel; it scrolls
with `↑/↓`/`PgUp`/`PgDn` and closes with `Esc` or `Ctrl+C`.

While the agent works, the TUI's working row counts the model turns since your
last message, for example `turn 3 since your message`. A turn is one model
response, with the tool calls it makes. The runtime numbers turns per pass, so
its own count starts again at 1 with each automatic goal continuation; the
working row keeps counting through those passes, and starts again when you send
a message (a prompt or a steer) or when the run ends. It is not the goal's
automatic-turn count, which tracks the turns started by the runtime.

The status band's context gauge follows the run as well. Each turn updates it
with the context its model request carries, and a response that is still
streaming updates it at most every three seconds with what it has written so
far. When the run ends, the session's own figure replaces the estimate.

Command feedback that exceeds the working row wraps above the input in the
scrollable conversation. Queued messages wrap in the dock. When the queue is
taller than the dock, the conversation shows the full messages above the
queue count.

In the TUI transcript, a reply that starts with a `<thinking>` block shows its
summary in the collapsible thinking section. Text after `</thinking>` stays
visible when you collapse the summary. Resumed sessions use the same layout.

The TUI displays images returned by `read` directly in their tool cards.

### Commands while the agent works

Most commands work while the agent works:

- **Reading and display:** `/session`, `/copy`, `/export`, `/todos`,
  `/hotkeys`, `/theme`, `/settings`, `/debug`, `/durable`, and `/goal`,
  `/auto-compact` and `/auto-retry` without an argument. `/session`, `/copy`
  and `/export` read the saved session, which the run keeps up to date.
- **Other tabs and later sessions:** `/fork` (the fork opens in a tab of its
  own, from an earlier message), `/import`, `/resume`, `/new`, `/login`,
  `/trust`, `/workspace-trust` and `/im`.
- **The next message:** `/image` attaches an image to the next message, which
  may be a steer or a follow-up. Pasting a local image path or `file://` address
  in the input opens the same image attachment preview.
- **The name:** `/rename` opens the session name for editing, and
  `/rename <name>` changes it directly.
- **Permissions:** `/permissions` updates the preset for subsequent tool calls
  and expires pending approvals made under the previous settings.
- **Goal controls:** `/goal` shows a summary in the conversation. The owner can edit, replace,
  pause, resume, or clear the goal while a prompt is running.
- **The next run:** a model or thinking level chosen with `/model`,
  `/thinking` or their pickers does not change the running task. The run
  finishes on the model and level it started with, the band shows the choice
  (for example `next claude-sonnet-4-5, thinking high`), and the session
  switches to it as soon as the run ends, before your next prompt. Choosing
  the current model or level again drops the pending choice.

`/undo` takes back the latest queued request first. When it targets a
delivered request, it cancels the active run and waits for tool cleanup before
moving the session and restoring workspace files. See
[Undo and redo](json-mode.md#undo-and-redo).

You can browse `/tree` while a response streams. Confirming a jump interrupts
the active response, returns queued messages to the editor, and then moves the
session to the selected entry.

When a selected `/fork` message exceeds its preview row, its full text wraps
above the picker. Use the mouse wheel over the text or Shift+Page Up and
Shift+Page Down to read it.

These wait for the run to end, because they would change the work in
progress:

- `/compact` and `/reload` change the context or instructions the running
  task works with.
- `/clone` copies the whole session, which ends in an unfinished turn while
  the agent works.
- `/plan` changes the plan mode the running task uses.
- `/auto-compact` and `/auto-retry` with an argument change how the running
  task compacts or retries.
- `/logout` removes credentials the running request may still need.
- `/sandbox` installs, upgrades or removes what the running task's shell
  commands run in.
- `/init` sends a prompt of its own, and `/scoped-models` changes session
  state the session saves between runs.
- The keys that cycle the model and the thinking level (`Ctrl+P` and
  `Shift+Tab` by default): the session picks the next one in the cycle, so a
  cycle kept for later could not show which one it would take. Choose with
  `/model` or `/thinking` instead.

## `/goal` command

| Command | Effect |
| --- | --- |
| `/goal` | Show a summary of the current goal and available commands in the conversation. |
| `/goal <objective>` | Start a new goal. An unfinished goal prompts for replacement confirmation. |
| `/goal edit` | Open the current objective in a text editor. Enter saves changes under the same goal ID. Esc cancels the edit. |
| `/goal pause`, `/goal resume`, `/goal clear` | Pause automatic work, request that it continue, or remove the goal. |

Only the complete words `edit`, `pause`, `resume`, and `clear` select a
control. They are case-insensitive. Every other argument is the literal new
objective. For example, `/goal edit tests` proposes the goal `edit tests`.
Likewise, `/goal --tokens 500 tests` proposes the goal `--tokens 500 tests`.
RPC callers can set `token_budget` and `automatic_turn_limit` as separate fields.

Pasted text becomes part of the objective. The session host saves attached
images and includes their paths in the objective. For objectives longer than
4,000 characters it saves the full text to a file and gives the model the file
reference. Opening `/goal edit` loads the text from the host.

Starting a new goal after completion takes effect directly. Confirming
replacement of an unfinished goal creates a fresh ID and resets its usage.
Cancelling the confirmation leaves the current goal intact. If another client
replaces the goal while an edit or confirmation is open, the session rejects
the stale request.

Editing preserves the goal ID, tokens used, and elapsed time. Editing a
completed goal reopens it and clears its previous completion evidence. Editing
a paused, blocked, or usage-limited goal preserves that state until you
resume it. Reopening a session with one of these states offers to resume
the goal. An exhausted token budget still applies after either edit or resume.

The owner can change the goal from the local TUI or a connected TUI while the
model or a tool is running. The session saves and publishes the change while
the current request continues with its original input. The next model request
receives the revised objective. View-only guests can inspect the goal summary.

TODO items remain metadata: they do not schedule or execute work by themselves.
The server now has a separate Durable task service with a built-in
`server.wait_for_signal` workflow, but TODO items are not yet bound to Durable
task execution or recovery.
