# Orchestration

Interactive Vanora turns the root conversation into a user-facing orchestrator. The root clarifies and splits the request, one lead owns each task, and role-specific children investigate, plan, implement, and review. Print and RPC mode keep their existing behavior; SDK callers opt in with `createOrchestrator()`.

The lifecycle has two enforced boundaries:

- **Entry:** work starts from an expectation the user confirmed, either during task creation or through one lead alignment round.
- **Exit:** one reviewer judges the task's cumulative diff, delivery proves every expectation item, and the user's delivery approval lands the branch.

How the lead divides implementation between planners and workers remains flexible inside those boundaries.

## Object model

- **Request:** the user's own words. The root may split one request into several tasks.
- **Task:** one expectation, one lead, one worktree and branch, one file lease, at most one open pending item, and at most one current task review. `parentTaskId` links a related later request; it does not replace amendment.
- **Subtask:** one `scout`, `planner`, `worker`, or `reviewer` assignment inside a task. `subtaskId` remains stable across reruns; the `agentId` and assignment may change.
- **Landing:** the task branch's progress toward the mainline after delivery approval.

Task phases are `drafting`, `awaiting_user`, `ready`, `active`, `integrating`, and `done`. A confirmed task beyond the five execution slots waits in `queued`. A user-cancelled task is `abandoned` and can return to `drafting`.

Only `ready`, `active`, and `integrating` consume an execution slot. Drafting and confirmation do not.

## Tools and roles

Orchestration tools are flat and role-scoped. Tool parameters use internal IDs, but user-facing text uses task titles and subtask objectives.

The root has `ask` plus the root orchestration tools:

- `orchestrator_read`
- `orchestrator_task_create`
- `orchestrator_task_amend`
- `orchestrator_task_cancel`
- `orchestrator_task_resume`
- `orchestrator_scout`
- `orchestrator_dispatch`
- `orchestrator_delete`
- `orchestrator_subtask_stop`
- `orchestrator_subtask_resume`
- `child_observe`, `findings`, `planner_plan`, and repository worktree controls

The root has no plain `subagents` container while orchestration is active. `orchestrator_dispatch` is the exception for user-requested direct mainline work: it starts one standalone worker in the primary checkout, outside any task or execution slot.

A lead is scoped to one task and has `orchestrator_read`, expectation, plan proposal, subtask, note, and delivery tools. It cannot create, amend, cancel, delete, or arbitrate between tasks.

Child roles receive only their explicit packet, their own history, applicable project resources, and messages routed to them. They do not inherit the root conversation.

## Root

The root owns user communication and cross-task decisions. It clarifies the request with `ask`, splits it into tasks, resolves lease conflicts, and combines conclusions. It does not implement task work itself.

### One root scout

When repository evidence is needed, the root performs one evidence pass before creating the affected tasks:

1. Start one standalone scout with `orchestrator_scout`.
2. Wait for its completed report. The scout belongs to no task and consumes no task slot.
3. If the completion notification is truncated, inspect the persisted findings artifact.
4. Put user-confirmed facts in task creation's `context` and completed scout conclusions in `scoutFindings`.
5. Reuse the relevant conclusions when the same evidence pass produces several tasks.

A concrete request that needs no repository investigation does not require a scout.

The handoff is persisted in the task, the lead assignment request, its initial message, and its structured lead packet. The lead treats it as established starting context. It does not dispatch another scout merely to reconstruct evidence already supplied by the root. A task-scoped scout remains available for a concrete unresolved fact introduced by that task or by a later amendment.

Scout findings are Markdown files under `.vanora/findings/`. Explicit findings and automatically archived final reports share the scout assignment's provenance and remain readable across session branches and later sessions in the project.

## Expectation

A task enters execution in one of two ways.

### Born frozen

When the request is already concrete and the user has confirmed the outcome, the root supplies `expectation` to `orchestrator_task_create`:

- `outcome`
- `done[]`, each checked by `test`, `check`, `diff`, or `manual`
- `assumptions[]`
- optional visuals and file lease

The task is born frozen and enters `ready` or `queued`. Its lead skips drafting and starts execution.

### One lead alignment round

Otherwise the lead drafts from the user's words plus the supplied `context` and `scoutFindings`. It gathers all user-only ambiguities first and submits them as one batched `orchestrator_expectation` question set. Each question explains what it resolves and which done item it affects.

