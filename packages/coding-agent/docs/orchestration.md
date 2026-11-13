# Orchestration

Interactive Vanora turns the root conversation into a user-facing orchestrator that runs work as tasks. Print and RPC mode keep their existing behavior; SDK callers opt in with `createOrchestrator()`.

The design is hard at both ends and loose in the middle: the entry (an expectation the user confirmed) and the exit (evidence that can be checked) are enforced by the harness; how a task is split, dispatched and parallelized is left to the models.

## Object model

- **Request**: the user's own words. The root splits one request into one or more tasks.
- **Task**: one expectation, one file lease, one worktree with one branch, one lead, and at most one open pending decision. A task may name a `parentTaskId` (a related request).
- **Subtask**: one unit of work inside a task (`scout`, `planner`, `worker`, `reviewer`). `subtaskId` is stable; the `agentId` running it may change when the harness reruns it (attempt + 1). Tool parameters use `subtaskId`; `agentId` appears only in results and records.

Phases: `queued` → `drafting` → `awaiting_user` → `ready` → `active` → `integrating` → `done`, or `abandoned` (a cancelled task; the user can take it back, which returns it to `drafting`). Only confirmed work (`ready`, `active`, `integrating`) takes one of the 5 execution slots; drafting tasks never do. A sixth confirmed task queues (user priority, then freeze time) and starts when a slot frees.

## Tools

All orchestration tools are flat: one tool does one thing, required parameters are required in the schema, and role- or state-specific requirements are checked at run time with a clear refusal.

Root (`ask` plus): `orchestrator_read`, `orchestrator_task_create`, `orchestrator_task_amend`, `orchestrator_task_cancel`, `orchestrator_task_resume`, `orchestrator_scout`, `orchestrator_dispatch`, `orchestrator_approve`, `orchestrator_delete`, `orchestrator_subtask_stop`, `orchestrator_subtask_resume`, `child_observe`, `findings`, `planner_plan`, and in a Git repository `worktree`. The root keeps its working tools (`bash`, `read`, `edit`), but the plain `subagents` container belongs to non-orchestrator agents: the root delegates only through orchestration. These tools follow the same `--tools`, `--exclude-tools`, and `--no-tools` selection as every other tool. Interactive orchestration is enabled only when that selection keeps `orchestrator_task_create`; otherwise the root stays an ordinary agent.

Lead (scoped to its own task; `taskId` may be omitted): `orchestrator_read`, `orchestrator_subtask_create`, `orchestrator_subtask_stop`, `orchestrator_subtask_resume`, `orchestrator_deliver`, `orchestrator_propose`, `orchestrator_expectation`, `orchestrator_note`, `findings`, `planner_plan`, `todo`. A lead never creates, cancels, amends, deletes or approves tasks.

Child roles (lead included) report with `orchestrator_report` and message peers with `agent_message`.

`subagents` is the execution tool itself, not an orchestration tool: it creates, messages, lists, waits for, stops, closes and deletes plain child agents. Interactive and print sessions without orchestration register it too (still subject to `--tools`/`--exclude-tools`), and so does RPC mode. `create` and `send` return at once and the child's completion arrives later as a new message that starts a turn when the parent is idle; pass `background: false` or use `wait` only when the result is needed before continuing. `delete` closes a child and its own children, removes them from the listing, and records the deletion so a restore never reopens them; the session files stay on disk. Plain children get `agent_message` addressed by session name or id, limited to sessions under the same root. Such a peer message waits for the recipient's next turn; the recipient persists it with its text, so a message still queued when the process stops is queued again when the recipient is reopened. A repeated `messageId` from the same sender is ignored while the original is queued or delivered; one whose original was lost before delivery is delivered with the original text.

`orchestrator_read` resources: `tasks`, `subtasks`, `pending`, `merges` (unlanded branches in landing order with their state and next gate), `health` (supervisor facts, root only), and `task/<id>`.

## Root

