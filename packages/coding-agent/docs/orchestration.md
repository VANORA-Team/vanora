# Orchestrator scheduling

Interactive Vanora uses the root conversation as the user-facing orchestrator. It delegates work to independent, persistent child agents. Print and RPC mode keep their existing behavior; SDK callers can opt in with `createOrchestrator()`.

This covers scheduling and the main task's user confirmation. Coordination across multiple root conversations is not implemented yet. A root can use its current worktree directly or create Git worktrees for isolated task areas; a separate integration worktree is optional. An assignment is the logical task: it stores the request and owns one agent execution. Feedback sent to an assignment continues its existing child agent. An execution ending as completed is a scheduler fact; it does not require a child self-report or a root completion call. Worker and planner assignments are not settled by completion alone: they require a passing review of their current attempt before dependents release or the main task can be submitted. Scout and reviewer assignments are not reviewed. Main-task acceptance remains a separate user decision.

## Interactive behavior

The orchestrator has inspection, `todo`, `ask`, `tasks`, `subagent`, `agent_message`, `child_observe`, `findings`, and `planner_plan` tools. In a Git worktree it also has the root-only `worktree` tool. These tools follow the same `--tools`, `--exclude-tools`, and `--no-tools` selection as every other tool. Interactive orchestration is enabled only when that selection keeps both `tasks` and `subagent`. If either is filtered out (for example with `--tools read`, `--tools tasks`, or `--exclude-tools subagent`), the root remains an ordinary agent: it keeps its normal tool loadout, and no orchestration tools or prompt section are added.

The orchestrator delegates code changes and command execution rather than running them itself. It may use `child_observe` when prior child work or session evidence could inform the current request; dispatch does not require an inspection step.

One `subagent.create` call creates one task and its agent. The call carries the task text, `title`, `context`, `acceptance`, `dependsOn`, `plannerPath`, and `skipPlanningReason`, plus a role-specific packet with the task's input scope and expected deliverables. Worker assignments must state the confirmed implementation approach, concrete behavior, allowed files or symbols, scope boundaries, acceptance conditions, and verification. Keep implementation unassigned while a required design or scope decision remains open; surface the exact blocker to the user. Workers execute the agreed packet and stop to report missing decisions rather than choosing a design or splitting the work themselves.

Direct worker, where the root records at creation time why no plan is needed:

```text
subagent({"action":"create","task":"Fix empty-input handling in src/parser.ts","title":"Empty-input handling","context":["Preserve the existing public API"],"acceptance":["The regression test passes"],"role":"worker","skipPlanningReason":"The fix is a one-line guard with a regression test.","assignmentPacket":{"role":"worker","goal":"Handle empty input without changing the public API","files":["src/parser.ts","test/parser.test.ts"],"symbols":["parseInput"],"instructions":"Return the existing empty-input result and add a focused regression test.","scope":["empty-input behavior only"],"constraints":["Preserve the public API"],"acceptance":["The regression test passes"],"verification":[{"command":"node --test test/parser.test.ts","expected":"passes"}]}})
subagent({"action":"send","taskId":"<taskId returned above>"})
tasks({"action":"inspect","taskId":"<taskId returned above>"})
child_observe({"action":"inspect","assignmentId":"<taskId returned above>"})
subagent({"action":"create","task":"Review empty-input handling","role":"reviewer","worktreeId":"<worker worktreeId>","assignmentPacket":{"role":"reviewer","reviewedAssignmentId":"<worker taskId above>","target":"The worker's empty-input change and its regression test","scope":["empty-input behavior","public API"],"acceptance":["The regression test passes","The public API is unchanged"],"evidenceRequirements":["Test command and its output"],"deliverable":"passed_issues_found_or_incomplete_with_evidence"}})
subagent({"action":"send","taskId":"<reviewer taskId returned above>"})
tasks({"action":"review","taskId":"<reviewer taskId returned above>","reviewOutcome":"passed","reviewScope":["empty-input behavior","public API"],"reviewEvidence":["node --test test/parser.test.ts passed"]})
```

Planner-linked worker, where the creation call carries the plan path and names one plan step:

```text
subagent({"action":"create","task":"Rework parser diagnostics","plannerPath":"plans/parser-diagnostics.md","role":"worker","planStepId":"report-empty-input"})
```

