# Subagents

Vanora loads TOML and frontmatter Markdown subagent definitions from
`~/.vanora/agents/` and `<workspace>/.vanora/agents/`. Project definitions
override user definitions, and both override built-in roles (`general`,
`worker`, `explorer`, `planner`, `reviewer`).

Model-facing tools:

- `agent`: start a single task, parallel `tasks` array, ordered `chain`, or
  `resume` an existing task ID (with optional follow-up `task`). Returns the
  task ID once registered so the parent can continue while the children run.
- `task_list`, `task_get`, `task_stop`, `send_message`: inspect, stop, and
  message tasks.
- `list_agents`: list available roles.
- `agent_workspaces`: list, preview, integrate, discard, or defer the
  [changes](#integrating-changes) that isolated children delivered.

## Definitions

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

- `name` and `description` are required.
- `tools`: allowlist (empty inherits the parent's full non-orchestration toolset,
  letting custom roles define either full-capability preset workflows via
  `developer_instructions` / Markdown body or narrowed tool-specific specialists).
  `disallowed_tools` is subtracted afterward.
- `isolation`: optional role constraint (`direct`/`none` or `worktree`, unset by
  default). Built-in roles define no isolation constraint; callers must
  explicitly pass `isolation: "direct"` or `"worktree"` on every task, and a
  custom role that sets `isolation` rejects calls requesting the other mode.
- `permission_mode`: `default`, `accept-edits`, `plan`, or `read-only`.

Starting child runs, stopping them and managing Team tasks are parent-only capabilities.
Child roles with the appropriate tools can inspect runs and send messages by task ID.
Forking a context does not grant additional tool access.

## Role models

Run `/role-models` (or `/role-models <role>`) in a local TUI to assign a model
override to any built-in role (`general`, `explorer`, `planner`, `reviewer`,
`worker`) or custom role. Choose **Inherit** to clear an override. Overrides
save to `subagents.roles.<role>.model` in `~/.vanora/settings.json` and apply
to new subagents.

Precedence: role TOML `model` → project role setting → user role setting →
`subagents.model` → parent model. Bare model IDs reuse the parent provider;
`provider/model` selectors can target another configured provider.

A new `agent` invocation can also specify a `model` selector at the top level
or per item in `tasks`/`chain`. Every task requires both `agent` (a peer role
from `<available_subagents>`) and `isolation` (`"direct"` or `"worktree"`);
`model` is optional. A resumed run keeps its saved model.

## Permissions

Children inherit the parent's permission axes (`sandbox_mode`,
`approval_policy`, automatic review) and permission rules. A sandboxed parent
gives each child an isolated sandbox; an unconfined parent gives unconfined
commands. Each child's system prompt reflects what its executor actually
enforces. Children do not inherit [additional sandbox permissions](sandbox.md#additional-sandbox-permissions) approved
for a parent command.

## Roles and execution modes

A child carries out work assigned by the parent under a selected `role`. Its
role supplies instructions, tool access, optional isolation constraints, and
model settings. Its context can start fresh or fork from the parent. All roles
in `<available_subagents>` are same-level peers matched to the delegation
intent:

- **`general`**: all-capable superset inheriting the parent's full
  non-orchestration toolset (including configured MCP servers and
  `computer_use`), suited for autonomous end-to-end objectives, builds,
  packaging, runtime or external-tool operations, and multi-stage closures.
- **Built-in specialists**: `explorer` traces code read-only, `planner`
  produces read-only plans and task breakdowns, `worker` implements scoped code
  changes, and `reviewer` inspects diffs/branches read-only for defects and
  missing tests.
- **User/project custom roles**: `.toml` or frontmatter `.md` roles defining
  preset workflows or specialized tool/model combinations, chosen when an
  assignment matches the role's description.

Call the built-in `planner` when you want a plan or help making a decision. It
reads the working tree in place and can compare designs, plan an investigation
or migration, or outline implementation and verification. When delegation is
useful, include the available roles and constraints so it can propose tasks,
dependencies, independent work, and expected results.

For a standalone text plan, pass this input to `agent`.

```json
{
  "agent": "planner",
  "isolation": "direct",
  "task": "Plan the settings migration, including verification and rollback."
}
```

Read the plan with `task_get` using the returned task ID.

Vanora provides three complementary multi-agent layers (distinct from
`codemode`, which batches deterministic tool calls without spawning child
models):

- **Direct dispatch (`agent`)**: session-owned single background tasks, flat
  parallel `tasks` batches, or fixed linear `chain`s. Every task selects a peer
  `agent` role (`general`, a built-in specialist, or a custom role) and chooses
  `isolation` (`"direct"` or `"worktree"`) explicitly.
- **Procedural orchestration (`workflow`)**: session-owned JavaScript control
  flow (`await agent({...})`, `parallel`, `pipeline`, conditionals, loops,
  retries, structured `schema` handoffs) driving subagents across dependent
  stages without round-tripping through the parent context at every step.
- **Team collaboration (`team_*`)**: independent peer sessions (including
  across repositories) with their own persistent contexts, permissions, and
  subagents/workflows, coordinated through a shared dependency task board and
  session mail. Board status is maintained separately from execution.

One session can coordinate several children without a shared board. Each
assignment can carry the same interface requirements and its own `owns`
paths. The parent receives the results and remains responsible for integration
and verification. Each child adds model usage and handoff costs.

For bug fixes, built-in implementation roles define scope by the condition that
failed and the paths that share it. Verification follows the same regression
before the fix, with the fix, and with only the fix removed. The reviewer
assesses remaining paths to the invalid state, case-specific exceptions and the
evidence that the regression detects the original defect.

## Team sessions

In the TUI, `/new` opens another independent session. A session can also open
one for itself with `team_session_create`, which starts a teammate in the
session's team. `/team join` joins the workspace team, which linked Git
worktrees share by default. Sessions in separate repositories or clones on the
same host can join the same named team with `/team join <name>`. Each team has
its own board. Switching teams doesn't move existing tasks. `/team leave` ends
the current membership, and it
is the only thing that does: a session stays a member of its team after its
session is closed and after the Core restarts, and opening the session again
returns it to its team. `/new` and forks keep the membership of the
conversation they leave behind; the new or forked conversation joins a team of
its own when asked.

`/resume` lists the sessions of a team with the team's name, including those
that wait for their first message and closed sessions that saved a
conversation. A teammate created with `team_session_create` is saved at once,
so `/resume` lists it with its team. Search for the name to find them all.

An agent can start a board even when no other members are listed. Creating,
claiming or updating a task, or sending a team message, registers the current
session in its workspace team if it hasn't joined one. Listing sessions or
tasks does not register it. Child agents stay under their parent session.

The user state database stores each team's membership and task board.
Mailboxes live under `<data>/team/teams/`. Each member entry records its name (or first-message
prefix), `workspace` path, and whether the member is `working`, `idle` or
`offline`. Members are removed on leave, and when their session is deleted from the
Core. When a member's session closes or its
process exits it goes `offline`: its mail is kept until it is back, and its
`in_progress` shared tasks return to `pending` with `owner` cleared. In server
mode, a session in a team is never reclaimed while idle, even one that has
nothing saved.

- `team_session_list` lists teammates (without joining) along with their
  `workspace` path.
- `team_session_create({name?, workspace?, task?})` opens a teammate and
  returns its session ID. The teammate joins the team this session is in,
  joining its workspace team first if this session is in none. It is an
  ordinary session with its own tools, permissions and agents. `workspace` is
  the directory it works in and defaults to this session's directory; `name`
  is how it reads to its teammates; `task` is delivered as this session's
  first message to it, and without one it waits for work. Only a session's
  own agent can create teammates: child agents cannot. It needs a Core that
  runs sessions and reports when there is none. Its permission class is the
  same as starting a subagent (`agent`).
- `team_task_create` creates an unowned pending task. `depends_on` lists
  prerequisite task IDs. Notes in `details` are stored on the board, not
  included in `team_task_list` or automatically sent to children.
- `team_task_claim` takes an unowned pending task for the current session
  once its dependencies are complete. `team_task_update` can assign `owner`
  by the ID of an online member from `team_session_list`. Direct assignment does
  not check dependencies, notify the owner or start execution.
- `send_message` with `session` sends a message (`steer` default, or
  `follow_up`), prefixed with `[Team message from <label> (<id>)]:`. Working
  sessions drain messages at turn boundaries; idle sessions with background
  input enabled wake automatically on non-`stop` messages (otherwise reading on
  their next turn). User-sent messages via `/team message` or the sidebar write
  to Vanora's data directory directly.
- A teammate who already owns a board task can share work it delegated with
  `team_task_update({id, dispatch})`. The optional `dispatch` field accepts
  a whole dispatch or one child reference, including a child task ID reported
  by a workflow. The workflow's own `run_id` is not a dispatch reference.
  `team_task_list` shows linked subagents' progress, results and errors to
  teammates. The session that dispatched them controls their messages,
  cancellation and resume. Completing a run does not complete the board task.

## Ultracode mode

By default, Vanora keeps subagent and workflow orchestration tools deferred
behind `tool_search` (in compact tool exposure) and handles small or closely
coupled work directly, delegating when the task calls for parallelism or
isolation.

Enable **Ultracode mode** for aggressive, high-fan-out multi-agent
orchestration:

- CLI: `vanora --ultracode` (works in headless, JSON, RPC, server, and TUI
  modes)
- TUI: `/ultracode` (toggles on/off), `/ultracode on|off|status`, or toggle
  **Ultracode** in `/settings`
- Settings default: `{"ultracode": {"enabled": true}}` in `settings.json`

While Ultracode is active, orchestration tools (`agent`, `workflow`,
`task_list`, `task_get`, `task_stop`, `send_message`, `list_agents`,
`agent_workspaces`, and `todo`) are exposed directly without a `tool_search`
turn, and the parent agent proactively fans out concurrent subagents (matching
peer roles—`general`, built-in specialists, or custom workflow roles—to each
task and choosing `isolation: "direct"` or `"worktree"` explicitly) and
procedural `workflow` pipelines for investigation, implementation,
builds/packaging, and independent verification while keeping its own context
focused on decomposition, synthesis, and coordination.
Ultracode state persists with the session across resumes and tree navigation,
and adapts to read-only parallel investigation when Plan mode is also active.

## Background tasks and persistence

Up to 16 tasks per `tasks` batch (8 polled concurrently per batch) or `chain`,
16 active background invocations, and 32 concurrent child agents can run per
session (exceeding the cap fails before creating a worktree). Subagent runs
persist atomically under `<workspace>/.vanora/subagents/`:

- `tasks.json`: up to 64 records (oldest terminal records and their companion
  files are pruned first; summaries/results capped at 4,000 characters).
- `checkpoints/<task_id>.json`: resumable step checkpoints.
- `history/<task_id>.jsonl`: owner-readable append log (rewritten from the
  bounded in-memory history once past 4 MB and on completion).

The child starts after the initial save, so an abrupt exit before that save
can lose queued work. If a resume reports that the task store is busy, retry
the same resume.

Children with their own worktrees run at most two builds at a time. Another
`cargo`, `rustc`, `make`, or `ninja` build waits until one of them has ended.
Commands that keep running, such as `cargo run` or `make serve`, do not count.

In memory, each agent keeps up to 400 history entries (~768 KB): messages/replies
capped at 16,000 chars, tool results at 12,000 chars (head + tail), and tool
argument strings at 8,000 chars.

`task_get` returns status, effective `cwd`, `owns` paths, current activity,
last event, and completed steps; optional `timeoutMs` (capped at 1,000 ms)
waits briefly without cancelling the task. Live parent sessions receive the
output or error when a background subagent started from the agent loop settles.
A child completes when its current turn produces a final answer. An empty
answer, a response cut short by the model's output limit, or a provider error
that could not be recovered is reported as a failure with a reason.
Worktree branch/path metadata lives in the `subagent-worktrees` delivery
manifest.

Reported usage from child model turns and compactions appears under
`subagent` in the originating session's `/session` cache breakdown. A child
that finishes after a fork still reports to the session that launched it.
Reading a task result again does not add usage. Older runs without saved
usage records cannot be included retroactively.

Closing a local session stops unfinished background work and saves it, which
can take up to 20 seconds. In the TUI, press `Ctrl+C` to exit at once. An
explicit stop leaves the selected agents `cancelled`, even if the session
closes before they finish stopping. Disconnecting from a running server leaves
its agents running.

A stopped child has 10 seconds to end by itself. Vanora then kills the commands
in its worktree, and ends the child 20 seconds later. If a background child
makes no progress for 10 minutes, the parent is told once and decides what to
do. Waiting for your approval does not count.

A text or JSON run (`vanora -p`, `--mode json`) waits up to 30 minutes for the
background children and workflows it started, and gives the parent their
results before it ends.

On the first turn after reopening a trusted session, Vanora tries to resume
interrupted background `agent` tasks from the current branch under their
original IDs. Opening history alone starts no work. Completed, cancelled and
failed children stay stopped. Vanora reports resumed and deferred tasks to
the parent, along with results that arrived while the session was closed and
changes that are not integrated yet. Check deferred tasks for conflicts,
missing checkpoints or unfinished tool calls before proceeding. A tool may have
changed files even if its result was never recorded.

Use `task_list` to find run IDs and `task_get` to check individual children.
Use the subagent reference from `task_get` in `agent`'s `resume` field to
continue a failed, cancelled, or interrupted child. The child keeps its
original assignment, saved conversation, and worktree. Parallel siblings can
continue while it resumes. A chain must settle before one of its members can
resume because the members share a checkout and depend on earlier results.
A completed child requires an explicit follow-up in `task`.

Resuming a child whose worktree was kept can move its branch back to its own
last commit. Vanora refuses that while the branch is checked out or has commits
that somebody else added, and names the commits and how to keep them.

Passing the dispatch ID instead resumes its remaining children in their
original order, using the saved results of completed members. Unfinished
tool calls are reported as interrupted in the resumed conversation.

## Working directory and isolation

Each task accepts optional `cwd` (absolute or relative to the session
directory) and requires `isolation`:

- There is no default `isolation` on built-in or omitted-isolation subagents;
  the caller must explicitly decide on every task:
  - `isolation: "direct"`: operates directly in place in `cwd` (including
    non-Git directories and keeping build, packaging, or test outputs on disk).
  - `isolation: "worktree"`: creates an isolated Git worktree checkout and
    returns changes as a branch and diff for `agent_workspaces`.

External `cwd` paths follow the session's permission policy (waiting for
approval if prompted). Ignored files listed in `.worktreeinclude` at the repo
root are copied into new worktrees.

