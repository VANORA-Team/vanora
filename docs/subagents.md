# Subagents

Vanora discovers TOML subagent definitions from `~/.vanora/agents/*.toml` and
`<workspace>/.vanora/agents/*.toml`. Project definitions override user
definitions with the same name, and both override the built-in roles
`default`, `worker`, `explorer`, and `reviewer`.

The model sees flat tools: `agent` starts or resumes a run, `task_list`, `task_get`,
`task_stop`, and `send_message` manage task IDs, `list_agents` lists roles, and
`agent_workspaces` lists retained worktrees. `agent` takes a single task, a
parallel `tasks` array, an ordered `chain`, or `resume` with an existing task
ID (and an optional follow-up `task`); each new task names an `agent` and a
`task`.

## Definitions

A definition is a TOML file:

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

`name` and `description` are required. `tools` is the allowlist; an empty list
inherits every tool the parent may use. `disallowed_tools` is removed after the
allowlist is resolved. `isolation` is `worktree` (default) or `none`; `none` is
accepted only when `tools` is a non-empty read-only list (`read`, `grep`,
`find`, `ls`, `lsp`, `lsp_diagnostics`, `web_fetch`, `web_search`).
`permission_mode` is `default`, `accept-edits`, `plan`, or `read-only`.

## Role models

In the local TUI, `/role-models` opens the role picker and shows each role's
effective model. `/role-models worker` opens the model picker for `worker`
directly. Use the arrow keys or type to filter either list, then press Enter
to select. Roles inherit by default. Choose **Inherit** to remove a saved user
override. Changes apply to subagents started by subsequent turns.

Vanora saves user role choices under `subagents.roles.<role>.model` in
`~/.vanora/settings.json`. A model in the role's TOML definition takes
precedence, followed by the project's role setting, the user's role setting,
`subagents.model`, and the parent model. A bare model ID uses the parent
provider. A qualified selector can use a different configured provider.

## Tool access

Child agents cannot invoke orchestration tools (`agent`, task tools,
`workflow`, `list_agents`, `agent_workspaces`); a definition that names one is
rejected. `codemode` can be granted, but its script manifest also excludes
orchestration tools. Fork mode does not lift this restriction.

## Permissions

A child inherits the parent session's permission axes (sandbox mode, approval
policy, and the automatic-review flag) and its permission rules. The child's
own command executor decides whether its commands are really confined: a
sandboxed parent hands each child an isolated sandbox, while an unconfined
parent (full access, or a sandbox that failed to start) gives the child
unconfined commands. The child's permissions instructions report what that
executor actually enforces.

## Coordinating multiple tasks

Before editing on a substantial task, identify the critical path and the
research, implementation, or verification that can start independently. Match
each delegated assignment to its role: `explorer` for read-only code mapping and
evidence gathering, `worker` for bounded edits once target files and interfaces
are known, and `reviewer` for read-only verification. Explore unknown code paths
before dispatching workers rather than bundling open-ended investigation into a
`worker` task or appending new exploration via `send_message`.
Start ready independent assignments together early. Use `agent` for one
assignment, `agent.tasks` for one independent batch, and `chain` for an
ordered handoff. Prefer `workflow` when parallel results guide or are checked
by a later stage. Give each subagent a deliverable, verification criteria,
and either read-only work or disjoint write ownership. Keep unaffected work
active when the user revises a requirement.

Use Team tasks when active independent sessions need to share ownership,
dependencies, and updates over multiple turns. The top-level agent advances independent work while delegated tasks run,
then reviews and integrates their results when the work needs them.

## Team sessions

A session is in no team until it joins one. In the TUI, `/team join` joins the
workspace's team and `/team join <name>` joins a named team, which sessions in
other workspaces can join too; `/team leave` leaves. The agent joins its
workspace's team on its own the first time it messages another session or
creates, claims or updates a shared task. Linked Git worktrees of the same
repository share the repository's default team (scoped by the Git common
directory), so parallel editing teammates can work in independent worktrees and
branches without stepping on each other's checkout while still sharing one
mailbox and task board. A session that joined no team registers nowhere and
sees no team: two sessions in unrelated projects, or two distinct clones that
happen to share a directory name, never see each other.