`subagent.create` creates one task and persists its child agent history in a child session. It returns the task's `taskId` (the assignment id) and agent id without starting a model run. `subagent.send` starts that task; sending a later message continues the same agent. `tasks.list` and `tasks.inspect` read tasks by `taskId`, and `subagent.stop` and `subagent.close` end execution or release the agent. Independent ready tasks can run concurrently. Optional `dependsOn` names assignment ids and delays execution until those dependencies complete. Their result summaries enter the dependent task's context. A failed or cancelled dependency blocks its dependents instead of starting them with missing evidence. A completed worker or planner dependency still holds its dependents until a review of its current attempt has outcome `passed`; a failed review outcome stalls them. Root-selected `worktreeId` values bind an assignment, its child cwd, and its validation to the same registered worktree.

Roles specify tool access and required assignment outputs. The review gate applies to `worker` and `planner`; `scout` and `reviewer` assignments are not reviewed:

- `scout` and `reviewer` are ungated. Both have read access (`read`, `grep`, `find`, `ls`, `todo`) plus peer messaging, findings and plan lookup. Scout packets name a question, targets, evidence requirements, and findings topic; scouts persist findings. Reviewers additionally get the `validation` command allowlist and never get arbitrary bash. Reviewer packets name `reviewedAssignmentId`, the diff or target, review scope, acceptance items, and evidence requirements; reviewers return passed, issues_found, or incomplete with evidence. A reviewer assignment is never itself reviewed.
- `planner`: `todo` plus peer messaging, findings and plan lookup, and no file-reading tools. Planners alone may write plans. Planner packets name the goal, scope, inputs, and required outputs. A planner produces decision-closed executable steps, not the implementation; unresolved choices become root decisions. Planner assignments are gated on a passing review.
- `worker`: the configured worker tools, excluding user-interaction and delegation tools, plus peer messaging. Workers run the packet's stated verification commands. A planner-backed worker packet includes the selected step's dependency IDs and is resolved from the plan; a direct worker packet is supplied in full by the root and its task must carry `skipPlanningReason`. Worker assignments are gated on a passing review.

## Review gate

A worker or planner assignment settles only when a review of its current attempt has outcome `passed`. The gate state is `pending` with no review, `stale` when the review targets an older attempt, `failed` for `issues_found` or `incomplete`, and `passed` for a passing verdict. `scout` and `reviewer` assignments settle on completion and are never reviewed.

While a review is pending or stale, dependents of the assignment stay queued. A `failed` review outcome stalls the dependents with an error naming the outcome. `tasks.submit` throws, and user acceptance repeats the same check, while a completed worker or planner assignment linked to the main task is not review-satisfied; the error names the assignment and whether it was never reviewed, invalidated by a new attempt, or reviewed with a non-passing outcome.

A reviewer packet requires `reviewedAssignmentId` naming the worker or planner assignment, `target`, `scope`, `acceptance`, `evidenceRequirements`, and the reviewer assignment must use the reviewed assignment's worktree. Creating a reviewer for an unknown assignment, a scout or reviewer assignment, or a different worktree fails. The verdict is recorded on the reviewer assignment with `tasks.review`; `tasks.review` requires a completed reviewer assignment whose `reviewedAssignmentId` target is also completed, and it rejects a target that has moved to another attempt.

The loop after a non-passing review is: send the reviewer's evidence back to the same assignment with `subagent.send`, then create a new reviewer assignment and record its verdict. Any new attempt increments the assignment attempt and clears the stored review, so a passing verdict from an earlier attempt can never release reworked assignments.

Previously persisted completed worker or planner assignments are gated retroactively: they have no review record, so they report as `pending` until a passing review is recorded. There is no exemption and no backfill.

Planning is a choice, but the choice must be recorded at creation time. Before dispatching a direct worker, decide whether planning is needed. If it is not, set `skipPlanningReason` on the `subagent.create` call. If it is, pass `plannerPath` and the selected `planStepId` instead. A direct worker task created with neither is rejected with `A direct worker assignment requires either a planner-backed planStepId or an explicit skipPlanningReason on the task`. This check runs only at creation time; it is not repeated on resume, and existing tasks are left alone. There is no mandatory scout → planner → worker pipeline. A planner can save a Markdown plan with `planner_plan`; `tasks.propose` can cite that file path for user approval. Put its path on `subagent.create` to bind a worker task to a concrete plan step. The scheduler rejects blocked steps and steps whose dependencies are not complete. When multiple tasks target one planner step, every task already created for that step must be completed before a dependent step can be assigned. If a dependency is incomplete, creating its downstream assignment fails; create that assignment after its dependencies complete. The root resolves open choices and blockers before assigning workers. Asking the user is reserved for decisions or missing requirements that cannot be resolved from the task and repository evidence.

