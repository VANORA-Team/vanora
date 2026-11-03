# Orchestrator scheduling

Interactive Vanora uses the root conversation as the user-facing orchestrator. It delegates work to independent, persistent child conversations. Print and RPC mode keep their existing behavior; SDK callers can opt in with `createOrchestrator()`.

This covers scheduling and the main task's user confirmation. Coordination across multiple root conversations or workspaces is not implemented yet. Worker dispatch and continuation do not require individual user confirmations. A delegated task reaching `reported` means its agent execution ended, not that the root accepted it. The root can call `tasks` with `action: "complete"`, its `taskId`, and non-empty evidence after checking the report; only a `reported` task with a non-empty report can be completed. Reviewer completion additionally requires a recorded `reviewOutcome` of `passed` or `issues_found` and review evidence; incomplete reviews cannot be completed. A reviewer may cite an actual validation call ID, whose structured execution facts are verified and shown as evidence. Validation results do not mechanically determine the review outcome; source-only reviews are valid when the evidence supports them. Child todo checkmarks are labeled self-reported and unreviewed. These child-task decisions are distinct from main-task user acceptance.

## Interactive behavior

The orchestrator has inspection, `todo`, `ask`, `delegate`, `tasks`, `agent_message`, `child_observe`, `findings`, and `planner_plan` tools. These tools follow the same `--tools`, `--exclude-tools`, and `--no-tools` selection as every other tool. Interactive orchestration is enabled only when that selection keeps `delegate`. If `delegate` is filtered out (for example with `--tools read` or `--exclude-tools delegate`), the root remains an ordinary agent: it keeps its normal tool loadout, and no orchestration tools or prompt section are added.

The orchestrator delegates code changes and command execution rather than running them itself. It may use `child_observe` when prior child work or session evidence could inform the current request; dispatch does not require an inspection step.

A delegation supplies a role, task, relevant context, and acceptance conditions:

```json
{
  "role": "worker",
  "task": "Fix empty-input handling in src/parser.ts",
  "context": ["Preserve the existing public API"],
  "acceptance": ["Add a regression test and run the parser tests"]
}
```

The scheduler assigns an agent and returns immediately. Independent tasks run concurrently without a scheduler concurrency cap. Optional `dependsOn` task IDs delay execution until all dependencies finish successfully. Their result summaries enter the dependent task's context. A failed or cancelled dependency blocks its dependents instead of starting them with missing evidence.

Roles specify tool access, not a mandatory workflow:

- `scout` and `reviewer` have read access (`read`, `grep`, `find`, `ls`, `todo`) plus peer messaging, findings and plan lookup. Scouts alone may write findings. Reviewers additionally get the `validation` command allowlist and never get arbitrary bash.
- `planner`: `todo` plus peer messaging, findings and plan lookup, and no file-reading tools. Planners alone may write plans. A planner produces the approach and the order of changes, not the implementation.
- `worker`: the configured worker tools, excluding user-interaction and delegation tools, plus peer messaging. Workers run tests and other verification commands.

Planning is a delegation choice, not a phase or a mode of the root conversation. The orchestrator picks a role from what the task needs: a worker when the task can be written without design decisions inside the child, a scout when facts are missing, a planner when the work needs trade-offs or an ordering of changes. Simple edits, a handful of one-line changes, and implementing a design the user has already given go straight to a worker; no planner, dialog, or approval step is involved. A planner that returns an approach leaves implementation to a separately delegated worker. A planner works from findings, so facts are established by a scout first. Before proposing a plan, the orchestrator grills the user one question at a time with a recommended answer, and records the outcome in the `grill` argument of `tasks.propose`.

Only the orchestrator can delegate. Children cannot recursively create agents or ask the user directly. They report decisions and blockers to the orchestrator.

Planner writes are persisted twice: an append-only structured plan entry on the active root-session branch, and a readable Markdown snapshot at `.vanora/plans/<goal-slug>.md` under the trusted project working directory. Each write overwrites the snapshot for that goal slug, while structured plan versions remain append-only; the tool does not accept a path or arbitrary file content. A successful write requires both persistence operations to succeed and does not approve or change the main task. If file creation fails, no session plan entry is appended. If session-entry persistence fails after file creation, the tool reports the failure and leaves the unreferenced file in place; it is not silently deleted or treated as a successful plan.

`/tasks` displays task IDs, roles, statuses, and errors. `/tasks stop` cancels running and queued work. Aborting an active orchestrator run also stops its children; if the root is already idle while children work, use `/tasks stop`.

Completion reports wake the orchestrator automatically. The model should finish its turn after dispatch rather than poll. Results include the task ID and agent ID. A large report is capped in the model-facing notification; the original result and child transcript remain available.

