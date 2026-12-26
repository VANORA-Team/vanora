# Agent goals and TODOs

Vanora tracks a session's overarching objective (`goal`) separately from its
step checklist (`todo`). Both persist with the session across restarts and
resumes.

## Goal

Create a persistent goal when the user asks for one. The `goal` tool tracks one
objective per conversation, including optional success criteria, verification
surface, constraints, and token budget:

```json
{"action":"set","title":"Implement the provider retry policy","description":"Preserve streaming behavior and retry-after handling.","success_criteria":"Transient failures retry within the configured limit.","verification":"Provider adapter tests and a recorded HTTP retry trace.","constraints":"Do not retry non-idempotent tool effects.","token_budget":200000}
{"action":"update","progress":"Request classification is implemented; retry handling remains."}
{"action":"get"}
{"action":"complete","summary":"Retry policy is implemented and reviewed.","evidence":"The adapter tests pass and the retry trace shows the configured Retry-After delay."}
```

Lifecycle states are `active`, `paused`, `blocked`, `usage_limited`,
`budget_limited`, and `completed`. When a run settles with an `active` goal and
no queued user input, the runtime starts another turn via a hidden developer
message containing the objective, audit counters, and remaining token budget.
Plan mode suppresses automatic continuation. Exit with `/plan off` before
running `/goal resume`.

A paused goal waits for `/goal resume` before continuing automatically. New
user requests follow the session's current tool permissions during the pause.
Pausing also ends a pending retry wait for automatic goal work.

Reopening a saved session or branch pauses a goal left active by an
interrupted run. The TUI offers to resume it. Reconnecting to a running
server session leaves its current request in progress.

While a goal is active, each request's system prompt includes the objective,
success criteria, verification surface, constraints, and progress. Elapsed time
and token usage are tracked on the goal; cached input reads are excluded from
the token budget.

Model-callable actions:

- `set`, `update`, `get`: create, update progress on, or inspect the goal.
- `complete`: marks an unfinished goal `completed` (requires `evidence`).
- `block`: marks the goal `blocked` after the same blocking condition repeats
  for at least three consecutive goal turns. Resuming resets the audit.
- `pause`: for explicit user requests only, such as "stop here for now".
- `resume` and `clear`: user-only; rejected if called by the model.

If set, `maxGoalTokenBudget` provides the default budget and caps explicit
budgets; otherwise a goal may be unbounded. Reaching the budget sets
`budget_limited`, appends a wrap-up instruction, and stops continuation.
Resuming keeps both the budget and recorded usage; to continue, the session
owner can raise the budget via RPC, e.g.
`{"type":"set_goal","input":{"action":"edit","token_budget":200000}}`.

`automatic_turn_limit` caps runtime-started turns (ordinary user turns do not
count). A goal also becomes `blocked` after three consecutive empty automatic
turns (no text, reasoning, or tool calls), or three turns with failed CodeMode
runs and no intervening successful tool call. Resuming resets these counters.

Provider failures follow the session retry policy:

- Terminal usage or billing errors set `usage_limited` (taking precedence if
  the same turn also exhausts `token_budget`).
- Other terminal provider errors, or automatic turns that cannot start (such as
  a missing model selection), set `blocked`.
- Interrupting an active goal sets `paused`.
- If an active goal is waiting for an automatic retry, `/goal resume` retries
  immediately. If the session is idle, the command starts a continuation.
  It leaves a request already in progress alone.

## TODO checklist

Use `todo` to track concrete steps. Each call replaces the whole list, and an
empty list clears it:

```json
{"todos":[
  {"title":"Map provider retry headers","status":"completed"},
  {"title":"Handle retry delay","details":"Respect Retry-After and cancellation.","status":"in_progress"},
  {"title":"Record a retry trace","status":"pending"}
]}
```

Each item has a session-local ID, optional details, and status `pending`,
`in_progress`, `completed`, or `blocked`. Several steps can be in progress at
once, such as those that subagents work on in parallel. `get_state` returns the
list under `todos`. TODO items are session metadata only and do not schedule or
execute work.

Vanora shows the agent its open steps and running agents and workflows again
after a compaction, when background work ends, and when the list was not
updated for a while. If the agent stops with steps open after it started on the
list, it is asked once to continue or update the list. That doesn't happen in
plan mode or while a goal is paused.

In the TUI, the goal's status and the plan's steps stay pinned between the
conversation and the input while a goal or a plan exists, so they stay in view
while the history scrolls; a press on the goal's rule opens `/goal`, and `Alt+O`
folds the plan's steps to their rule. `/todos` opens the read-only checklist
panel (`↑/↓`, `PgUp`/`PgDn` to scroll; `Esc` or `Ctrl+C` to close).

While a run is active, the working row displays the cumulative model turns
since your last message (spanning automatic goal continuations), and the
context gauge updates per turn and during streaming before settling to the
session's recorded total. Replies starting with `<thinking>` render in a
collapsible section with trailing text left visible. Images returned by `read`
appear in their tool cards. Vanora uses Kitty graphics, iTerm2 inline images, or
Sixel to display previews scaled to fit the conversation, including previews of
message attachments. Terminals without any of these protocols show the image format
and dimensions. In `/settings`, **Image width** controls the maximum preview
width in terminal columns for new images.