Only the orchestrator can create tasks and their agents. Children cannot recursively create agents or ask the user directly. They return execution results, decisions, and blockers to the orchestrator.

Planner writes create a Markdown snapshot at `.vanora/plans/<goal-slug>.md` under the project working directory. Writing the same title overwrites its snapshot; a different title that normalizes to the same filename gets a numeric suffix. There is no separate append-only plan database or opaque plan ID. `planner_plan` list returns paginated file references, and inspect reads one full plan. Each step records readiness, exact files or symbols, concrete instructions, scope, constraints, dependencies, acceptance criteria, and verification commands. A step with unresolved evidence or intent names its `rootDecisionIds` and has `needs_root_decision` readiness; that step and its dependent steps cannot be dispatched. Independent `ready` steps remain executable even when another step is blocked. The root resolves each blocker and writes a revised snapshot before dispatching the affected work. Planners must record uncertainty as a root decision instead of asking workers to choose an implementation. Legacy plans without the closed step fields are readable but treated as blocked. Saving a plan does not approve or change the main task.

Scout findings are stored as Markdown files under `.vanora/findings/`, so they remain available across session branches and new sessions in the same project. Each file keeps its finding and source task, agent, attempt, and status. List and search return concise paths and titles; inspect reads one full finding. Same-title findings get numeric filename suffixes, and repeated automatic archives with the same archive key reuse the existing file.

The root chooses whether worktree isolation is useful and assigns each agent to a task and registered worktree. Worktree creation is optional: agents can work in the root worktree (often on `main`), and no integration step is needed for that work. `worktree.create` starts a new branch at the selected base ref; multiple tasks may work in the same worktree, and each task's worktree scope is that one assignment. Since rebasing requires commits, include a scoped commit in implementation packets or assign a bounded commit task in that worktree. To integrate an isolated source directly into the root, call `worktree.integrate` with the source worktree as `sourceId` and `root` as `targetId`; this rebases the root branch onto the source branch without a merge commit. For several isolated sources, the root may integrate each source into itself or create a separate integration worktree when that makes coordination easier, then rebase the root onto the integration branch. Integration refuses active or dirty worktrees. Resolve conflicts in the target worktree and continue its rebase there. Worktree removal keeps the branch and refuses uncommitted or ignored files.

`/tasks` displays task IDs, roles, statuses, and errors. `/tasks stop` cancels running and queued work. Aborting an active orchestrator run also stops its children; if the root is already idle while children work, use `/tasks stop`.

Completion reports wake the orchestrator automatically. The model should finish its turn after dispatch rather than poll. Results include the task ID and agent ID. A large report is capped in the model-facing notification; the original result and child transcript remain available.

## Panel and transcript

The right sidebar shows the orchestration tree: an orchestrator row with the main task's state (pending approval, in progress, awaiting acceptance, accepted, or abandoned, localized in both languages), one row per assignment with its role, truncated task text, and status, and that assignment's todo list (up to four items, followed by an `… N more` row). The footer is a fixed three-cell line for the session you are currently viewing: `TTFT` in milliseconds, context usage as `CTX` percent, and output speed as `TPS`. In the main view the footer follows the root conversation; while a child's read-only transcript is open it follows that child. Moving the panel selection alone does not change the footer. An unavailable value renders as `—`.

Switch focus between the input, the panel, and the conversation with `app.focus.next` (`ctrl+alt+right` by default) and `app.focus.previous` (`ctrl+alt+left` by default). Focus cycles input → panel → conversation → input, skips a hidden panel, and each pane tints its own border while it owns focus. Clicking a pane also moves focus there. Escape from the panel or conversation cancels the running turn and keeps that pane open; use `app.session.toggleSidebar` (`ctrl+shift+h` by default) to show or hide the panel. Below 100 terminal columns that binding opens the session selector instead. In the panel, up/down selects an agent, Enter (`tui.select.confirm`) opens that child agent read-only, `app.orchestrator.cancelAgent` (`x` by default) cancels the selected task, and Ctrl+C (`tui.select.cancel`) closes the panel. The read-only transcript accepts only the back binding (`app.orchestrator.agentView.back`) and the standard cancel binding (`tui.select.cancel`, Escape or Ctrl+C by default), and Escape returns to the main conversation instead of cancelling the turn while this view is open. Every other key is swallowed there, so it cannot submit prompts, abort work, or start model runs; the copy shortcut (`app.message.copy`, `ctrl+x` by default) is the exception, because it stays with the conversation pane and copies the selection you made in the read-only transcript. If the back binding is unbound, the cancel binding still closes the view and returns focus to the input.