Each team keeps its members, its mailboxes and its task board apart from every
other team, under `<data>/team/teams/`. A member's registration carries its
name (or, without one, the start of its first message), its workspace, its
local process PID, and whether it is working on a run or idle.
`team_session_list` includes each member's `workspace` path so teammates can
tell whether they share a checkout or have separate worktrees. It is refreshed
every 30 seconds for as long as the session is open and removed when the
session leaves the team, starts a new conversation with `/new`, or closes; a
local process that exits without leaving is cleaned up on the next member or
task check (with a two-minute TTL fallback). Leaving, switching conversations,
or going offline also resets any `in_progress` shared tasks owned by that
member back to `pending` with `owner` cleared; updating a task back to
`pending` without specifying a new `owner` clears `owner` as well. On
`vanora-server`, joining a team counts as live runtime state so idle session
reclamation does not evict a standby teammate early.

`team_session_list` lists the other members of the session's team, or of the
workspace's team while it joined none, without joining. Use their session IDs
with `send_message` and its `session` field. Both Team messages and subagent
messages default to `steer`. Set `follow_up` when the target should finish its
current work first. Delivered Team messages include the sender's readable
label snapshot and session ID (`[Team message from <label> (<id>)]:`). A
working session drains messages at turn boundaries (`steer`, `follow_up`, or
`stop`); an idle joined session with background input enabled automatically
wakes up when non-`stop` messages arrive, and falls back to reading queued mail
on its next run when background delivery is unavailable. A message you send
yourself, from `/team message` or the sidebar, is not subject to the
workspace's file-access policy: the mailbox is in Vanora's data directory, not
in a project.

`list_agents` lists subagent definitions. `agent_workspaces` lists their
worktrees.

## Background tasks

`agent` returns a `task_id` for background work. At most eight background
invocations run at once, and up to 64 task records are retained. Use
`task_list` to enumerate records, `task_get` for one record, and `task_stop` to
cancel. A stopped task keeps its record and releases its worktree according to
the retention policy.

Live parent sessions receive a completion notification for background tasks
started from the agent loop. Continue independent work while the task runs and
use `task_get` to collect its result after the notification arrives.

Each record includes its ID, invocation kind (`single`, `parallel`, or
`chain`), status, requested agents and tasks, optional working directories,
parent session ID when available, start/end timestamps, and a truncated result
or error summary. Worktree branch/path and delivery details live in the managed
`subagent-worktrees` delivery manifest.

`task_get` shows the effective working directory, declared `owns` paths when
present, current activity, last event, and any completed steps. Pass `timeoutMs`
to wait briefly before returning the current record. The wait is capped at one
second and a wait timeout leaves the task running.

## Working directory and isolation

Set `cwd` and `isolation: "direct"` on a subagent task to work in the original
directory, including a directory without Git. `cwd` accepts an absolute path
or a path relative to the session directory. Omit it to use the session
directory. File tools and commands use the selected directory. The child inherits
the session's effective permissions and stays within its role's tool restrictions.
For an external directory, the session's policy can allow the request, prompt
for approval, or deny it. If approval is required, the child waits before starting.

Built-in `explorer` uses `isolation = "none"` (alongside `read`, `grep`, `find`,
`ls`, `lsp`, and `lsp_diagnostics` when a language server is available), so it
runs read-only in place by default and follows `cwd` directly without creating a
Git worktree. Pass `isolation: "worktree"` when an explorer needs an isolated
Git snapshot away from concurrent edits. Writable roles default to `worktree`:
choose `isolation: "worktree"` (or omit `isolation` on a `worktree` role) to
create a Git worktree from the selected repository and receive its changes as a
branch and diff. Set the mode on individual entries when passing a `tasks` or
`chain` array.

Task metadata is written atomically to
`<workspace>/.vanora/subagents/tasks.json` for both background and foreground
(`background: false`) runs, alongside resumable step checkpoints in
`<workspace>/.vanora/subagents/checkpoints/<task_id>.json`. The store is bounded
to 64 records; the oldest terminal records and their history/checkpoint files
are pruned first. Persisted task summaries and results are capped at 4,000
characters each.

