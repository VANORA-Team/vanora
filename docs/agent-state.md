# Agent goals and TODOs

Vanora keeps the session's overall objective separate from its actionable
checklist. The model can update both through built-in tools, and the runtime
persists changes with the session so they survive a restart and resume.

## Goal

Use the `goal` tool for one substantial objective attached to the conversation.
Define the outcome and, when available, its success condition, verification
surface, and constraints:

```json
{"action":"set","title":"Implement the provider retry policy","description":"Preserve streaming behavior and retry-after handling.","success_criteria":"Transient failures retry within the configured limit.","verification":"Provider adapter tests and a recorded HTTP retry trace.","constraints":"Do not retry non-idempotent tool effects."}
{"action":"update","progress":"Request classification is implemented; retry handling remains."}
{"action":"get"}
{"action":"complete","summary":"Retry policy is implemented and reviewed.","evidence":"The adapter tests pass and the retry trace shows the configured Retry-After delay."}
```

The goal is session-scoped and persists across resume. Current lifecycle states
are `active`, `paused`, and `completed`. The model can set, update, inspect, and
complete a goal; completion requires an evidence statement. Setting a new goal
replaces the retained goal record. RPC `get_state` returns the current goal.
Users can request pause, resume, and clear in the conversation; the agent uses
the goal tool to apply those changes to its live session state.

The corresponding lifecycle actions are `{"action":"pause"}` (active to
paused), `{"action":"resume"}` (paused to active), and
`{"action":"clear"}` (remove the current goal).

The current implementation does not yet automatically continue an active goal
across idle turns or enforce a token budget. Those are separate pieces of the
Codex-style Goal behavior still to implement.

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

## `/goal` command

The command surface follows Codex's goal command:

```text
/goal                                  open the goal panel
/goal <objective>                      create a goal (replacing a completed one)
/goal edit                             prefill the prompt with the objective
/goal edit <objective>                 replace the current objective
/goal pause | resume | clear           user-requested lifecycle changes
Usage: /goal [<objective>|clear|edit|pause|resume]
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
