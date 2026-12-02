# Agent goals and TODOs

Vanora keeps the session's overall objective separate from its actionable
checklist. The model can update both through built-in tools, and the runtime
persists changes with the session so they survive a restart and resume.

## Goal

Use the `goal` tool for one substantial objective attached to the conversation.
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
Token and elapsed-time usage are accounted to the goal by the runtime, not by
the model.

The model can set, update, read, complete, block, and pause a goal:

- `complete` requires an evidence statement and marks an unfinished goal
  `completed`, including goals that are paused, blocked, or limited.
- `block` requires the same blocking condition to repeat for at least three
  consecutive goal turns. A resumed blocked goal starts a fresh audit.
- `pause` is only for an explicit user request.
- `resume` and `clear` are user decisions; the goal tool rejects them.

`token_budget` is optional. When usage reaches it the runtime marks the goal
`budget_limited`, appends a wrap-up instruction to the transcript, and stops
automatic continuation. `/goal edit --tokens <n>` raises the budget;
`/goal resume` keeps a budget the user raised above the spent amount and drops a
spent one so the work can continue instead of stopping again immediately.

`automatic_turn_limit` is optional as well. The goal is marked `blocked` when
the cap is reached, and three automatic turns in a row without tool activity
block it regardless of the cap. Both the empty-turn audit and the automatic turn
count reset when the user resumes the goal. Turns are counted one by one, not
per run, so a run that loops through several tool turns cannot hide an empty
turn. The audit counts completed turns. Provider request failures follow the
retry policy, and a terminal failure ends automatic continuation for that pass.
A recognized provider usage or
billing limit marks it `usage_limited`; blocked and usage-limited goals stop
automatic continuation until the user resumes them.

Users can request pause, resume, and clear in the conversation; the agent uses
the goal tool to apply a requested pause, while `resume` and `clear` go through
the frontend session state (`/goal resume`, `/goal clear`).

The corresponding lifecycle actions are `{"action":"pause"}` (active to
paused), `{"action":"resume"}` (paused, blocked, usage-limited, or
budget-limited to active), and `{"action":"clear"}` (remove the current goal).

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
automatic-turn count, which `/goal` shows against the `--turns` cap.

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
- `/goal`, `/auto-compact` and `/auto-retry` with an argument change how the
  running task continues, compacts or retries.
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

The command surface follows Codex's goal command:

```text
/goal                                   open the goal panel
/goal <objective>                       create a goal (replacing a completed one)
/goal --tokens <n> --turns <n> <obj>    create a goal with limits
/goal edit                              prefill the prompt with the objective
/goal edit <objective>                  replace the current objective
/goal edit --tokens <n>                 raise or clear the token budget
/goal edit --turns <n>                  set the automatic turn cap
/goal pause | resume | clear            user-requested lifecycle changes
Usage: /goal [--tokens <n>] [--turns <n>] [<objective>|clear|edit|pause|resume]
```

Creating a second goal while the current goal is unfinished (active or paused) is
refused, matching Codex: `cannot create a new goal because this session has an
unfinished goal; complete the existing goal first, or use /goal edit to change
the objective`. `/goal edit` keeps the goal ID and lifecycle state and replaces
only the objective, so it is the way to steer an in-flight goal.

The panel lists the `Objective` plus description, progress, success criteria,
verification, constraints, evidence, and the commands that apply to the current
lifecycle state (`/goal edit, /goal pause, /goal clear` while active,
`/goal edit, /goal resume, /goal clear` while paused, `/goal edit, /goal clear`
once completed). Without a goal it reports `No goal is currently set.` and
`/goal edit` reports `Create a goal before editing it.`

Mutations go through the owning session (local worker or the `set_goal` RPC), so
they persist as `goal_state` exactly like a model-driven goal change, and a
paused goal appends `· /goal resume` to the status line. Goal changes require an
idle session and full access: a running turn reports that changes are available
after the turn settles, and view-only guests get `View-only guest · goal changes
are disabled`.

TODO items remain metadata: they do not schedule or execute work by themselves.
The server now has a separate Durable task service with a built-in
`server.wait_for_signal` workflow, but TODO items are not yet bound to Durable
task execution or recovery.