On startup the store is loaded into the new session. A task persisted as
`running` or `cancelling` is restored as `interrupted`: startup does not
auto-resume it, and `task_get` returns its retained metadata and status. Any
non-running task (`cancelled`, `interrupted`, `failed`, or `completed`) —
including a foreground or background run stopped by pressing `Esc` or calling
`task_stop` — can be explicitly resumed in place by calling `agent` with
`resume: "<taskId>"` (and an optional follow-up `task` prompt and `background`
flag). Resuming continues under the original task ID, skips already-completed
steps in `tasks`/`chain` runs, restores each unfinished child's saved
conversation (synthesizing error results for any mid-tool crash), and reopens
its retained Git worktree. A malformed store is ignored with a warning;
persistence failures do not stop the job.

## Messages

`send_message` adds input to a running task. `mode` is `steer` (the default) or
`follow_up`:

- `steer` input is queued and drained at the child's next turn boundary, after
the current assistant/tool turn and before the next model request. It does not
abort an in-flight provider request.
- `follow_up` input is queued and drained when the child would otherwise stop,
so it starts another turn.

Delivery uses the session queue semantics and stays inside the task's worktree
and permission context; it cannot change the child's tool allowlist. Messages
are in-memory only and do not survive a restart. A cancelling, finished, or
restored task returns `not-running`; an unknown task ID is an error. Stopping a
task discards its pending messages. Parallel runs share one inbox, so whichever
child reaches a boundary first consumes queued input.

## Task options

Each task in `tasks` or `chain` accepts `owns` and `context`.

- `owns` lists repository-relative paths or prefixes the lane expects to change.
  Non-empty `owns` values are injected into the child's system prompt
  (`<owned_paths>`), shown in the sibling roster and `task_get` progress, and
  preserved across snapshots and `resume`. Normalized path-segment overlaps
  between parallel `tasks` lanes or against other currently `running` tasks in
  the session produce a non-blocking warning in the `agent` tool result
  (sequential `chain` steps share one branch and do not warn internally).
- `context: "fork"` starts the child from the parent conversation instead of a
  fresh context. The default is `fresh`.

Ignored files can be copied into a child worktree by listing them in
`.worktreeinclude` at the repository root. At most eight child agents run at
once across a session; a new run that would exceed the cap fails before its
worktree is created.

`schema` on a task is a JSON Schema object. The child is told to return only
JSON matching it, and the runtime rejects the task when the final response is
not valid JSON or misses the schema's required fields/types.

`subagents.notifyParent` (default `false`) queues a short completion notice into
the parent session when a background run settles. It is delivered at the next
turn boundary; it does not start a turn by itself.

### Watching and managing agents in the TUI

Every run reports its progress while it works: each agent's state (waiting,
working, completed, failed, skipped, stopped), what it is doing now (the tool
it runs, or thinking), a short log of its recent tool calls and the first line
of what it wrote, its turns, tool calls and tokens, and its own output or
error once it ends. Runs started with `background: false` are registered too,
so a delegate the turn waits on shows up and can be steered and stopped like
a background one. So are the agents a background workflow's script starts,
which are recorded with the workflow cell that started them.

Each agent also keeps a detailed **history** of what it did, in order:

- the messages it received: its task first, then any steering or follow-up;
- each model turn, with how long it took, the tokens it used, and why it
  ended when that was unusual;
- its reasoning, where the provider shows it;
- what it wrote;
- every tool call, with its arguments, its status, the output a command prints
  while it runs, and its result, details and duration once it ends;
- retries, compactions, warnings, errors and stops.

The history lives in memory beside the run. It is bounded per agent to 400
entries and about 768 KB: the oldest entries go first, a message or a reply
keeps up to 16,000 characters, a tool result up to 12,000 (its beginning and its
end), and each string in a tool's arguments up to 8,000.

Runs also keep their history and resumable checkpoints on disk, in
`<workspace>/.vanora/subagents/history/<task_id>.jsonl` and
`<workspace>/.vanora/subagents/checkpoints/<task_id>.json`, next to the task
store and readable only by you. Each change to an entry is appended as it
happens, except the output a running command prints, which reaches the file with
the call's next change; the file is rewritten from the bounded history once it
passes 4 MB and when the run ends. A run restored after a restart reads it back,
so its agents' histories are still there; when the process stopped in the middle
of the run, a turn or tool call that never ended is marked as cut short, and the
history ends with a note that the process stopped. A history file and checkpoint
go when their task record is pruned. Both background runs and runs a turn waits
on (`background: false`) are persisted so a run interrupted by `Esc` or a
restart keeps its task ID, history, and resumable checkpoint.