The root keeps its working tools (`bash`, `read`, `edit`) and may handle a little of the work itself, but it does not implement tasks. It uses `ask` to clarify a request and split it into tasks, starts standalone scouts with `orchestrator_scout`, and creates each task with `orchestrator_task_create` (title, the user's words, confirmed context, scout findings, optional priority, `parentTaskId` for a related new request, and `prohibitions` the user stated explicitly). For mainline work the user asked for directly, it starts a standalone worker on the primary worktree with `orchestrator_dispatch` — the user's own checkout, under no task, no slot and no git guard; the root confirms in conversation what will change there first. Each prohibition is `{quote, paths[]}`: the quote must be copied verbatim from the request text or creation is refused, and `paths` are files, directories (`dir/`) or globs. Creating a task creates its worktree and starts its lead. The root arbitrates across tasks (lease conflicts arrive as global pending items), routes every expectation change through `orchestrator_task_amend`, and asks the user to approve merge gates with `orchestrator_approve`.

## Expectation

A lead drafts the expectation in two rounds with `orchestrator_expectation`: first from the user's words, then with code evidence from a scout. It holds `outcome`, `done[]` (each with `test`, `check`, `diff` or `manual` and an optional target), required `assumptions[]`, optional `visuals[]`, and the `lease` of files the task will write.

- With `question`, the draft is stored and only the question goes to the pending window; one question at a time, each with context saying what it resolves.
- Without `question`, the draft goes to the user as the confirmation decision; visuals, their drafts and their capture are shown inside it (see [UI expectation](#ui-expectation)).
- Only the user's confirmation freezes the expectation. A frozen expectation is final: `orchestrator_expectation` and `TaskStore.setExpectation` refuse it and point at the root's `orchestrator_task_amend`. Workers cannot start before the freeze.

`orchestrator_task_amend` routes the user's addition or correction; the task keeps its identity, lead, branch and worktree:

- No worker was ever dispatched: the task returns to `drafting` (frees its slot if it held one), the stale confirmation is superseded, answered questions are kept, and the lead is told the user's words, the questions already answered, and to ask only new or conflicting items.
- A worker already ran (or the task is `active`/`integrating`): the task's live subtasks stop first, and once every run has stopped the harness commits what they left in the worktree on the task branch. The lead is not cancelled: it re-enters the expectation round with the amendment, and the user re-freezes.

## Pending decisions

A pending item has `id`, `taskId`, `category`, `kind`, `question`, `options[]` (`label`, optional `effect` and pre-built `branch`), `blocking`, `blocksWhat[]`, `createdAt`, and `answer`. A task has at most one unanswered item: a redraft (a newer `expectation` or `delivery`) supersedes the open item of its kind; anything else (a question, a blocked report, a `plan` proposal, a merge gate) is refused until the open item is answered, so an unanswered question is never dropped (a refused blocked report still reaches the lead). `blocksWhat` names what the answer gates: `开工` for a confirmation, `预期确认` for an expectation question, `按此计划执行` for a plan proposal, `合入` for a delivery, `合入主线` for merge gates, and the blocked subtask's role and objective for a blocked report. When a re-check passes while the task waits on another answer, the lead is told the second merge gate waits; it is raised as soon as that answer comes in, or the lead re-raises it with `orchestrator_approve`. Answers take effect in the harness and go straight to the lead; cross-task answers reach the root as a hidden message that starts a turn.

## Subtasks and leases

`orchestrator_subtask_create` takes `role` and `objective` plus role fields. A worker either names a ready plan step with `ref`, or is a direct implementation with `instructions`, `scope` (the files it writes), `acceptance` and `verification`. The worker's lease is the plan step's `files[]` or the direct `scope[]`; creation is refused when any of those files is in another unfinished task's lease, in addition to the scheduler's one-writer-per-file check. Claims release when the subtask ends. A reviewer names the reviewed subtask in `ref`.

`orchestrator_report` from a child: `blocked` requires `missing` (`human`, `permission`, `dependency`, `decision`) and the `question`; it becomes the task's pending item and is also sent to the lead. A reviewer's verdict cites, for every evidence item, a `validationCallId` recorded on its own assignment; `passed` needs at least one cited call that exited 0 on a stable snapshot.

The supervisor reruns a subtask whose session died while marked running: a new assignment rebuilt from the dead one's full request (worktree, packet, plan link) binds to the same `subtaskId` (new agent, attempt + 1), only then is the old assignment retired and stopped, and the code in the worktree stays. A rerun that cannot be created leaves the subtask on its old assignment and is reported to the root. Other anomalies become facts for the root (`orchestrator_read health`); one left unhandled twice becomes one pending item for the user.

When a worker subtask succeeds, the harness settles it in the task worktree:

1. It lists every changed path (`git status`, untracked files included, both sides of a rename) and records out-of-bounds changes on the subtask. Only two criteria count: a changed file is in **another unfinished task's lease**, or it matches the paths of one of the task's **prohibitions** quoted from the user. A file the expectation never mentioned is not out of bounds; it is only disclosed at delivery. The lead is told about every violation; nothing is blocked.
2. It commits everything (`git add -A`, `git commit`) on the task branch with the message `feat(task): <task title> — <subtask objective>` (`docs(task): …` when only Markdown or `docs/` files changed) and the body `subtask s-N attempt k`. Nothing changed means no commit. The commit SHA, or the failure, is recorded on the subtask as `commit`; a failed commit is unstaged again, the changes stay in the worktree, and the lead is told.

A worker may also commit, rebase or merge itself: inside its own task worktree the git state changes are its normal work (see [Security boundary](#security-boundary)). What the harness still does at settle is commit whatever the worker left uncommitted, so an unfinished step never hides as dirty files.

## Delivery and landing

`orchestrator_deliver` carries the summary and a conclusion for every done item: automatic items cite a passing validation (exited, exit code 0, stable snapshot) from this task's subtasks; manual items are confirmed by the user. Up to 3 `candidates` describe variants the lead built for an ambiguity; each is graded on every done item the same way. `visuals` addresses the expectation's visuals by index with an actual `render` and, for `capture: none`, the required `verification` (see [UI expectation](#ui-expectation)). The user sees three parts: the checks, the candidate choice (summary, files, branch, checks, render beside the confirmed draft), and unexpected changes — files changed outside the lease, allowed and only disclosed. Recorded out-of-bounds changes are listed in their own `out of bounds:` section with the subtask, the files and either the other task's id or the user's quote. Options are one `批准：<label>` per candidate (or `批准`) plus `修改`.

Changed files come from commit SHAs, never branch names: the diff runs from the mainline commit the branch sits on (the landing's recorded `baseSha` after a rebase, otherwise the merge base of the mainline and branch HEADs) to the branch HEAD. Worktree records store the `baseSha` they were created from; a landing records its `baseSha` when it is registered and again when the rebase puts the branch on a new mainline commit; integration resolves the source branch to its HEAD SHA once and rebases onto that SHA.

Approval records every done item, registers the task's branch as a `checked` landing, and starts the two user gates: `landing_request` → rebase the mainline into the branch → reviewer re-check of the changed part → `landing_land` → fast-forward the mainline. A task is done when every done item passed and every branch landed.

The mainline's rebase is the harness's own, so a rebase of the mainline into the branch that conflicts is never left in progress: the harness aborts it and lays the branch's combined change (since its merge base with the mainline) onto the mainline commit as uncommitted edits, with a three-way merge; the branch's previous head stays reachable as `refs/vanora/reapplied/<worktreeId>`. If that applies cleanly the harness commits it and the branch counts as rebased (re-check follows). Otherwise the conflicted files keep their conflict markers, the landing retreats past the first gate and the task returns to `active`; the lead is told the files and has a worker edit them. The worker's success is committed by the harness as usual, and the lead requests delivery again. The harness never commits on a detached HEAD or while a rebase, merge, cherry-pick or revert is in progress in the worktree.

## UI expectation

Before work starts, the lead shows the user the interface it understood: each visual in `orchestrator_expectation` may carry a `draft` (ASCII, text or an HTML wireframe). The harness writes drafts to `.vanora/scratch/<sessionId>/<taskId>/visual-N.(txt|html)` in the repository; `.vanora/scratch/` carries its own `.gitignore` (`*`) so drafts never show up in Git. A task's drafts are removed when the task completes, and the session's scratch directory when the orchestrator is disposed at session end. A draft that does not match the result never blocks anything.

How visuals are captured is declared once per project, bound to the repository root, in the repository root's project settings (`<repo>/.vanora/settings.json`, also when the session started in a subdirectory) as `orchestration.capture` (`mode`: `tui`, `webui`, `screenshot`, `text` or `none`; `source`: `agents-md`, `inferred` or `user`; `confirmedAt`). Resolution:

1. An explicit line in the repository's `AGENTS.md` such as `capture: tui` (also `UI capture:` or `界面采集：`) is the suggestion.
2. Otherwise the project type is inferred from `package.json` and its `dir/*` workspaces: a terminal UI library (`ink`, `blessed`, a package named like `@scope/tui`) suggests `tui`, a web framework (`react`, `vue`, `svelte`, `vite`, `next`, …) `webui`, anything else `text`.
3. The first time a draft with visuals is submitted for confirmation and no declaration is confirmed, the user gets a pending question (`acceptance`, `question`, `blocksWhat: ["界面确认"]`) with the suggestion first; the lead's draft is stored and waits.
4. The answer (`确认`, a mode name, or a sentence naming one) is written to project settings and the lead resubmits; visuals without their own `capture` take the declared mode. Before writing, an untracked settings file is added to the repository's `info/exclude`, so the root worktree stays clean and landings (which require it clean) keep working. If project settings cannot be written (an untrusted project, or a settings file the repository tracks, which writing would dirty), the declaration holds for this session only.

`capture: none` means nothing can be rendered, so `orchestrator_deliver` requires a `verification` for every such visual: `facts[]` (each `{text, file, line}`), `unverified[]` (at least one item), `suggestion` (`achieved`, `doubtful` or `not_achieved`) and the `rationale`. Expectation drafts do not need it.

A confirmed draft and an actual render are shown side by side in two text columns, nothing more: no diff verdict and no blocking. Renders are normalized like goldens first (`normalizeGolden`: ANSI stripped, trailing whitespace trimmed per line, runs of spaces collapsed).

## Deletion

`orchestrator_delete` (and the sidebar) deletes a `task` (only `done` or `abandoned`; its worktree and subtasks go with it), a `worktree` (its subtasks go with it; refused while an unfinished task owns it, another live assignment uses it, or it has uncommitted changes, and all of that is checked before any sub agent stops; the root worktree stays) or a `subtask`. Stopping is asynchronous, so removing a worktree first waits for every run in it that was already asked to stop (for example the subtasks of a just-abandoned task) to end. The sidebar also deletes a sub agent that no subtask owns (a root scout): its session is closed and dropped from the listing, and the row leaves the sidebar; a task's lead goes only with its task. Nothing is cleaned up automatically: a lead that fails to start leaves its worktree, and a restarted task reuses it.

## Plans, findings and worktrees

Planner writes create a Markdown snapshot at `.vanora/plans/<goal-slug>.md` under the project working directory. Writing the same title overwrites its snapshot; a different title that normalizes to the same filename gets a numeric suffix. There is no separate append-only plan database or opaque plan ID. `planner_plan` list returns paginated file references, and inspect reads one full plan. Each step records readiness, exact files or symbols, concrete instructions, scope, constraints, dependencies, acceptance criteria, and verification commands. A step with unresolved evidence or intent names its `rootDecisionIds` and has `needs_root_decision` readiness; that step and its dependent steps cannot be dispatched. Independent `ready` steps remain executable even when another step is blocked. The root resolves each blocker and writes a revised snapshot before dispatching the affected work. Planners must record uncertainty as a root decision instead of asking workers to choose an implementation. Legacy plans without the closed step fields are readable but treated as blocked.

Scout findings are stored as Markdown files under `.vanora/findings/`, so they remain available across session branches and new sessions in the same project. Each file keeps its finding and source task, agent, attempt, and status. List and search return concise paths and titles; inspect reads one full finding. Same-title findings get numeric filename suffixes, and repeated automatic archives with the same archive key reuse the existing file.

The root chooses whether worktree isolation is useful and assigns each agent to a task and registered worktree. Worktree creation is optional: agents can work in the root worktree (often on `main`), and no integration step is needed for that work. `worktree.create` starts a new branch at the selected base ref; multiple tasks may work in the same worktree, and each task's worktree scope is that one assignment. A subagent commits, rebases and merges inside its own task worktree; the harness additionally commits each succeeded worker's leftover changes (see [Subtasks and leases](#subtasks-and-leases)); assignments outside a task are not committed by the harness. To integrate an isolated source directly into the root, call `worktree.integrate` with the source worktree as `sourceId` and `root` as `targetId`; this rebases the root branch onto the source branch without a merge commit. For several isolated sources, the root may integrate each source into itself or create a separate integration worktree when that makes coordination easier, then rebase the root onto the integration branch. Integration refuses active or dirty worktrees. Resolve conflicts in the target worktree and continue its rebase there. Worktree removal keeps the branch and refuses uncommitted or ignored files.

## Review gate

A worker or planner assignment settles only when a review of its current attempt has outcome `passed`. The gate state is `pending` with no review, `stale` when the review targets an older attempt, `failed` for `issues_found` or `incomplete`, and `passed` for a passing verdict. `scout` and `reviewer` assignments settle on completion and are never reviewed.

While a review is pending or stale, dependents of the assignment stay queued. A `failed` review outcome stalls the dependents with an error naming the outcome. The error names the assignment and whether it was never reviewed, invalidated by a new attempt, or reviewed with a non-passing outcome.

A reviewer packet requires `reviewedAssignmentId` naming the worker or planner assignment, `target`, `scope`, `acceptance`, `evidenceRequirements`, and the reviewer assignment must use the reviewed assignment's worktree. Creating a reviewer for an unknown assignment, a scout or reviewer assignment, or a different worktree fails. The verdict is recorded on the reviewer assignment from the reviewer's completion report; recording requires a completed reviewer assignment whose `reviewedAssignmentId` target is also completed, and it rejects a target that has moved to another attempt.

After a non-passing review the lead reworks silently: it resumes or recreates the worker inside the same task, branch and lease, then creates a new reviewer subtask. Any new attempt clears the stored review, so a passing verdict from an earlier attempt can never release reworked work.

Previously persisted completed worker or planner assignments are gated retroactively: they have no review record, so they report as `pending` until a passing review is recorded. There is no exemption and no backfill.


`/tasks` displays task IDs, roles, statuses, and errors. `/tasks stop` cancels running and queued work. Interrupting the orchestrator's turn (Escape) leaves leads and subtasks running; cancel one sub agent with `app.orchestrator.cancelAgent` or everything with `/tasks stop`.

Completion reports wake their recipient automatically: a subtask's report goes to its lead as a steered `report` message (between two tool calls of a running turn, or starting a turn when the lead is idle), a lead's or standalone scout's report goes to the root. The model should finish its turn after dispatch rather than poll. Results include the task ID and agent ID. A large report is capped in the model-facing notification; the original result and child transcript remain available.

## Panel and transcript

With orchestration off the sidebar is a flat list of plain subagent children; the rest of this section describes the orchestrated panel. The right sidebar shows, in order: the orchestrator row (the root session's own state, running or idle, and how many tasks are working, `▶1/3`); the pending row `Pending N ▶` (always shown, also at 0; `· N need you` while some decision actually blocks work); a one-line `Stuck:` health line when the watchdog reports dead, retrying, silent or stalled-landing work (where, and for how long); then the tree. The tree starts with the root worktree and its unassigned agents, then one row per task (`✓done/total` counts the todos of its lead and subtask agents, `✓0/0` without todos; then tokens including the lead, elapsed time and attempts, red above `orchestration.costRedTokens` / `costRedMinutes`), then worktrees no task claims. Expanding a task shows its worktree rows by name; expanding a worktree shows its sub agents and their todos. Worktree ids never appear: an unknown name reads `unnamed worktree`. The footer is a fixed four-cell line — `TTFT`, `CTX`, `TPS`, `CACHE` — for the session you are viewing; when it does not fit, the labels go and all four values stay. In the main view the footer follows the root conversation; while a child's read-only transcript is open it follows that child. The panel has no hint row; its contextual keys show as a status line when it takes focus.

Keys: up/down select, Enter opens (orchestrator row → main conversation, pending row → pending view, task → its lead's read-only session, worktree → expand/collapse, agent → read-only transcript), `app.orchestrator.expand`/`app.orchestrator.collapse` (`right`/`left`) expand and collapse task and worktree rows, `app.orchestrator.cancelAgent` (`x`) cancels the selected sub agent, `app.orchestrator.delete` (`shift+d`) deletes the selected task, worktree or sub agent directly. Escape always interrupts the orchestrator's current turn, from the input, the panel and the conversation pane; it never cancels a sub agent. A click on a task's `▸/▾` toggles it, a click elsewhere on the row opens its lead. Selection and expansion survive refreshes; the cursor only moves when its row disappears.

The pending view opens in the conversation pane like a read-only transcript; the orchestrator keeps running. Left: tasks with an open question (cross-task decisions pinned first), by blocking level then waiting time. Right: that task's answered questions, then its one open question with options (`label — effect`, plus a pre-built branch when there is one) and what the answer blocks. The answer field spans both columns; type an answer or an option number. Each answer is delivered at once. "Same as previous" offers the last answer to a question of the same kind; for delivery and merge gates only when that answer is one of this item's options or a plain confirmation. Escape returns to the conversation; the draft, selected task and previous answers are kept.

Notifications: a desktop notification (subject to the task-completion notification mode) fires when a task's decision starts blocking work — an expectation, question, plan proposal, blocked report, delivery or landing gate whose `blocksWhat` is non-empty while the task has nothing running (global items, such as the watchdog's, always). One notice per task; it is withdrawn when the task works again or the item is answered. The terminal's blocked status mirrors open notices. A settling root turn does not notify during orchestration.

Switch focus between the input, the panel, and the conversation with `app.focus.next` (`ctrl+alt+right` by default) and `app.focus.previous` (`ctrl+alt+left` by default). Focus cycles input → panel → conversation → input, skips a hidden panel, and each pane tints its own border while it owns focus. Clicking a pane also moves focus there. Use `app.session.toggleSidebar` (`ctrl+shift+h` by default) to show or hide the panel; below 100 terminal columns that binding opens the session selector instead. Ctrl+C (`tui.select.cancel`) closes the panel. The read-only transcript accepts only the back binding (`app.orchestrator.agentView.back`) and the standard cancel binding (`tui.select.cancel`, Escape or Ctrl+C by default), and Escape returns to the main conversation instead of cancelling the turn while this view is open. Every other key is swallowed there, so it cannot submit prompts, abort work, or start model runs; the copy shortcut (`app.message.copy`, `ctrl+x` by default) is the exception, because it stays with the conversation pane and copies the selection you made in the read-only transcript. If the back binding is unbound, the cancel binding still closes the view and returns focus to the input.

Root chat hides `todo` tool rows and shows orchestration tool calls (`orchestrator_*`, `subagents`, `child_observe`, `findings`, `planner_plan`, `worktree`) as compact one-line rows; the panel shows each task's and subtask's status. Peer agent messages are compressed to one line, for example `Agent 11111111 → 22222222: parser edge case confirmed`. Other tool calls, user messages, and assistant output render normally. Child transcripts apply the same tool and message rules.

## Child sessions and lifecycle

Child sessions are stored under the parent session's directory: `<sessionDir>/<parentSessionId>/children/`, with the child file named `<timestamp>_<childSessionId>.jsonl`. Child sessions that create their own children use the same layout one level deeper: `<sessionDir>/<parentSessionId>/children/<childSessionId>/children/`. Session listings scan only the top level, so child sessions do not appear in the session list. A fork is written to the session directory of the session it branches from: forking a root session produces a top-level file and appears in listings, while forking inside a child session writes into that `children/` directory and stays hidden.

Subtask status describes one execution, not the agent's lifetime. Cancelling stops work but does not delete the agent history. The host closes its owned child agents when the root session ends: session replacement, shutdown, or `orchestrator.dispose()` stops outstanding work and disposes the children.

Deleting a parent session file also removes `<sessionDir>/<parentSessionId>/children/` (trash first, then recursive removal) after the session file is deleted. If that leaves `<sessionDir>/<parentSessionId>/` empty, the directory is removed too. Cleanup is best effort and does not change the deletion result; a non-empty identity directory stays in place.

## Conversation reuse and context

`child_observe` is optional and only reads child history and tool metadata. Historical declarations and root candidates are not guarantees that a child runtime can use a tool: role policy, live active/callable names, last recorded declarations, and per-call guards are reported separately. Continue an interrupted subtask with `orchestrator_subtask_resume` and give a running one a fact with `orchestrator_note`; create a new subtask only for independent work.

A resumed subtask keeps its `subtaskId`, agent and session history; a harness rerun keeps the `subtaskId` and history of the worktree but starts a new agent.

Children receive only the explicit task packet, dependency reports, applicable project resources, and their own history. They do not inherit the full user conversation. Extensions and model runtimes are recreated independently for each child.

## Messages

Every message delivered into a task's agent is recorded in that assignment's persisted inbox: `{messageId, seq, mode, kind, from?, text, deliveredAt, deliveredTurn, readAt?, possiblyStale?}`. *Delivered* means queued into the recipient's session; *read* means it entered the model's context (the moment the injected message starts in the agent loop). They are separate facts.

One table decides how a message is injected, by kind: the user's answers (`answer`), feedback from above such as `orchestrator_note`, amendments and slot notices (`feedback`), child completion reports (`report`) and questions, integration rulings (`ruling`) and the agent's own finished background jobs (`job`) **steer**: a running turn takes them between two tool calls, never in the middle of one. Peer messages between children (`peer`) **queue**: the recipient reads them at the start of its next turn and is never woken by them. A message to an assignment that is not running waits in its inbox for whatever runs it next; it starts a new attempt only when the sender explicitly continues the work (user answers and rulings to a lead, `orchestrator_task_resume`, `orchestrator_subtask_resume`). A note to an idle lead continues it, because the lead must act; a note to an idle subtask agent waits.

Messages are ordered and idempotent: each has a `messageId` (caller-supplied or generated) and a per-assignment `seq`; a repeated `(assignment, messageId)` is ignored and answers with the original record. The inbox trims the oldest read entries past 100 and never drops an unread one: an inbox of only unread entries grows past 100.

`agent_message {to, text, messageId?}` sends a peer message. Inside orchestration `to` is a `subtaskId`, resolved to its current agent; a non-lead may only reach subtasks of its own task, a lead any subtask under the same root. The runtime binds the sender identity, only the sender's active attempt may send, and messages are task data that cannot create agents or grant permissions. Peer messages count toward a limit of 256 per root conversation.

Session queues live in memory. After a restart every unread inbox entry is queued again into its reopened recipient and reaches it with its next turn. An entry left unread across more than one of the recipient's finished turns (for example a steer cleared by a stop) is marked `possiblyStale`; the redelivered text says so. `orchestrator_deliver` lists, for the task's lead and subtask agents, every message delivered but not read, with the possibly-stale mark. Jobs and cost are not part of the delivery summary: unread `job` entries are left out.

Stopping is asynchronous: cancelling a subtask returns once its state is `cancelled`, without waiting for the run; the run's settled state arrives later as a scheduler `settled` event, and `scheduler.whenSettled(id)` resolves once it has ended. An amendment's handover waits for that before it commits the old task's work and reads its branch HEAD. A background command that outlives 5 seconds becomes a job. In a plain session its result arrives as a `vanora.job.result` message that is steered into a running turn or starts a turn in an idle session. For an orchestration child the scheduler takes the result into the assignment's inbox as a `job` entry: a running attempt reads it between tool calls, a settled assignment keeps it for whatever the scheduler runs next — a finished job never starts a run on its own. `job_output`, `job_kill` and `job_list` only see the calling session's jobs.

## Persistence and stopping

Task requests, assignment snapshots, and child references are stored in session entries. Resuming restores agent identities and histories, but never automatically repeats queued or interrupted work; continue an assignment explicitly to resume it. The task list follows the root's active branch. A fork does not adopt the original root's tasks or agents.

If both an assignment's starting-state write and its failure-state write fail, the current scheduler closes dispatch. Further subtask creation and resumes reject with `Scheduler storage failure; restore storage and recreate the runtime before dispatching work`. Restoring storage or cancelling tasks does not reopen dispatch. After storage is writable, dispose the old runtime and recreate it with the saved root session; restored work never runs automatically and requires an explicit resume. If cancellation or disposal cannot persist state, their promises reject; await or catch them before recreating the runtime.

Interactive tree navigation, resource reload, session replacement, and shutdown stop outstanding work. SDK hosts must stop outstanding work before navigating the root's session tree. Child transcripts are backed by persistent child sessions, so navigating a root branch does not rewind an existing child session's history.

Task scheduling has no cumulative agent-creation quota or concurrency cap. Every independent ready task can start; dependencies, approval gates, and per-child single-run protection still control execution. A dispatch safety fuse allows 256 task dispatches/continuations per root conversation; reaching it rejects further dispatches explicitly. Closing agents, restarting, or moving to an earlier branch does not refund dispatches. Peer messaging retains its separate limit of 256 messages per root conversation. These are runtime safeguards, not a concurrency budget to optimize.

## Turning orchestration off

Interactive orchestration is controlled by `enableOrchestration` (default `true`). `/orchestrator` toggles it, `/orchestrator on` and `/orchestrator off` set it explicitly, and the `Orchestration` row (`enable-orchestration`) in `/settings` edits the same value. All three write the user-level global settings file. The value is read from global settings only: an entry in a project `.vanora/settings.json` is ignored, not merged, so a repository cannot turn orchestration back on. Print and RPC modes never create an orchestrator and are not affected.

The value is read when a conversation runtime is created. It applies to new, resumed, forked, cloned and imported conversations, and to the next process start; the running conversation keeps the mode it started with. `/reload` reloads settings and resources but does not recreate the runtime, so it does not apply a changed value either.

With orchestration off:

- The root registers no orchestration-only tools (`orchestrator_*`, `child_observe`, `findings`, `planner_plan`, `worktree`), and the `orchestration` and `task_state` system-prompt sections are absent. The root is an ordinary agent.
- The orchestration extension is not loaded, so its commands, including `/tasks`, do not exist.
- The `subagents` tool remains available, subject to the same `--tools`/`--exclude-tools` selection. Plain children get `agent_message` and are peers under the same root, not tasks.
- The sidebar lists the plain children as flat rows with their status and todos, without task trees, worktrees, cost or decision queues. Enter opens the child's read-only transcript, `app.orchestrator.cancelAgent` (`x` by default) cancels it, and `app.orchestrator.delete` (`shift+d` by default) closes and removes it. The pending row stays at zero because there are no decisions.
- A closed plain child keeps a readable transcript: when its live session is gone while the read-only view is open, the view reads the child's persisted session file recorded in the parent's `HOST_CHILD` entry, so closing the child does not blank its history.

## Supervision and status

**Rate limits are shared, not per agent.** A process-wide cooldown clock opens a window (60s, or the provider's retry-after hint, capped) whenever any agent meets a rate limit. A retrying agent holds past the window instead of burning its retry budget against a still-open cap. When retries are exhausted anyway, the assignment stalls instead of failing, and the scheduler reruns it automatically once the window closes — with the conversation intact, up to three cross-window reruns. Past that budget the stall is reported to the root and the user decides. A restart does not re-arm the clock; a restored stall waits for the user.

The supervisor reports facts; it never decides that a silence is too long. Every 5 minutes it scans running assignments:

1. **Dead session, status still running.** The child session is gone, closed, or no longer executing while its assignment says `running`. The harness ends that attempt and reruns the same subtask with a new agent (attempt + 1); the code in the worktree stays. A rerun that dies again before making any progress is not rerun; the user is asked instead. A dead lead is reported to the root and not rerun.
2. **Alive, no progress.** No tool call boundary or finished reply since the previous scan, or stuck in model retries. The root gets one fact per episode: last action, time since progress, retry attempt and error. Progress, a note from above, or any change to the attempt ends the episode. A tool call that is still open is the attempt working: it is reported once as a fact (the running tool and how long it has run) and never escalated.
3. **Same anomaly, unhandled twice.** If the next scan sees the same anomaly with nothing handled in between, one global blocking item joins the pending decisions; the attention rule turns it into the user's one notice. When the anomaly ends the item is answered `resolved` and the notice is withdrawn.

The root's read view (`orchestrator_read` resource `health`) shows every fact: silent, retrying or dead subtasks; landings waiting in `requested`, `rebased` or `merging`; the pending backlog (count and oldest age); and worktrees that no unfinished task owns. Each fact carries its source and sampling time. The sidebar's `Stuck:` line shows the dead, retrying, silent and stalled-landing facts.

`vanora status` reads the report each running session keeps under `~/.vanora/agent/status/` (`VANORA_AGENT_DIR` overrides). Reports are rewritten on every change and every minute, and removed on a clean shutdown. Exit codes:

| Code | Meaning |
| --- | --- |
| 0 | healthy |
| 1 | no live process, stale heartbeat of a live process, or runtime error |
| 2 | a component failed |
| 3 | waiting for setup (no model or credentials) |

With several sessions the worst code wins. A report whose process is gone (a crash skipped the clean removal) does not count: it is listed as a stale file that is safe to delete, and only when no live process reports does the check exit 1. `--json` prints the full report. For an external check, run `scripts/vanora-watchdog.sh` from cron every 30 minutes (`*/30 * * * *`). It prints the report and pipes it to `VANORA_WATCHDOG_NOTIFY` when the status is not 0. It never restarts anything.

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

The scheduler exposes `createAssignment`, `sendAssignment`, `inspect`, `list`, `cancel`, `message`, `stopAll`, and `subscribe` for host-owned integrations. Model-facing orchestration goes through the `orchestrator_*` tools above. `createOrchestrator()` requires the session's tool selection to keep `orchestrator_task_create`. `OrchestratorOptions.resolveWorktree` can resolve worktree IDs to child working directories; missing worktrees fail closed. The `Orchestrator` facade also exposes `taskTrees`, `taskStates` (with `working`), `pendingItems`, `answeredPending`, `answerPending`, `healthFacts`, and `subscribeNotices`. `AgentSessionRuntime` accepts an optional `orchestrator` in its factory result and disposes it when replacing the root or shutting down. CLI UI bindings are separate from the SDK scheduler.

## ID naming contract

| Id | Names | Model-facing |
| --- | --- | --- |
| `taskId` (`t-N`) | a task in the task store | yes |
| `subtaskId` (`s-N`) | a subtask; stable across reruns | yes (tool parameters) |
| `agentId` | the child session currently running a subtask | results only |
| `assignmentId` | the scheduler assignment behind a subtask or lead | results only |
| `landingId` (`pr-N`) | a branch waiting to land | yes |
| `pendingId` (`p-N`) | a pending decision | results only |
| `worktreeId` | a registered worktree; people see its name | `orchestrator_delete` only |

Scheduler entries and messages store the assignment id under a literal `taskId` key, and findings and plan provenance store it as `sourceTaskId`.

Persisted keys and `customType` strings are frozen and are not renamed.

Sessions written before the removal may still contain legacy task-group records. They load read-only: restore copies their `plannerPath` and `skipPlanningReason` onto the group's assignments and expands a `dependsOn` that names a group id to that group's assignment ids. The legacy records are then ignored.

## Security boundary

Tool selection and authenticated message routing prevent ordinary model calls from changing roles or creating recursive agents. The reviewer's fixed command profiles are an argument allowlist, **not an operating-system sandbox**. The check profile avoids Biome's auto-write mode, but approved test files and project scripts execute repository code with this process's permissions; they may have side effects. Other trusted extensions and host-owned tool implementations also execute in-process, and workers with shell access have the environment's normal permissions. No filesystem/network isolation or general read-only guarantee is provided by this scheduler.

Irreversible git is guarded for every child role, scoped to where it runs, and the criterion is the worktree boundary: inside the subtask's own task worktree its git is its normal work — `commit`, `reset`, `clean`, `restore`, `stash`, `rebase`, `merge`, `checkout` (any branch, since a checkout only changes that tree's HEAD and files), the equivalents `pull`, `am`, `cherry-pick`, `revert`, and creating branches or tags. Refused is exactly the work whose effect reaches beyond the tree: `push` (publishes beyond the repository) everywhere, `update-ref` on any ref other than the subtask's own branch, deleting or force-moving branches other than its own (`-d`/`-D`/`-f`; renaming and copying are refused because they would leave the task's branch name stale), mutating tags (shared), managing worktrees (`worktree` except `list`), and changing state shared by every worktree (`remote` changes, `config` writes, `reflog expire`/`delete`, `filter-branch`/`filter-repo`, `gc --prune`). Work assigned to the primary worktree runs under no guard at all. An allowance never follows a path redirect (`-C`, `--git-dir`, `--work-tree`, `--super-prefix`) out of the worktree. The guard finds the subcommand past git's global options (`-C`, `-c`, `--git-dir`, `--work-tree`, `--no-pager`, `--namespace`, …), refuses aliases defined with `-c alias.*`, and looks through wrappers that would hide git: `env` (including `-S`), `sh`/`bash` `-c`, `eval`, `xargs`, `nice`, `nohup`, `timeout`, `command`, `exec`, `sudo`, `find -exec` and similar. `child_exec` (argv, `shell: false`) checks its argv read-only, without the allowance; every child session additionally carries a tool-call guard that checks every tool call carrying a command — a `command` or `script` string (`bash`, `powershell`, …) or an `argv` array — tokenizing the command line (separators `;` `&&` `||` `|` `&` and newlines, `$( )`, backticks, subshell parentheses, heredoc bodies skipped; for shells other than `bash` PowerShell backtick escapes are read through too) and refuses the call with the reason. Variable expansion is not evaluated, so the guard is a strong default, not a sandbox. Plain subagents an orchestration child opens with `subagents` (at any depth) carry the owning assignment's git scope, resolved per call so a scope never outlives the assignment that earned it, also when reopened after a restart.

Read-only roles (scout, reviewer) run commands through `child_exec`. Before each command the harness snapshots the worktree's dirty files with a content hash; afterwards a newly modified tracked file is restored from HEAD, a newly created file (untracked, added, or a rename's new side) is deleted with the directories it leaves empty, a rename's old side is restored, and an already-dirty file whose content hash changed — or that the command cleaned — gets its earlier content back. A dirty file that went clean while HEAD moved, or with its content unchanged, was committed (the harness settling a worker in the same worktree) and is neither a violation nor written back. The command, the files and the time are persisted on the subtask as a violation, and the run continues. While a worker runs in the same worktree the changed files may be the worker's, so they are recorded (`reverted: false`) and left in place.

See [SDK](sdk.md), [Extensions](extensions.md), and [Session Format](session-format.md) for the underlying lifecycle and persistence APIs.