After answers are available, the lead submits the full draft. Only the user's confirmation freezes it. Workers cannot start before the freeze, and a frozen expectation cannot be edited directly.

### Amendment

Every addition or correction after task creation goes through root `orchestrator_task_amend`.

The task keeps its ID, lead, branch, and worktree. If work has started — the task is active or integrating, or a worker has been dispatched — live subtasks stop; the harness waits for their runs to settle and commits leftover changes to the same task branch. The task returns to `drafting`, stale delivery results and task review are cleared, answered questions remain history, and the lead asks only about new or conflicting items before the user freezes the revised expectation.

Amendment never abandons the task and never creates a successor.

## Execution

After the expectation freezes, the lead may use planners and workers.

### Planner

A planner works from the root request, established findings, and its structured packet. It has no file-reading tools. It writes a decision-closed snapshot to `.vanora/plans/<goal-slug>.md`.

Each ready step names exact files or symbols, instructions, scope, constraints, dependencies, acceptance, and verification. An unresolved choice is a root decision, not a choice delegated to a worker. The lead presents the plan with `orchestrator_propose`; workers cannot start from it until the proposal is answered.

A plan dependency releases when its assignment completes. It does not require a per-assignment review.

### Worker

A worker either:

- names a ready plan step with `ref`, or
- receives a direct packet with instructions, writable scope, acceptance, and verification.

The packet is authoritative. Missing or conflicting design input is a blocker, not permission to invent a replacement.

Worker scope also acts as its file claim. Another unfinished task's overlapping claim is refused. On success, the harness records changes outside another task's lease or an explicit user prohibition, then commits any leftover work to the task branch. Other changes outside the task's own lease are allowed but disclosed at delivery.

### Messages, reruns, and supervision

Completion reports route to the owning lead; a lead or standalone scout reports to the root. Agents should finish after dispatch rather than poll.

Messages are persisted per assignment and are ordered and idempotent. Answers, reports, feedback, rulings, and job results steer a running turn or wait for the next run; peer messages wait for the recipient's next turn and never wake it.

A dead running subtask may rerun under the same `subtaskId` with a new assignment and agent. The worktree is preserved. The supervisor reports dead, retrying, silent, pending, and stalled-landing facts to the root; repeated unhandled anomalies reach the user as a pending item.

## Task review

Review happens once per task, immediately before delivery.

The lead dispatches one reviewer subtask without a `ref`. The reviewer reads the task branch's whole cumulative diff against its mainline base and checks it against the frozen expectation. It reports one of:

- `passed`
- `issues_found`
- `incomplete`

Reviewer evidence is plain prose: concrete claims about what was read, what is correct, or what breaks and how. It does not cite validation call IDs and is not merely a rerun of worker commands.

The verdict is stored as the task's review of record. `orchestrator_deliver` refuses unless it is `passed`.

A worker or planner starting new work invalidates the review immediately; settlement also clears any review that described earlier content. An amendment clears it as well. The lead must dispatch a new reviewer after the changed cumulative diff is ready.

There is no per-attempt review gate. Planner and worker dependencies release on assignment completion alone.

## Delivery and landing

After the task review passes, `orchestrator_deliver` prepares the user-facing delivery.

It includes:

- one conclusion for every frozen `done[]` item;
- a passing task-subtask validation call for every automatic item;
- manual items for user confirmation;
- up to three implementation candidates when the lead built alternatives;
- actual renders or structured verification for expected visuals;
- changed files outside the lease;
- recorded out-of-bounds changes;
- delivered but unread task messages.

Review evidence and delivery validation are different contracts: the reviewer owns a source-reading judgment expressed as prose, while automatic delivery items cite recorded passing validation calls.

The pending delivery offers approval or modification. Approval records the done results and runs the landing automatically:

1. register and admit the task branch;
2. rebase it onto the current mainline;
3. fast-forward the mainline to it;
4. complete the task once every done item passed and the branch landed.

There is no separate landing-request approval, post-rebase reviewer gate, or final landing approval.

A rebase conflict aborts the harness operation, preserves the branch's combined change for resolution, returns the task to active work, and tells the lead which files need a worker. A failed rebase or land retreats the landing so the lead can fix the branch and deliver again.

## Pending decisions

A task has at most one unanswered pending item. Pending items cover:

- expectation confirmation and batched expectation questions;
- plan proposals;
- blocked reports that require a human, permission, dependency, or decision;
- delivery approval;
- global supervisor or cross-task decisions.

Each item says what the answer blocks. A newer expectation or delivery draft may supersede its stale draft; unrelated questions and plans are refused while the current item remains unanswered, so the harness never silently drops an answer the user still owes.

Answers take effect in the harness and are routed to the responsible lead or root. The pending view keeps answered history, the current draft, and compatible previous answers.

## Cancellation, resume, and deletion

`orchestrator_task_cancel` stops live subtasks and the lead, supersedes open pending work, releases the execution slot, and moves the task to `abandoned`. The worktree remains. Abandoned tasks are hidden from `/tasks` and the sidebar but remain visible to root state as restorable tasks.

`orchestrator_task_resume` returns an abandoned task to `drafting`. It reuses the existing lead and worktree when available, preserves prior answers, and requires the user to freeze the expectation again. If the worktree was deleted, the root creates a related new task instead.

`orchestrator_delete` is explicit and irreversible at the orchestration level:

- a task may be deleted only when `done` or `abandoned`;
- deleting a task removes its worktree and subtasks;
- deleting a worktree waits for stopping runs and refuses uncommitted tracked or untracked changes; ignored files leave with the worktree;
- its branch is deleted even when it was never merged;
- the sidebar may delete a standalone scout as an unowned agent.

Nothing is automatically deleted when a lead fails or a task finishes.

## UI and visibility

`/tasks` shows active task trees and `/tasks stop` stops running or queued work. The sidebar groups task → worktree → agents, opens read-only child transcripts, and exposes the pending view. Clicking an expanded selected task collapses it; clicking a collapsed task expands it and opens its lead.

Internal IDs such as `t-N` and `s-N` are tool keys. The root and leads address the user with task titles, objectives, and conversational context rather than those IDs.

Interrupting the root turn does not stop child work. Explicit task/subtask stop, cancel, delete, or `/tasks stop` controls children.

## Persistence and restart

Task-store changes, assignment snapshots, inboxes, child references, findings, and plans are persisted. Restore validates the stored schemas and rebinds task leads through their assignments.

A restart marks running or queued assignments as interrupted and never reruns them automatically; resume the task lead or subtask explicitly. The separate queue of confirmed tasks remains durable, and the runtime admits its heads automatically while execution slots are free. Unread inbox entries are delivered again when their assignment next runs. A storage failure rolls back the failed write and closes further dispatch until the runtime is recreated from working storage.

Interactive tree navigation and runtime shutdown stop outstanding work, but child session history remains available.

## Security boundary

Role-specific tool selection, task scope, assignment identity, worktree registration, file leases, and message routing prevent ordinary model calls from changing orchestration roles or crossing tasks accidentally. They are not an operating-system sandbox.

Repository commands and validation scripts execute with the process's permissions. Read-only role writes are detected, reverted where safe, and recorded as violations. Worker changes are constrained by task worktrees, leases, explicit prohibitions, and delivery disclosure.

### Open policy decisions

Two policies are intentionally not decided by this lifecycle refactor:

1. whether scouts and reviewers should be forbidden from all Git commands rather than governed by the current read-only-role controls;
2. whether `child_exec` should share or bypass the task-worktree Git allowance.

The current implementation remains authoritative until those policies are decided. This document does not claim either stricter behavior.

## Turning orchestration off

Interactive orchestration is controlled by `enableOrchestration` and requires `orchestrator_task_create` to survive tool selection. `/orchestrator`, `/orchestrator on`, and `/orchestrator off` update the global setting for newly created runtimes.

With orchestration off, orchestration-only tools and prompt sections are absent. The root is an ordinary agent, and the plain `subagents` tool remains available subject to normal tool selection.

## SDK

```typescript
import { createAgentSession, createOrchestrator } from "vanora";

const { session } = await createAgentSession();
const orchestrator = await createOrchestrator({ session });

try {
  await session.bindExtensions({ mode: "print" });
  await session.prompt("Inspect the parser and report its edge cases.");
} finally {
  await orchestrator.dispose();
  session.dispose();
}
```

SDK hosts must keep the orchestrator alive while assignments run and dispose it before replacing or shutting down the root. See [SDK](sdk.md), [Extensions](extensions.md), and [Session Format](session-format.md) for the underlying APIs and storage format.