Root chat hides orchestration plumbing: `tasks`, `subagent`, and `todo` tool rows and assignment updates do not appear; the panel shows each assignment's status instead. Peer agent messages are compressed to one line, for example `Agent 11111111 → 22222222: parser edge case confirmed`. Other tool calls, user messages, and assistant output render normally. Child transcripts apply the same tool and message rules.

## Main task confirmation

The main task is the user's goal as the root conversation understands it, and it advances through `pending_approval`, `running`, `awaiting_acceptance`, `accepted`, and `rejected`. Only the runtime applies these transitions; the UI collects the decision and calls `approvePlan`, `rejectPlan`, `acceptResult`, `rejectResult`, or `abandonResult`.

A proposed plan enters `pending_approval`, which blocks write work until the user answers. Interactive mode asks with the same question UI as the `ask` tool, showing the goal, the plan, and the planner's evidence. Approving calls `approvePlan` and work continues. Rejecting calls `rejectPlan` and writes a `vanora.main-task.decision` message back to the root with the reason (the custom answer, or a note that none was given), so the root can revise the plan instead of waiting.

A submitted result enters `awaiting_acceptance`. Submission requires a non-empty summary and at least one evidence item. It also waits until every task linked to the main task has no unassigned, created, queued, running, or dependency-blocked execution, and until every completed worker or planner assignment linked to the main task has a passing review of its current attempt. Acceptance repeats this check before calling `acceptResult`. Rework calls `rejectResult` with typed feedback, clears the old submission, keeps the same main task and its agent assignments, and sends feedback to the root as a user message, which returns the main task to `running`. The root can send rework instructions with `subagent.send` to continue the same agent. Abandoning calls `abandonResult` and ends the main task; it does not reopen implementation work.

Each state prompts once per task and timestamp, so repeated scheduler snapshots never reopen the question. Dismissing a question with Escape leaves the state waiting: pressing Enter on the panel's root row asks again from the current snapshot, and resuming a session whose main task is still `pending_approval` or `awaiting_acceptance` asks once. The panel's root row also shows the current state and refreshes when it changes.

## Child sessions and lifecycle

Child sessions are stored under the parent session's directory: `<sessionDir>/<parentSessionId>/children/`, with the child file named `<timestamp>_<childSessionId>.jsonl`. Child sessions that create their own children use the same layout one level deeper: `<sessionDir>/<parentSessionId>/children/<childSessionId>/children/`. Session listings scan only the top level, so child sessions do not appear in the session list. A fork is written to the session directory of the session it branches from: forking a root session produces a top-level file and appears in listings, while forking inside a child session writes into that `children/` directory and stays hidden.

Assignment status describes one execution, not the agent's lifetime. Finishing, failing, cancelling, interrupting, or blocking an assignment does not close its agent. `subagent.close` can close an assignment's agent independently; when its saved session is available, later feedback reopens that same child agent. Cancelling stops work but does not delete the agent history. The host closes its owned child agents when the root session ends: session replacement, shutdown, or `orchestrator.dispose()` stops outstanding work and disposes the children.

Deleting a parent session file also removes `<sessionDir>/<parentSessionId>/children/` (trash first, then recursive removal) after the session file is deleted. If that leaves `<sessionDir>/<parentSessionId>/` empty, the directory is removed too. Cleanup is best effort and does not change the deletion result; a non-empty identity directory stays in place.

## Conversation reuse and context

An assignment is the logical task and owns exactly one child agent. `child_observe` is optional and only reads child history and tool metadata. Historical declarations and root candidates are not guarantees that a child runtime can use a tool: role policy, live active/callable names, last recorded declarations, and per-call guards are reported separately. Use `subagent.send` on an existing assignment for feedback or retries; use `subagent.create` when another independent task should cover related work. No text-matching or mandatory inspection gate is applied.

To give review feedback or retry a particular child agent, call `subagent.send` with its `taskId` and the new message. The task and agent IDs, and the child session history, are preserved.

Children receive only the explicit task packet, dependency reports, applicable project resources, and their own history. They do not inherit the full user conversation. Extensions and model runtimes are recreated independently for each child.

Agents can list peers and send direct messages with `agent_message`. The runtime binds the sender identity and restricts recipients to the same root conversation's visible tasks. Messages are persisted and enter the recipient's context without starting a model run. A running agent reads them at its next turn; an idle agent reads them when the orchestrator continues its task. Messages cannot create agents or grant permissions. This avoids an automatic message/reply wake-up loop.