The **agents sidebar** (`/sidebar` or `Ctrl-B`) opens on the right of a
terminal at least 100 columns wide while a subagent, background workflow, or
background shell process is active. Once all of that work ends, it
automatically closes unless you opened it manually or are still using it. It
lists the work the session orchestrates in sections, each with a count:

```
╭─ Agents · 3 working · 1 new ─────────╮
│ RUNNING ────────────────────────── 3 │
│ ▸ ● fixer: Even out the footer g… 40s│
│   ↳ edit crates/vanora-tui/src/widge…│
│   ● batch 3 agents: Revie… 1/3 1m 35s│
│   ├ ▾ ● reviewer               1m 35s│
│   │ │ › Review the status band layout│
│   │ │   change for regressions. Focu…│
│   │ │ I'll start with the renderer   │
│   │ │ and its callers.               │
│   │ │ ✓ Grep gauge_spans             │
│   │ │ ✓ Read crates/vanora-tui/src/w…│
│   │ │ The gap is added twice: once by│
│   │ │ the band and once by the       │
│   │ │ separator. Running the band …  │
│   │ │ ● Bash cargo test -p vanora-tu…│
│   ├ ▸ ✓ explorer               1m 16s│
│   └ ▸ ◌ tester                       │
│   ◆ Status band review · merge 1m 02s│
│   ▸ ● explorer: Map the callers … 20s│
│     ↳ grep render_band               │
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

**Running** lists the runs, workflow runs, and background `bash` processes still
going, newest first. A run with several agents opens into a row per agent and
counts how many are done; a working agent shows what it does now under its name.
A workflow run lists the runs its script started under it, and a background
shell process shows its latest output line. Workflow runs and background
processes are refreshed about once a second while active, and immediately when
`workflow`, `bash`, or `write_stdin` starts, updates, or stops one.

Each agent (a run of one, or one agent of a run of several) leads with a
chevron that opens its **conversation preview** in place: `Space` on the
selected agent, or a click on the chevron, opens or closes it. The preview
lists what the agent received and did in the order it happened: its task and
any later message (`›`), what it wrote, and each tool call by its tool and
what it called it on (`Bash cargo test`, `Read src/lib.rs`), marked running
(`●`), done (`✓`) or failed (`✗`), with retries and runtime notices among them.
Reasoning and the turns themselves are left to the page. A long conversation
shows its latest entries, after a count of the ones left out; `Enter` still
opens the agent's whole conversation on its page. The sidebar reads the history
of every agent it previews as it works, the way an open page does, and several
agents can be open at once.

**Team** appears once the session joined a team (see Team sessions above). It
lists the team's other members, never this session: each by its name or the
start of its first message, whether it is working or idle, and what it works
on (the board task it took) or, when it works in another directory, where.
The **board** under it counts the shared tasks by state and lists the ones
still open: being worked (with who works them, `you` for this session), open
to claim, waiting on another task, and blocked.

**Finished** lists what ended, one row a run; its page lists its agents. `•`
before its time marks a run that finished since you last looked at it, and the
title counts the working agents and the new results. A section with nothing in it is left
out. On a narrower terminal the status band counts the runs instead.

The footer offers only the keys the selected entry answers: a finished run is
opened, not steered or stopped; a team session is messaged, not stopped.

| Key | Sidebar | Agent page |
| --- | --- | --- |
| `Ctrl-B` | Focus the sidebar, opening it, or give the keys back to the prompt | Same |
| `↑`/`↓`, `j`/`k`, `PgUp`/`PgDn`, `Home`/`End` | Select an entry | Scroll |
| `n`/`p`, `Tab`/`Shift-Tab` | — | Step to the next / previous entry |
| `Enter`, `→` | Open the agent page | Open or fold the focused entry, or open the agent or run it names |
| `Space` | Open or close the selected agent's conversation preview | Same as `Enter` |
| `e` | — | Open or fold every entry |
| `[` / `]` | — | The previous / next agent in the sidebar |
| `s` | Steer the selected run or team session: the prompt shows `Steer …`; type and submit | Same |
| `f` | Queue a follow-up for when the run's agents, or the team session, would stop | Same |
| `x` `x` | Stop the selected run, active workflow, or background process (the second press within three seconds confirms) | Same |
| `r` | Refresh workflows, background processes, and the team | Same on a workflow or process page; read a team session again on its page |
| `Esc` | Give the keys back to the prompt | Let go of the focused entry, then go up a page, then back to the sidebar |

A click selects an entry and a second click opens it; a click on an agent's
chevron opens or closes its preview. The sidebar keeps the keys only while you
work in it: a click anywhere outside it and its page, the prompt included,
gives the keys back to the prompt and closes the page. The wheel over the
sidebar walks the selection while it has the keys and scrolls it otherwise,
and the wheel over an open page scrolls the page. Selection stays on the same
agent while runs start, progress and end. While the session waits on you, for
an approval or a question, the keys go to its panel first, even with the
sidebar or a page focused; once you answer they go back where they were.

#### The agent page

The **agent page** opens in the main column beside the sidebar and redraws
from the live run. It uses the **Fullscreen scrollbar** setting. In **Auto**
mode, scrolling a long history or hovering at the page's right edge shows
the scrollbar. Click the track or drag its thumb to move through the page.

Press `Alt+C` to focus the page's diagnostic messages and `Ctrl+X` to copy
their complete text, including details folded in the overview. Press `Esc`
to return to the page controls.

- **One agent** (a run of one, or an agent of a batch or chain): its state,
  time, model, turns, tool calls and tokens, then its history. Model turns are
  rules across the page; messages, reasoning and replies follow in order, and
  each tool call is drawn as the transcript draws one, folded to a preview of
  its result. A command still running shows its output as it prints. The
  agent's last reply is marked as its result once it completes, and an error
  ends the page. Here the running command is focused and open:

  ```
    ✻ Thinking
      The change touches the band renderer and the separator. I should find
      who calls gauge_spans, then check the gap at 80 columns.
      The narrow layout drops segments from the right.

    I'll start with the renderer and its callers.

    ╭─ ✓ grep /gauge_spans/ in crates/vanora-tui/src ────────────────────────╮
    │ crates/vanora-tui/src/widgets/status_line.rs:212                       │
    │ crates/vanora-tui/src/status_band.rs:88                                │
    ╰────────────────────────────────────────────────────────────────────────╯

    ╭─ ✓ read crates/vanora-tui/src/widgets/status_line.rs ──────────────────╮
    │ 4 lines · 115B · enter to view                                         │
    ╰────────────────────────────────────────────────────────────────────────╯

  ── turn 2 · working ────────────────────────────────────────────────────────

    The gap is added twice: once by the band and once by the separator.
    Running the band tests to confirm.

  ▌ $ cargo test -p vanora-tui status_band
  ▌ ╭❯ ◌ bash · − Hide details ──────────────────────────────────────────────╮
  ▌ │    Compiling vanora-tui v0.1.0                                         │
  ▌ │     Finished `test` profile                                            │
  ▌ │      Running unittests src/lib.rs                                      │
  ▌ │                                                                        │
  ▌ │ running 14 tests                                                       │
  ▌ │ test status_band::narrow_band_keeps_the_gap ... ok                     │
  ▌ │ test status_band::footer_gap_at_80 ... ok                              │
  ▌ ╰────────────────────────────────────────────────────────────────────────╯
  ```
- **A run of several agents**: an overview with one entry per agent (its
  numbers, its task, what it does now, and the first line of its result or
  error), then the combined result its caller received. Opening an agent
  shows its history; `Esc` comes back to the overview on that agent.
- **A workflow cell**: the runs its script started, then its output with each
  `phase()` marked. Opening a run shows its page; `Esc` comes back.
- **A team session**: whether it is working or idle, its workspace,
  the shared tasks it owns, then what it did, read from
  the conversation it saved and shown like an agent's history: its messages,
  each assistant message as a turn with its reasoning, text and tool calls,
  and each tool's result. The page reads the latest part of the conversation
  (about 160 session entries) and looks again every three seconds, receiving
  entries only when the conversation moved. A session saves at message
  boundaries, so a reply still streaming shows once it ends. The session must
  save to the same session store as yours, which every session on a host does
  unless `sessionDir` sends it elsewhere. `s` and `f` send it a Team message,
  as `send_message` does; one sent while your own session runs a turn is
  posted when that turn ends.

`n` and `p` step through the entries, marking the focused one in the gutter
and scrolling just enough to show it. `Enter` opens a folded entry in place:
a tool call to its whole output and details, reasoning or a long message to
all of it. A click on an entry does the same. While the page is scrolled up it
keeps the rows in view as the agent adds to it; at its end it follows the
agent.

The page reads an agent's history when it opens, then only what changed: when
the run list says the history moved, and about once a second while the agent
works, for the output of a running command. Before the first read arrives the
page shows the agent's summary: its task, what it does now, its recent
activity and its output.

Steering, stopping and reading act at once, even while the parent turn is
running: a local tab uses the session's registries directly, and a remote tab
sends `send_subagent_message`, `stop_subagent`, `get_subagent_history`,
`get_workflows`, `stop_workflow`, `get_processes`, `stop_process`, `get_team`
or `get_team_session`, which the Core answers without waiting for the turn.
`/sidebar` and `/sidebar close` open and close the sidebar. On narrow
terminals, the focused sidebar appears as a full page.

## Workflow and web tools

`workflow` runs a JavaScript orchestration script with `agent`, `parallel`,
`pipeline`, `phase`, and read-only file and web tools. When target files or
interfaces are not yet clear, run `explorer` agents first and pass their
findings into later stages. For implementation stages, the main agent assigns
bounded code changes to `worker` agents and reviews and integrates their
results. Each worker gets its file scope and checks in its task, with parallel
write scopes recorded in `owns`. Workers use their usual tool permissions.
Scripts receive `args`. The script `agent()` helper waits for the child result
so `parallel` and `pipeline` can compose it.
The top-level `agent` tool starts background runs by default. Workflow runs
appear alongside subagent runs in `/sidebar`. Each session retains up to 64
workflow runs.
The sidebar shows the workflow as `queued` until its script gets a worker and
shows its subagent runs once they start. `workflow.workers` limits concurrent
workflow scripts. See [worker pool settings](codemode.md#sandbox-and-limits).

Saved conversations keep Workflow records, their script and `args`, completed
`agent()` step outputs/values, child task IDs, and run IDs (`wf-<uuid>`) on
disk. Use the same `run_id` after reopening the conversation to query or
collect a completed run. A run whose script stopped before it could save a
result reports `interrupted`; reopening does not start its script or child
agents automatically. Call `workflow` with `action: "resume"` and `run_id` to
continue a `cancelled`, `interrupted`, or `failed` workflow in place under the
same `run_id`: already-completed `agent()` steps replay their saved
output/value without re-running, and incomplete `agent()` steps resume their
existing child subagent from its saved conversation and retained Git worktree.
Results saved this way preserve output and child summaries. Workflow scripts
have their own isolated prelude (`agent`, `parallel`, `pipeline`, `phase`,
`args`, and read-only tools) and do not share `store`/`load` or `models` with
CodeMode.

Single `agent()` steps in a local workflow follow their role's default
isolation: `explorer` runs read-only in place (`direct`), while writable roles
(`worker`, `default`) isolate in an independent Git worktree by default when
the target directory is inside a Git repository with a commit (and fall back to
`direct` for non-Git directories). Pass `isolation: "worktree"` to require a
Git worktree, or `isolation: "direct"` for intentional in-place work (such as a
`reviewer` stage inspecting a worker's delivered worktree path via `cwd`). Set
`cwd` to select the [working directory](#working-directory-and-isolation).
Describing a repository path in the task text leaves the working directory
unchanged. The same permission checks apply to top-level and workflow calls.

Within each workflow stage, start independent calls together with
`await parallel([agent(...), agent(...)])`. Each call can set its own `cwd`.
Use sequential awaits or `pipeline()` when a step needs an earlier result.
`parallel()` returns results in input order. A failed step returns an
object with `status: "failed"` and an `error` message.

When a review can require changes, give the reviewer a schema for actionable
findings and branch on them in the script. Run the repair and re-review in
the worker's delivered worktree by passing its path as `cwd` with
`isolation: "direct"`. Bound the repair rounds and return any remaining
findings with the result. The parent can advance independent work while the
script runs and collect its result before dispatching dependent work.

An awaited single `agent()` call with `schema` in a local workflow returns the
validated JSON value to the script. For example, an object with a `findings`
property can be read as `result.findings`. When a worktree step with `schema`
modifies files and returns a JSON object, Vanora attaches a `_worktree` field
(`branch`, `path`, `patch`, `source_snapshot`, `changed_paths`) so downstream
stages and the parent session can locate and review the isolated branch.

Use `workflow status` with the `run_id` to see the latest phase alongside
each child task ID, directory, activity, and last event. `workflow result`
also returns completed results and failures while other tasks are still
running. The `yield_time_ms` field controls how long the result call waits.
`workflow cancel` (or pressing `Esc` during the initiating turn) requests
cancellation of unfinished tasks. The run reports `cancelling` during child
cleanup, then `cancelled`. The same `run_id` still returns the results already
collected and can be continued with `workflow` `action: "resume"` and `run_id`.
Use a child task ID with `task_get` to inspect an individual task, or pass it to
`agent` with `resume` to continue that child directly.

For a deadline, put `// @options: {"timeout_ms": 120000}` on the first line
of the workflow script. The deadline includes the time spent waiting for
subagents.