## Panel and transcript

The right sidebar shows the orchestration tree: an orchestrator row with the main task's state (pending approval, in progress, awaiting acceptance, accepted, or abandoned, localized in both languages), one row per task with its role, truncated task text, and status, and that task's todo list (up to four items, followed by an `… N more` row). The footer is a fixed three-cell line for the session you are currently viewing: `TTFT` in milliseconds, context usage as `CTX` percent, and output speed as `TPS`. In the main view the footer follows the root conversation; while a child's read-only transcript is open it follows that child. Moving the panel selection alone does not change the footer. An unavailable value renders as `—`.

Switch focus between the input, the panel, and the conversation with `app.focus.next` (`ctrl+alt+right` by default) and `app.focus.previous` (`ctrl+alt+left` by default). Focus cycles input → panel → conversation → input, skips a hidden panel, and each pane tints its own border while it owns focus. Clicking a pane also moves focus there. Escape from the panel or conversation cancels the running turn and keeps that pane open; use `app.session.toggleSidebar` (`ctrl+shift+h` by default) to show or hide the panel. Below 100 terminal columns that binding opens the session selector instead. In the panel, up/down selects an agent, Enter (`tui.select.confirm`) opens its child conversation read-only, `app.orchestrator.cancelAgent` (`x` by default) cancels the selected task, and Ctrl+C (`tui.select.cancel`) closes the panel. The read-only transcript accepts only the back binding (`app.orchestrator.agentView.back`) and the standard cancel binding (`tui.select.cancel`, Escape or Ctrl+C by default), and Escape returns to the main conversation instead of cancelling the turn while this view is open. Every other key is swallowed there, so it cannot submit prompts, abort work, or start model runs; the copy shortcut (`app.message.copy`, `ctrl+x` by default) is the exception, because it stays with the conversation pane and copies the selection you made in the read-only transcript. If the back binding is unbound, the cancel binding still closes the view and returns focus to the input.

Root chat hides orchestration plumbing: `delegate`, `tasks`, and `todo` tool rows and delegated task reports do not appear; the panel shows each task's status instead. Peer agent messages are compressed to one line, for example `Agent 11111111 → 22222222: parser edge case confirmed`. Other tool calls, user messages, and assistant output render normally. Child transcripts apply the same tool and message rules.

## Main task confirmation

The main task is the user's goal as the root conversation understands it, and it advances through `pending_approval`, `running`, `awaiting_acceptance`, `accepted`, and `rejected`. Only the runtime applies these transitions; the UI collects the decision and calls `approvePlan`, `rejectPlan`, `acceptResult`, or `rejectResult`.

A proposed plan enters `pending_approval`, which blocks write work until the user answers. Interactive mode asks with the same question UI as the `ask` tool, showing the goal, the plan, and the planner's evidence. Approving calls `approvePlan` and work continues. Rejecting calls `rejectPlan` and writes a `vanora.main-task.decision` message back to the root with the reason (the custom answer, or a note that none was given), so the root can revise the plan instead of waiting.

A submitted result enters `awaiting_acceptance`. The same UI shows the goal, summary, evidence, and open items. Accepting calls `acceptResult`. Rework calls `rejectResult` with the typed feedback, keeps the same main task and its worker conversations, and sends that feedback to the root as a user message, which returns the main task to `running`. Abandoning calls `rejectResult` without feedback and reports that the main task was abandoned.

Each state prompts once per task and timestamp, so repeated scheduler snapshots never reopen the question. Dismissing a question with Escape leaves the state waiting: pressing Enter on the panel's root row asks again from the current snapshot, and resuming a session whose main task is still `pending_approval` or `awaiting_acceptance` asks once. The panel's root row also shows the current state and refreshes when it changes.

## Child sessions and lifecycle

Child conversations are stored under the parent session's directory: `<sessionDir>/<parentSessionId>/children/`, with the child file named `<timestamp>_<childSessionId>.jsonl`. Hosted sessions that create their own children use the same layout one level deeper: `<sessionDir>/<parentSessionId>/children/<childSessionId>/children/`. Session listings scan only the top level, so child sessions do not appear in the session list. A fork is written to the session directory of the session it branches from: forking a root session produces a top-level file and appears in listings, while forking inside a child session writes into that `children/` directory and stays hidden.

Task status describes one execution, not the agent's lifetime. Finishing, failing, cancelling, interrupting, or blocking a task does not close its agent; the child conversation and its history stay intact, and `continue` reuses them. The host closes its owned child conversations when the root session ends: session replacement, shutdown, or `orchestrator.dispose()` stops outstanding work and disposes the children. Closing an agent after user acceptance and an explicit close-agent action in the panel are not implemented yet; the panel's cancel key cancels the task and keeps the conversation available for continuation.