Put `![description](path/to/image.png)` on its own line to preview a local
image in the conversation. Use an absolute path or a path relative to the
workspace, and wrap paths with spaces in angle brackets, as in
`![Settings](<screenshots/settings panel.png>)`. Markdown stays visible as
text when a preview is unavailable, including in remote sessions or on
terminals without inline graphics support.

In a Wayland session on Linux, install `wl-clipboard` to paste text or images
with `Ctrl+V`. The terminal's own paste command also works for text. Copying
uses `wl-copy`, `xclip` or `xsel` if one is installed. Without them, Vanora
offers the text itself until it exits, or asks the terminal to copy it.

### Commands while the agent works

- **Read and display:** `/session`, `/copy`, `/export`, `/todos`, `/hotkeys`,
  `/theme`, `/settings`, `/debug`, `/durable`, and `/goal`, `/auto-compact`,
  `/auto-retry` with no argument (or `status`).
- **Tabs and setup:** `/fork`, `/import`, `/resume`, `/new`, `/login`, `/trust`,
  `/workspace-trust`, and `/im`.
- **Next message:** `/image` attaches an image (pasting a local path or
  `file://` URL opens the same preview).
- **Session name:** `/rename` or `/rename <name>`.
- **Permissions:** `/permissions` applies to subsequent tool calls and expires
  pending approvals from earlier settings. Use `/settings` → **Default permissions**
  to [choose the default for new local sessions](sandbox.md#default-permissions).
- **Goal controls:** the owner can inspect, edit, replace, pause, resume, or
  clear the goal mid-run.
- **Next run model/thinking:** `/model` and `/thinking` queue changes for when
  the current run finishes; picking the active value again clears the queued
  change.
- **Persistent reasoning** is available in `/thinking` on supported models.
  Use `/persistent` to toggle it or `/persistent on` and `/persistent off` to
  choose explicitly. Turning it off restores the previous level in the tab,
  or `medium` if the tab opened in Persistent. The status band shows the
  remaining time when the current run has a deadline. Use `/goal` separately
  if you want work to continue across turns.

`/checkpoint` lists requests and return points, newest first. Select a request
for the state just before it, choose **Conversation only**, **Files only**, or
**Conversation and files**, then review the changes and confirm. Restoring a
conversation puts the selected request back in the editor. Each restore adds
a **Before restore** point so you can return to the previous state even after
you resume the session. Earlier branches remain available in `/tree`.

File restore needs a saved session in a trusted, writable local Git workspace.
See [Checkpoints](json-mode.md#checkpoints) for coverage and limits.

`/tree` can be browsed mid-stream. Confirming a jump interrupts the active run,
returns queued messages to the editor, and switches to the selected entry.
Selecting a user message restores its text to the editor and moves the
conversation to its parent, even when that message is the current leaf.
A summary of the abandoned branch includes the prompt that left the context.

Commands deferred until the active run settles: `/compact`, `/reload`,
`/clone`, `/plan` (toggles plan mode when idle; use `/plan status` to inspect),
`/auto-compact`, `/auto-retry` (toggle when idle; display status
while a run is active), `/logout`, `/init`, `/scoped-models`, and model/thinking
cycling shortcuts (`Ctrl+P` and `Shift+Tab` by default — use `/model` or
`/thinking` instead). You can keep drafting in the composer while `/compact` runs.

## `/goal` command

| Command | Effect |
| --- | --- |
| `/goal` | Show the current goal summary and available subcommands. |
| `/goal <objective>` | Start a new goal (prompts to confirm replacement if one is unfinished). |
| `/goal edit` | Edit the current objective (`Enter` saves under the same goal ID; `Esc` cancels). |
| `/goal pause`, `/goal resume`, `/goal clear` | Pause continuation, resume, or remove the goal. |

Only the standalone words `edit`, `pause`, `resume`, and `clear`
(case-insensitive) act as subcommands; any other argument is taken literally as
a new objective (for example, `/goal edit tests` proposes `edit tests`). RPC
callers pass `token_budget` and `automatic_turn_limit` as separate fields.

Pasted text becomes part of the objective, and attached images are saved on the
host with their paths included. Objectives over 4,000 characters are stored in
a file referenced in the prompt; `/goal edit` loads the full text from the host.

Replacing an unfinished goal creates a new ID and resets usage. A pending
retry for the previous goal ends and work starts on the new objective.
Concurrent updates that race with an open edit or confirmation are rejected.
Editing keeps the goal ID, token usage, and elapsed time. A completed goal reopens
and clears its completion evidence, while editing a `paused`, `blocked`, or
`usage_limited` goal keeps that state until resumed. Reopening a session in one
of those states offers to resume it outside plan mode. An exhausted token
budget persists across edits and resumes. If the budget is exhausted when a
goal is complete, raise it before reopening the goal. A failed resume keeps
the completion evidence.

Mid-run goal edits are saved immediately and take effect on the next model
request. View-only guests can inspect the summary.