`web_fetch` fetches an HTTP(S) URL without a system proxy. It checks the addresses
used for each connection, including after redirects, and rejects localhost and
private or link-local addresses. It limits the response to 2 MiB and converts
HTML to text.
`web_search` picks a backend from `VANORA_SEARCH_PROVIDER`, then normalizes
every hit to a title, URL, and snippet.

| Provider | Credential |
| --- | --- |
| `vanora` | Vanora sign-in (`/login vanora`), `VANORA_DEV_API_KEY`, or `VANORA_API_KEY` when `VANORA_SEARCH_PROVIDER=vanora` |
| `tavily` | `TAVILY_API_KEY` |
| `exa` | `EXA_API_KEY` |
| `firecrawl` | `FIRECRAWL_API_KEY` |
| `parallel` | `PARALLEL_API_KEY` |
| `tinyfish` | `TINYFISH_API_KEY` |
| `custom` | `VANORA_SEARCH_API_KEY` (optional) |

`random` chooses among the third-party vendors with configured keys (`tavily`,
`exa`, `firecrawl`, `parallel`, `tinyfish`) and keeps using the
successful provider for that live session, including its CodeMode and workflow
calls. It sends the query to another provider only after an HTTP 429 or TinyFish's
exact `error.code` of `RATE_LIMIT_EXCEEDED`. Other failures and cancellation stop
the search. A named provider never falls back. Cooldowns honor `Retry-After`
(seconds or an HTTP date), default to 60 seconds, and are capped at one hour.
If every available provider is cooling down, the search fails without waiting.
Provider selection and cooldowns are not saved to session files. Vendor requests
do not follow redirects.