Deleting a parent session file also removes `<sessionDir>/<parentSessionId>/children/` (trash first, then recursive removal) after the session file is deleted. If that leaves `<sessionDir>/<parentSessionId>/` empty, the directory is removed too. Cleanup is best effort and does not change the deletion result; a non-empty identity directory stays in place.

## Conversation reuse and context

A task owns its child conversation. Before creating a worker, the root should call `child_observe` `list` to review concise child task summaries, then inspect relevant history and capabilities as needed. `inspect` can also report prospective worker candidates from root-side tool metadata; pass `toolName` to retrieve one parameter schema. Historical declarations and root candidates are not guarantees that a child runtime can use a tool: role policy, live active/callable names, last recorded declarations, and per-call guards are reported separately. The root model decides whether to use `tasks.continue` for an existing conversation or `delegate` for a new one; there is no text-matching or inspection gate in the scheduler.

To give review feedback or retry a particular conversation, use `tasks` with `action: "continue"`, the existing `taskId`, and a message. The assigned agent ID and its history are preserved.

Children receive only the explicit task packet, dependency reports, applicable project resources, and their own history. They do not inherit the full user conversation. Extensions and model runtimes are recreated independently for each child.

Agents can list peers and send direct messages with `agent_message`. The runtime binds the sender identity and restricts recipients to the same root conversation's visible tasks. Messages are persisted and enter the recipient's context without starting a model run. A running agent reads them at its next turn; an idle agent reads them when the orchestrator continues its task. Messages cannot create agents or grant permissions. This avoids an automatic message/reply wake-up loop.

## Persistence and stopping

Task snapshots and child references are stored in session entries. Resuming restores agent identities and histories, but never automatically repeats queued or interrupted work. Continue the task explicitly to resume. The task list follows the root's active branch. A fork does not adopt the original root's tasks or agents.

If both a task's starting-state write and its failure-state write fail, the current scheduler closes dispatch. Further `delegate` and `continue` calls reject with `Scheduler storage failure; restore storage and recreate the runtime before dispatching work`. Restoring storage or cancelling tasks does not reopen dispatch. After storage is writable, dispose the old runtime and recreate it with the saved root session; restored work never runs automatically and requires an explicit continuation. If cancellation or disposal cannot persist state, their promises reject; await or catch them before recreating the runtime.

Interactive tree navigation, resource reload, session replacement, and shutdown stop outstanding work. SDK hosts must stop outstanding work before navigating the root's session tree. Child transcripts are persistent conversations, so navigating a root branch does not rewind an existing child's history.

Task scheduling has no cumulative agent-creation quota or concurrency cap. Every independent ready task can start; dependencies, approval gates, and per-child single-run protection still control execution. A dispatch safety fuse allows 256 task dispatches/continuations per root conversation; reaching it rejects further dispatches explicitly. Closing agents, restarting, or moving to an earlier branch does not refund dispatches. Peer messaging retains its separate limit of 256 messages per root conversation. These are runtime safeguards, not a concurrency budget to optimize.

## SDK

```typescript
import { createAgentSession, createOrchestrator } from "vanora";

const { session } = await createAgentSession();
const orchestrator = await createOrchestrator({
  session,
});

try {
  await session.bindExtensions({ mode: "print" });
  await session.prompt("Inspect the parser and report its edge cases.");
  // Reports can continue the root after this run; keep the host alive while tasks are active.
} finally {
  await orchestrator.dispose();
  session.dispose();
}
```

The scheduler also exposes `delegate`, `continue`, `inspect`, `list`, `cancel`, `message`, `stopAll`, and `subscribe` for host-owned integrations. `createOrchestrator()` requires the session's tool selection to keep `delegate`. `AgentSessionRuntime` accepts an optional `orchestrator` in its factory result and disposes it when replacing the root or shutting down. CLI UI bindings are separate from the SDK scheduler.

## Security boundary

Tool selection and authenticated message routing prevent ordinary model calls from changing roles or creating recursive agents. The reviewer's fixed command profiles are an argument allowlist, **not an operating-system sandbox**. The check profile avoids Biome's auto-write mode, but approved test files and project scripts execute repository code with this process's permissions; they may have side effects. Other trusted extensions and host-owned tool implementations also execute in-process, and workers with shell access have the environment's normal permissions. No filesystem/network isolation or general read-only guarantee is provided by this scheduler.

See [SDK](sdk.md), [Extensions](extensions.md), and [Session Format](session-format.md) for the underlying lifecycle and persistence APIs.