Git cannot store a nested repository without a commit, or on Windows a file
with a reserved name such as `nul` or `aux.c`. A child does not see such files
in your checkout, and does not deliver its own. Its result names them.

In a partial clone (`git clone --filter`), the history in a child's worktree
starts at your current commit. Files that a sparse checkout leaves out are
fetched from the remote, which has to be reachable for that.

When a child completes, Vanora commits its remaining changes to its branch
(`vanora/subagent/<id>`), saves a patch, and removes the worktree. Ignored
files, such as build output, are removed with it. A child that changed nothing
leaves no branch either. The branch stays until the changes are integrated or
discarded. A follow-up before that recreates the worktree from the branch. A
follow-up after the changes were integrated starts from your current files.

The worktree stays on disk if:

- The child failed or was cancelled or interrupted, so it can resume.
- The worktree holds work the branch cannot, such as edits inside a Git
  submodule, a nested repository, a stash, or commits on another branch. The
  result names the reason.
- The child is a [workflow](#workflow) step. When the workflow completes, what
  later steps changed in the worktree is added to its branch, and the worktree
  is removed.

If more than 15 worktrees of a repository could be recreated from their
branches, Vanora removes the oldest of them when it creates another.

### Integrating changes

Vanora never merges a child's changes by itself. The parent decides, using
`agent_workspaces` with the child's task ID or reference:

| `action` | Effect |
| --- | --- |
| `list` (default) | Lists changes and worktrees that are not settled |
| `preview` | Shows what each file would do, and where it conflicts |
| `integrate` | Merges the changes into the current files without committing |
| `discard` | Drops the changes |
| `defer` | Keeps them, with a `reason`, until the session reopens |

Integrating compares the child's changes with your files as they are now, so
uncommitted work is kept. If any file conflicts, nothing is written. Pass
`paths` to take only some files, or `conflicts: "markers"` to write the
conflicting files with conflict markers. The changes then count as integrated
once the markers are gone. `Write` and `Edit` permission rules apply to every
file, and approvals show them as `integrate_agent_changes`.

Merging a child's branch with Git also merges a snapshot of your uncommitted
work, which the branch includes. Private files, such as `.env.example`, `*.pem`,
and `*.key`, are missing from the child's worktree even if the project tracks
them. The branch still has them as you last committed them, so neither way of
integrating deletes them.

After `integrate` or `discard`, the worktree and branch are removed. The branch
stays if you are on it, or if somebody else added commits that no other branch
has. If another worktree has it checked out, it is removed once that is over.
The patch is kept for 14 days.

Before the parent stops, Vanora reminds it once of changes it has not settled.
It does not count changes that your files already contain, whether they were
merged with Git or by hand, and removes their branch as well. Deleting the
child's branch drops its changes. The agents sidebar shows how many are left.

Vanora also cleans up what no session takes care of, in all repositories:

- The branch of changes that you merged after their session closed is removed.
- A worktree whose process died is kept so that the child can resume.
- Unfinished work that nobody resumed for 14 days is put on its branch, and the
  worktree is removed.
- Worktrees of a repository that has been gone for 14 days are deleted.

These settings go under `subagents` in `settings.json`:

- `promptIntegration` (default `true`): remind the parent of open changes.
- `stallNoticeMinutes` (default `10`): how long a background child can go
  without progress before the parent is told. `0` turns the notice off.
- `retentionDays` (default `14`, user settings only): how long patches and
  unfinished worktrees are kept.

## Messages and task options

`send_message` queues in-memory input for a running task (lost on restart;
rejected on finished/cancelled/restored tasks):

- `steer` (default): drained at the next turn boundary (does not abort an
  in-flight request).
- `follow_up`: drained when the child would otherwise stop, starting another
  turn.

Parallel runs share one inbox; whichever child reaches a boundary first
consumes a message addressed to the batch. `task_get` also lists references
for its children. Use a child's reference in `task_get`, `send_message`, or
`task_stop` to read its result, direct input to its own inbox, or stop just
that child. A child can report its result while siblings are still running.

Each task in `tasks` or `chain` requires `task` and `isolation` (`"direct"` or
`"worktree"`); `agent` (role) and `model` are optional per task (omitting
`agent` runs a full-capability general-purpose subagent). Build new task
objects when delegating from a checklist. A batch with unknown fields is
rejected before any child starts. Use the reported paths to correct the full
batch and submit it again.

Per-task options:

- `owns`: repo-relative paths/prefixes injected as `<owned_paths>`, shown in
  `task_get` and sibling rosters, and preserved across `resume`. Overlapping
  paths between parallel lanes or active tasks emit a non-blocking warning
  (sequential `chain` steps share one branch).
- `context`: `"fresh"` (default) or `"fork"` (starts from the parent
  conversation).
- `schema`: JSON Schema object constraining the final response; invalid JSON or
  schema mismatches fail the task.

### Agents sidebar and page in the TUI

`/sidebar` (`Ctrl-B`) toggles the agents sidebar (`/sidebar close` closes it).
On terminals at least 100 columns wide it opens automatically while a subagent
or background workflow runs, closing once idle unless opened manually. It also
opens automatically whenever the session is in a team, even when no other
member is open. On narrower terminals, the status band shows active counts and
focusing opens a full page.

The working row shows the number of background shell commands still running
in the current session, even with the sidebar open. `Bash ●2` means two
commands are running. Reading their output does not increase the count.
The count disappears when the last command exits. Each Bash card shows
its command's result. The agent can list running and recently exited background
shell sessions with `ps`, then use `write_stdin` with a returned session ID to
read output, send input, or stop one.

```text
╭─ Agents · 3 working · 1 new ─────────╮
│ RUNNING ────────────────────────── 3 │
│ ▸ ● fixer: Even out the footer g… 40s│
│   ↳ edit crates/vanora-tui/src/widge…│
│   ● batch 3 agents: Revie… 1/3 1m 35s│
│   ├ ▾ ● reviewer               1m 35s│
│   │ │ › Review the status band layout│
│   │ │ ✓ Grep gauge_spans             │
│   │ │ ● Bash cargo test -p vanora-tu…│
│   ├ ▸ ✓ explorer               1m 16s│
│   └ ▸ ◌ tester                       │
│   ◆ Status band review · merge 1m 02s│
│                                      │
│ TEAM · vanora ──────────────────── 2 │
│ ● Code reviewer               working│
│   ↳ Review the status band change    │
│ ○ Fix the flaky retry test       idle│
│   ↳ in vanora-retry                  │
│ board 1 active · 1 open · 1 blocked  │
│   ● Review the status… Code reviewer │
│   ○ Write the changelog              │
│   ! Fix the CI cache          blocked│
│                                      │
│ FINISHED ───────────────────────── 1 │
│ ▸ ✓ docs: Update the change… • 1m 00s│
│ ↑↓ select · ⏎ open · space preview   │
╰──────────────────────────────────────╯
```

Sections (omitted when empty):

- **RUNNING:** active subagents (foreground and background) and workflow runs
  (with their child runs nested), newest first. Press `Space` (or click `▸`)
  for an inline conversation preview.
- **TEAM:** other members in the joined team and the open shared task board.
- **FINISHED:** completed runs (`•` marks unread completions).

| Key | Sidebar | Agent page |
| --- | --- | --- |
| `Ctrl-B` | Open/focus sidebar or return focus to prompt | Same |
| `↑`/`↓`, `j`/`k`, `PgUp`/`PgDn`, `Home`/`End` | Select entry | Scroll |
| `n`/`p`, `Tab`/`Shift-Tab` | — | Next / previous entry |
| `Enter`, `→` | Open entry in a tab; for a teammate, its session | Expand/collapse focused entry or open nested run in a tab |
| `Space` | Toggle inline conversation preview; for a teammate, open its page | Same as `Enter` |
| `o` | — | Open the team session itself |
| `e` | — | Expand/collapse all entries |
| `[` / `]` | — | Previous / next agent in sidebar |
| `s` | Steer selected run or team session | Same |
| `f` | Queue follow-up | Same |
| `x` `x` | Stop run or workflow (confirm within 3 s) | Same |
| `r` | Refresh workflows and team | Reload workflow or team session |
| `Alt+C` then `Ctrl+X` | — | Focus and copy full diagnostic text |
| `Esc` | Return focus to prompt | Unfocus entry → parent page → sidebar |

Double-click a sidebar entry or press `Enter` to open it in a tab beside its
session. Opening it again selects the same tab. Each tab remembers its scroll
position, expanded entries, and message draft. Use `Ctrl+Tab` and
`Ctrl+Shift+Tab` to switch tabs. `Esc` goes back and leaves the tab open.
`Ctrl+Shift+W` or the tab's `×` closes the view and leaves the run working.
Closing the session closes its agent tabs too.

Agent pages show incremental live updates beside the sidebar and follow
the **Fullscreen scrollbar** setting:

- **Single agent:** metrics and full ordered history (turns, prompts,
  reasoning, replies, collapsible tool cards, streaming command output).
- **Multi-agent run:** per-agent overview plus combined caller result.
- **Workflow cell:** spawned child runs and output grouped by `phase()`.
- **Team session:** status, workspace, owned tasks, and latest ~160 saved
  session entries (from the shared session store; updated at message
  boundaries).

Approval and `ask` prompts always receive keyboard focus first, then return it.
Steering, stopping, and history reads execute immediately even during an active
parent turn (remote tabs use `send_subagent_message`, `stop_subagent`,
`get_subagent_history`, `get_workflows`, `stop_workflow`, `get_processes`,
`get_team`, and `get_team_session`).

## Workflow and web tools

### `workflow`

Runs a JavaScript orchestration script in its own worker pool (up to 64 runs
retained per session; see `workflow.workers` in
[worker pool settings](codemode.md#sandbox-and-limits)). The prelude provides
`agent`, `parallel`, `pipeline`, `phase`, `args`, and read-only file/web tools
(isolated from CodeMode's `store`/`load` and `models`). Set an overall deadline
on line 1 via `// @options: {"timeout_ms": 120000}`.

- `await agent({ agent: "reviewer", isolation: "direct", task: "Review the changes" })`
  waits for the reviewer. `await agent({ task: "Build and verify package", isolation: "direct" })`
  runs a full-capability general-purpose subagent. The helper takes one task
  object requiring `task` and `isolation` (`"direct"` or `"worktree"`).
- `await parallel(steps.map(step => agent(step)))` takes an array of promises
  and returns results in input order. Failed steps return
  `{ status: "failed", error }`. `await pipeline(steps, step => agent(step))`
  maps steps in order, waiting for each result before starting the next.
  `steps.map(agent)` is also supported.
- `ALL_TOOLS` lists callable tools with their `name`, `description`, and
  `inputSchema`. Put tool inputs in one object, as in
  `await tools.read({ path: "notes.md", offset: 2 })`. Omit the argument for
  calls that accept an empty object, such as `await tools.ls()`.
- Every `agent({...})` step must pass `isolation` (`"direct"` or `"worktree"`)
  explicitly; optional `cwd` selects the step's directory.
- A single `agent()` call with `schema` returns the validated JSON value; if a
  worktree step modifies files and returns an object, Vanora attaches
  `_worktree` (`branch`, `path`, `patch`, `source_snapshot`, `changed_paths`)
  so later stages (such as a review/repair loop with `cwd` +
  `isolation: "direct"`) can target that branch. The worktree at `path` is
  removed when the workflow completes. Its result then lists the changes to
  [integrate](#integrating-changes). A failed or cancelled run keeps the
  worktree for `resume`.
- Saved conversations persist workflow records (`wf-<uuid>`), scripts, `args`,
  completed `agent()` outputs, and child task IDs. Interrupted runs never
  auto-restart on reopen. Call `workflow` with `action: "resume"` and `run_id`
  to continue a `cancelled`, `interrupted`, or `failed` run in place: finished
  `agent()` steps replay saved outputs and incomplete steps resume their child
  subagents and worktrees.
- Explicit `background: true` calls return a launch receipt to the script.
  The workflow waits for those children before settling and reports their
  results and failures. Replay reads the settled outcome or resumes the
  child's saved work.
- Actions: `status` (latest phase + child task status), `result` (supports
  `yield_time_ms` and returns completed steps while others run), `cancel`
  (also triggered by `Esc` on the initiating turn; transitions `cancelling` →
  `cancelled` while retaining collected results).
- Live sessions receive the workflow's completed text or error automatically.
  Use `result` to retrieve images from a completed run.

A script can call `planner` when it needs to decide how to split work. Supply a
`schema` for the part of the plan the script will consume. This example asks
for independent read-only assignments and runs them in parallel.

```javascript
const tasks = await agent({
  agent: "planner",
  isolation: "direct",
  task: "Plan independent checks of the settings change. Use explorer to trace code and reviewer to inspect the diff. Include an expected result in each task.",
  schema: {
    type: "array",
    minItems: 1,
    maxItems: 2,
    items: {
      type: "object",
      properties: {
        agent: { type: "string", enum: ["explorer", "reviewer"] },
        isolation: { type: "string", const: "direct" },
        task: { type: "string", minLength: 1 },
      },
      required: ["agent", "isolation", "task"],
      additionalProperties: false,
    },
  },
});
return await parallel(tasks.map(task => agent(task)));
```

### `image_generate`

Sign in to a provider that offers image models (for example `/login vanora`
or `VANORA_DEV_API_KEY`). Ask the agent to
“generate a landscape illustration of a quiet lake and save it to `assets/lake.png`”.
The tool sends the prompt to a configured image provider and may incur
charges. Keep private information out of the prompt.

`prompt` and `path` are required. `model` selects one provider's image model
by ID; when omitted, the first available image model is used. You can
request a pixel `size` such as `1536x1024` and a `quality` of `auto`, `low`,
`medium`, or `high`. Each call creates one new PNG in a local workspace and
reports its actual dimensions. Existing files are never overwritten.

`Write` and `image_generate` permission rules apply to the destination.
Plan and read-only modes block the tool. CodeMode's
[image model calls](codemode.md#image-generation) are separate and return
image blocks to the script.

### `web_fetch` and `web_search`

`web_fetch` fetches an HTTP(S) URL without a system proxy, validates resolved
addresses on every hop (rejecting localhost, private, and link-local
addresses), caps responses at 2 MiB, and converts HTML to text.

`web_search` selects a backend from `VANORA_SEARCH_PROVIDER` and normalizes
results to `{ title, url, snippet }`. Vendor requests do not follow redirects.

| Provider | Credential |
| --- | --- |
| `vanora` | Vanora sign-in (`/login vanora`), `VANORA_DEV_API_KEY`, or `VANORA_API_KEY` (when `VANORA_SEARCH_PROVIDER=vanora`) |
| `tavily` | `TAVILY_API_KEY` |
| `exa` | `EXA_API_KEY` |
| `firecrawl` | `FIRECRAWL_API_KEY` |
| `parallel` | `PARALLEL_API_KEY` |
| `tinyfish` | `TINYFISH_API_KEY` |
| `custom` | `VANORA_SEARCH_API_KEY` (optional) |

- When `VANORA_SEARCH_PROVIDER` is unset, third-party keys are ignored:
  `VANORA_SEARCH_URL` selects a custom backend (`POST {"query","limit"}` →
  `{"results":[{"title","url","snippet"}]}`), otherwise Vanora Alpha Search
  (`POST https://vanora.dev/v1/alpha/search`) is used when Vanora credentials
  exist.
- `VANORA_SEARCH_PROVIDER=random` picks among configured third-party vendors
  and sticks with the working vendor for the live session (in-memory only),
  failing over only on HTTP `429` or TinyFish `RATE_LIMIT_EXCEEDED`. Cooldowns
  honor `Retry-After` (default 60 s, cap 1 h). Named providers never fail over.
- Queries are sent to external services (in URL parameters for TinyFish) and
  saved in tool history; avoid putting secrets in queries.
- Disable via `VANORA_SEARCH_PROVIDER=disabled` or
  `{"webSearch":{"enabled":false}}` in user or project settings (projects
  cannot re-enable a user opt-out; inherited by child agents; does not affect
  `web_fetch`).
- Permission rules support `web_search` and `WebSearch(<glob>)` (trimmed,
  ASCII case-insensitive), enforced before dispatch including inside CodeMode
  and workflows:
  `{"deny":["WebSearch(*internal*)"],"ask":["WebSearch(*customer*)"]}`.