Without `VANORA_SEARCH_PROVIDER`, third-party vendor keys are ignored. If
`VANORA_SEARCH_URL` is set, the custom backend posts `{"query", "limit"}` and
reads `{"results":[{"title","url","snippet"}]}`, with `VANORA_SEARCH_API_KEY` as
an optional bearer token. Otherwise, `web_search` uses Vanora API Alpha Search
(`POST https://vanora.dev/v1/alpha/search`) when Vanora credentials (`/login vanora`
or `VANORA_DEV_API_KEY`) are configured.

**Query privacy:** `web_search` is read-only with respect to local files, but
it sends the query to an external service. In `random` mode that may be more
than one service; TinyFish receives the query in the request URL. Providers may
retain queries, and Vanora's conversation history can contain tool inputs and
results. Do not put secrets, private identifiers, or confidential text in a query.

Set `VANORA_SEARCH_PROVIDER=disabled` to disable this tool for the process, or use
`{"webSearch":{"enabled":false}}` in user or project settings to disable it for
sessions using those settings. This hides `web_search` from discovery and script
manifests and rejects calls, even if an agent tries the name directly. A project
cannot override a user-level opt-out. Child agents, including those running in
worktrees, inherit the opt-out from the parent session's permission state.
Vanora does not read a `.vanora/settings.json` found only in a distinct task
checkout to change that inherited search policy. This does not disable
`web_fetch` or other network-capable tools.

Existing permission-rule files also accept `web_search` for the whole tool or
`WebSearch(<glob>)` to match the trimmed query (ignoring ASCII case). For example,
`{"deny":["WebSearch(*internal*)"],"ask":["WebSearch(*customer*)"]}` denies
matching internal queries and requires approval for matching customer queries.
These rules also apply to nested CodeMode and workflow calls, before any query
is sent. They are filters, not a substitute for keeping sensitive data out of
queries.