## Persistence and stopping

Task requests, assignment snapshots, and child references are stored in session entries. Resuming restores agent identities and histories, but never automatically repeats queued or interrupted work. Send a new message explicitly to resume an assignment. The task list follows the root's active branch. A fork does not adopt the original root's tasks or agents.

If both an assignment's starting-state write and its failure-state write fail, the current scheduler closes dispatch. Further `subagent.create` and `subagent.send` calls reject with `Scheduler storage failure; restore storage and recreate the runtime before dispatching work`. Restoring storage or cancelling tasks does not reopen dispatch. After storage is writable, dispose the old runtime and recreate it with the saved root session; restored work never runs automatically and requires an explicit message to resume. If cancellation or disposal cannot persist state, their promises reject; await or catch them before recreating the runtime.

Interactive tree navigation, resource reload, session replacement, and shutdown stop outstanding work. SDK hosts must stop outstanding work before navigating the root's session tree. Child transcripts are backed by persistent child sessions, so navigating a root branch does not rewind an existing child session's history.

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

The scheduler exposes `createAssignment`, `sendAssignment`, `inspect`, `list`, `cancel`, `message`, `stopAll`, and `subscribe` for host-owned integrations. Its `delegate` convenience method remains internal to integrations; model-facing orchestration uses the explicit `subagent.create/send` lifecycle and reads tasks with `tasks`. `createOrchestrator()` requires the session's tool selection to keep both `tasks` and `subagent`. `OrchestratorOptions.resolveWorktree` can resolve assignment worktree IDs to child working directories; missing worktrees fail closed. `AgentSessionRuntime` accepts an optional `orchestrator` in its factory result and disposes it when replacing the root or shutting down. CLI UI bindings are separate from the SDK scheduler.

## ID naming contract

There is one id space. A task is an assignment, and `taskId` is that assignment's id everywhere on the model-facing surface. `agentId` identifies the task's child agent, `worktreeId` its registered worktree, `planStepId` its planner step, and `mainTaskId` the main task it belongs to. The table below lists the authoritative mapping.

| Surface | Parameter or field | Meaning | Model-facing | Persisted |
| --- | --- | --- | --- | --- |
| `subagent` create | `taskId` (returned) | assignment id | yes | yes |
| `subagent` send | `taskId` | assignment id | yes | yes |
| `subagent` stop | `taskId` | assignment id | yes | yes |
| `subagent` close | `taskId` | assignment id | yes | yes |
| `tasks` list | `taskId` (per entry) | assignment id | yes | yes |
| `tasks` inspect | `taskId` | assignment id | yes | yes |
| `tasks` review | `taskId` | assignment id | yes | yes |
| `tasks` dependency entry | `taskId` | assignment id | no | yes |
| `child_observe` inspect | `assignmentId` | assignment id | yes | no |
| `child_observe` list | `assignmentId` (returned) | assignment id | yes | no |
| `validation` identity | `assignmentId` | assignment id | no (orchestrator-injected) | yes |
| `findings` identity | `assignmentId` | assignment id | no (orchestrator-injected) | yes, as `sourceTaskId` |
| `planner_plan` identity | `assignmentId` | assignment id | no (orchestrator-injected) | yes, as `sourceTaskId` |
| `TASK_DISPATCH` entry | `taskId` | assignment id | no | yes |
| `TASK_ATTEMPT_ENTRY` entry | `taskId` | assignment id | no | yes |
| `TASK_REPORT` message | `taskId` | assignment id | yes | yes |

Persisted keys and `customType` strings are frozen and are not renamed. Entry and message records store the assignment id under a literal `taskId` key, and findings and plan provenance store it as `sourceTaskId`.

Sessions written before the removal may still contain legacy task-group records. They load read-only: restore copies their `plannerPath` and `skipPlanningReason` onto the group's assignments and expands a `dependsOn` that names a group id to that group's assignment ids. The legacy records are then ignored.

## Security boundary

Tool selection and authenticated message routing prevent ordinary model calls from changing roles or creating recursive agents. The reviewer's fixed command profiles are an argument allowlist, **not an operating-system sandbox**. The check profile avoids Biome's auto-write mode, but approved test files and project scripts execute repository code with this process's permissions; they may have side effects. Other trusted extensions and host-owned tool implementations also execute in-process, and workers with shell access have the environment's normal permissions. No filesystem/network isolation or general read-only guarantee is provided by this scheduler.

See [SDK](sdk.md), [Extensions](extensions.md), and [Session Format](session-format.md) for the underlying lifecycle and persistence APIs.
