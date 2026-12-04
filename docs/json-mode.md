# JSON event mode

`vanora --mode json` runs one prompt through the shared `AgentSession` runtime
and writes newline-delimited JSON records to stdout. Diagnostics remain on
stderr. This is a one-shot event stream; use `--mode rpc` for a long-lived,
bidirectional JSONL process.

In text mode, a non-interactive invocation (piped stdin or redirected stdout)
prints only the final assistant text even without `-p`. An interactive terminal
invocation is the TUI unless `--print` is supplied. `--mode text` selects text
output; `--mode json` and `--mode rpc` take precedence over `--print`. All text
modes exit with status `1` on failure, cancellation, or truncation. A truncated
response keeps its available text and reports truncation on stderr. An empty
one-shot invocation is a no-op with status `0`.

```sh
cargo run -p vanora-cli -- \
  --mode json \
  --provider anthropic \
  --model '<model-id>' \
  'Inspect the project and summarize its structure' \
  > events.jsonl
```

The first record is the session header. `id` is `null` when session
persistence is disabled. Persistent sessions use the stored creation time,
working directory, and `parentSession` metadata instead of regenerating them.

```json
{"type":"session","version":3,"id":"<session-id>","timestamp":"2026-11-18T00:00:00.000Z","cwd":"/path/to/project"}
```

## Workspace trust

The interactive TUI asks whether to trust a directory the first time you open
it. In restricted mode, Vanora uses user configuration and can still open
conversations and read the workspace. Trust the directory to enable its
settings, context files, prompts, skills, subagent definitions, language-server
configuration, and project permission rules. Project plugins and MCP servers
continue to use their existing approval mechanisms.

Headless commands and Core hosts use the saved decision for the resolved
directory. Without a saved decision they open in restricted mode. Set or
inspect the decision on the machine that owns the workspace.

```sh
vanora workspace-trust status /path/to/project
vanora workspace-trust trust /path/to/project
vanora workspace-trust restrict /path/to/project
vanora workspace-trust list
```

From a local TUI tab, open the Host menu and choose **Workspace trust** to
review or change the saved decision. Reopen the session to apply a change.

## Saved sessions

In the TUI, `/resume` lets you paste into the session search or rename field.
While a delete confirmation is open, confirm or cancel to return to the list
before editing the search again.

```sh
vanora --list-sessions --tool-dir /path/to/project
vanora search --tool-dir /path/to/project
vanora search 'build timeout' --tool-dir /path/to/project
vanora --continue --print --tool-dir /path/to/project 'Summarize where we left off'
vanora --continue --mode rpc --tool-dir /path/to/project
vanora --export SESSION_ID history.html --tool-dir /path/to/project
```

`--list-sessions` writes one JSON object per saved session, ordered by the
newest user or assistant message time and falling back to file modification
time when a session has no messages. Each row contains `id`, `name`,
`createdAtMs`, `entryCount`, `activeLeaf`, `cwd`, `lastMessageAtMs`, and
`firstMessagePreview`. `name`, `activeLeaf`, `cwd`, `lastMessageAtMs`, and
`firstMessagePreview` are `null` when unset. Malformed session files are
skipped instead of failing the whole listing. `--session` and `--export` accept a full ID, a unique case-insensitive ID prefix,
or a path to a `<lowercase-hyphenated-id>.jsonl` file in any directory. Pass a listed ID to resume a specific session, or to
`--export` in place of `SESSION_ID`. `--export` prints
`Exported to: <path>`.

`vanora search QUERY` searches the active branches of saved sessions whose
recorded working directory matches `--tool-dir` (the current directory by
default). It matches a case-insensitive literal phrase in user messages,
assistant replies, compaction summaries, and session names. Each JSONL result
contains `sessionId`, `entryId`, `sessionName`, `createdAtMs`, `role`, and
`snippet`. `role` is `user`, `assistant`, `compaction`, or `title` for a
session found by its name. A `title` result points to the newest entry with
searchable text and uses that entry's timestamp. A named session needs at least
one such entry to appear in the results. The query returns up to 30 results,
newest entry first. Sessions without a recorded working directory are skipped.

A search visits recently modified files first and ranks matches by the times
recorded in the entries. This also handles restored files with older filesystem
timestamps. It checks the JSONL bytes before parsing, including alternative
JSON escapes and phrases that span multiple text blocks of a reply. Search
keeps its parsed sessions in a separate cache from open tabs.

`vanora search` opens the interactive history search in a terminal. In an eligible
TUI session, type `/search [QUERY]`, click **Search history** at the right end
of the tab strip, or press **Ctrl+Shift+H** to open the same page; `/search`
with a query searches it as the page opens. Set `vanora.historySearch` to
change the shortcut.
The page searches as you type, once typing pauses for a quarter of a second,
and keeps the previous results on screen until the new ones arrive. It keeps
the text of the sessions it parsed while it is open, so later searches read
only the session files that changed. Results are grouped by session under the
title `/resume` shows: the session's name, or a preview of its first message.

The page is its tab's: the tab strip stays above it and the tab reads
**⌕ Search history**. Enter, or a click on the selected result, opens the
match's session in a new tab, the way `/resume` does; pressed while a search is
still waiting, Enter runs that search at once. The session's tab opens with the
conversation search (below) on the query, moved to the selected match, so its
next and previous keys walk the session's other matches from there. The search
stays open in its own tab: switch back with the tab keys or the tab strip, and
the session's tab stays open. In the session's tab, Esc at its root view — no
search box, picker or panel left to close, no run going and an empty prompt —
closes that tab and returns to the search's tab. A session already open in a tab
is shown there with the conversation search on the query, and Esc keeps its
usual meaning in it. `vanora search` opens a picked match the same way, in the
session it resumes.

In a conversation, `/find [TEXT]` or **Ctrl+F** (**Ctrl+Shift+F** outside
Windows; `tui.altScreen.search`) opens the conversation search in the top right
corner, on `TEXT` when given. It highlights every match on yellow and the
current one on orange, counts them, and scrolls the current one into the middle
of the window. Enter and Shift+Enter, or the box's ↓ and ↑ buttons, step to the
next and previous match; Esc closes it. A click inside a highlighted match makes
it the current one without scrolling; a drag that starts on a match selects text
as any drag does, and a double click still selects the word.

Local agents can use the read-only `session_search` tool to query other saved
sessions from the current working directory. The tool accepts `query` and an
optional `limit` from 1 to 10, with a default of 5. Results from tool calls are
saved in the calling conversation. The tool is available in local CLI and
TUI sessions with persistence enabled. The remote TUI exposes history search
to host owners and paired devices. Cross-session model search remains local
because tool results are visible in the calling conversation's transcript.

`--continue` (`-c`) resumes the most recently modified session in
`~/.vanora/sessions`, or in the directory configured by `sessionDir`. It starts
a fresh session if there is no saved session to continue. `--tool-dir` still
selects the project directory for tools and project configuration.

New sessions store their resolved working directory in session metadata.
Resuming a session restores that directory for file tools, shell commands,
project settings, MCP configuration, and resource discovery. Pass `--tool-dir`
explicitly to override the recorded directory. Sessions written before the
working directory was recorded keep the current directory and print a warning.

Listing, searching, and exporting read `~/.vanora/sessions/` (or the configured
`sessionDir`) and work without provider credentials or a network connection.
An export writes the complete session tree as standalone HTML and prints
`Exported to: <path>`. Relative output paths are resolved under `--tool-dir`;
the default is `vanora-session-<session-id>.html` in `<tool-dir>`. An existing
export is replaced after rendering completes.

## Undo and redo

In the TUI, `/undo` takes back the latest delivered request and returns its
prompt to the composer. If a request is still queued, it withdraws that request.
While an agent is running, undo waits for cancellation and tool cleanup before
restoring a delivered request. Repeat `/undo` to move farther back. One `/redo`
restores the whole staged range to the point before the first undo. Starting a
new request accepts the rewind and continues on a new branch. The earlier
conversation is still available through `/tree`.

Saved sessions in trusted worktrees use Git with SHA-256 support to capture
normal files before and after agent steps in a private snapshot repository.
The snapshots include eligible
untracked files and file changes from Bash commands. An editor change during
the same step can also appear in its snapshot. Restoration writes the affected
workspace paths. Git commits and staging stay under the project's
control. When a restore would reverse changes included in a Git commit, the
TUI shows a diff and asks for confirmation. Target files that changed since the
checkpoint, conflicting index entries, and a branch switch stop the restore
before the session cursor moves.

File history follows Git ignore rules for untracked files and the tool
workspace's boundaries. Protected paths and submodule worktrees are excluded.
Changes detected on symlinks, hard-linked files, or oversized files require a conversation-only
restore. Sessions without a usable file checkpoint can also undo conversation
history. Snapshot storage is bounded, so older checkpoints may expire. A
pending file restore has a recovery log under the Core's session storage and
is checked on reopen. If external edits prevent recovery, the Core reports the
paths that need attention.

In JSONL RPC mode, the commands are `undo` and `redo`.

```json
{"type":"undo","id":"u1"}
{"type":"undo","id":"u2","options":{"conversationOnly":true}}
{"type":"redo","id":"r1"}
```

The reply's `data.status` is `applied`, `queued_prompt`, `confirm`, `conflict`,
or `unavailable`. On `confirm`, resend the same command with the returned
token in `options.confirmation` and set `options.conversationOnly` to the value
in the reply. Conflicts include a list of paths. An applied restore emits
`session_history_changed`, after which clients can reload the active history.

## Pi event mapping

JSON mode and RPC event output share one mapper based on Pi's
`packages/coding-agent/src/modes/json-event.ts`. The common lifecycle records
use Pi's event names and message shapes:

- `agent_start`, `turn_start`, and `agent_end`
- `message_start`, `message_update`, and `message_end` for actual user,
  assistant, and tool-result messages
- `tool_execution_start`, `tool_execution_update`, and `tool_execution_end`
- `compaction_start` and `compaction_end` for threshold, overflow, and manual
  context compaction
- `auto_retry_start` and `auto_retry_end` for transient provider retries
- `turn_end` with the final assistant `message` and its `toolResults`

An assistant `message_start` is emitted when its provider request begins. The
message contains the selected provider, API, and model, an empty content list,
zero usage, and `stopReason: "pending"`. `message_end` contains the complete
Pi-shaped message. User image blocks and tool-result messages use Pi's
`AgentMessage` structure.
Tool execution events pair with their tool-result message. `durationMs` and the
tool-result `durationMs` are omitted when validation, permission checks, or
unknown-tool checks stop dispatch before the tool runs.

Compaction events follow Pi's JSON event shape. The end event carries a result
on success, `aborted: true` when cancelled, or `errorMessage` when it fails.
Successful overflow recovery sets `willRetry: true`. A result includes the
summary when locally generated, the first retained session entry ID when one
exists, token estimates, and provider usage when available. Manual compaction
events are emitted by RPC `compact` commands.

`agent_end.messages` is assembled from `message_end` records in that pass.
When the runtime schedules a transient provider retry, it emits `agent_end`
with `willRetry: true`, followed by `auto_retry_start`.

Streaming `message_update` records contain `usage` and
`assistantMessageEvent`. The mapper uses the adapter's typed text, thinking,
and tool-call events when available. It maps provider output indexes to the
represented content block indexes. Tool-call start includes `id` and
`toolName`, and tool-call end includes a Pi `toolCall` object. When an adapter
supplies only text deltas, the mapper emits `text_start` and `text_delta` at
content index zero, then uses the completed message to close that text block.
The completed message contains the authoritative content order and usage.
Streaming updates carry the latest cumulative provider-reported usage; it can
remain zero until the provider reports usage near completion.

JSONL RPC emits those same event records alongside command responses and
interaction records.

The `prompt` response reports acceptance. Read through `agent_settled` to
observe completion. The final assistant message's `stopReason` reports a
provider failure or truncation. An `agent_error` record reports a runtime
failure. To cancel the active prompt, send `abort`. It also applies while image
attachments are being prepared. The abort response follows settlement of that
prompt. Pending steering and follow-up input stay queued until processed or
removed with `clear_queue`.

Queued attachment records are checked for format and size before acceptance.
The session normalizes their images for the active model when it selects the
queued message. A decode failure or normalized size limit omits the affected
image and adds a hint to the delivered user text. State reads, `abort`, and
`clear_queue` can run while those images are being prepared.

During attachment preparation, `get_state` reports `isBusy: true` and
`isStreaming: false`. `isStreaming` covers the prompt lifecycle from
preparation completion through settlement. Manual compaction reports
`isCompacting: true` and `isStreaming: false`.

In `--mode rpc`, answer `interaction_request` with `reply_interaction` to
receive the same `accepted`, `not_pending`, or `wrong_kind` result as the
[server protocol](server.md#websocket-protocol). Use `interactionId` for the
number from the request and `id` for command correlation. The legacy
`interaction_response` record remains available for replies that need no
command acknowledgement.

A `question` request carries an `ask` form of up to eight questions; reply
with one `answers` entry per question, as [Asking the user](ask.md#protocol)
describes. When `interaction_request` includes `deferred: true`, clients can answer
after the run settles. Core queues that answer as a user message in the same
session. Terminal-only one-shot runs can use `ask` with `blocking: true`
when stdin is a TTY. A one-shot run can also put a question in its final
response for a caller to handle.

In interactive sessions, `bash` returns a session ID if the command outlives
its initial wait. Use `write_stdin` with that ID to collect output, send
input, or stop the process group. Reading returns buffered output immediately
by default. Core sends the final exit status to the originating session as a
runtime notification. Its Pi message has `role: "custom"` and
`customType: "runtime_notification"`.

### Live Computer Use controls

Local RPC clients can send `computer_use_status`, `computer_use_pause`,
`computer_use_resume`, and `computer_use_stop` as JSONL requests with a
unique string `id`. These requests are handled during a model turn.

```jsonl
{"type":"computer_use_status","id":"desktop-status"}
{"type":"computer_use_stop","id":"desktop-stop"}
```

Status returns the current grant in `data.session`, or `null` if there is
none. Stop revokes the grant and interrupts input. Its response sets
`data.stopped` to indicate whether a grant was revoked. With helper protocol
v6 or later, pause returns the retained grant after the helper releases input,
and resume returns it after validating the target and taking a fresh frame.
Both return `data.session`. Closing stdin revokes any active desktop grant.
See [Computer Use](computer-use.md) for desktop configuration.

## Additional Vanora records

`agent_error` reports runtime errors. `agent_settled` marks the end of the
prompt invocation and includes its `aborted` flag. In JSON mode, use those
records and the final assistant's `stopReason` to determine the model outcome.
The exit status reports whether the runtime returned an error.
`session_info_changed` reports changes to the session's display name.

Goal and TODO mutations emit `goal_todo_state_changed` with complete `goal`
and `todos` state snapshots. JSON mode and RPC deliver updates from tools and
runtime transitions such as token budget exhaustion. The RPC session owner also
emits this event when it applies a `set_goal` request.

While a run works, `context_usage` reports how full the context is: `tokens`
and the model's `context_window`. Each turn reports it when its request is
built, estimated the way `get_session_stats` estimates `contextUsage`, and a
response still streaming reports it again at most every three seconds with
what it has streamed so far. A model whose context window is unknown sends
none. Read `get_session_stats` for the settled figure once the run ends.

## Deliberate gaps

- The JSON mapper builds `tool_execution_update` snapshots for Bash and
  Process from the core's bounded output deltas. Snapshots keep at most 50 KiB
  and 2,000 lines. `partialResult.details.truncated` indicates dropped output. This
  cannot recover bytes the core omitted before emitting a delta and does not
  include a complete-output path while the command is running. When model Bash
  output is truncated, its final result details include the saved full-output
  path when available.
- Pi `thinking_*` and `toolcall_*` updates require typed events from the
  adapter. Completed tool results appear in `tool_execution_end` events.
- Local failures before an assistant response, such as session setup or
  compaction errors, remain `agent_error` events. The mapper closes the started
  agent pass with `agent_end` using only messages already observed; it does not
  invent a failed assistant message or a `turn_end` without one.
- Cancellation during tool execution closes the assistant tool-call turn and
  its tool results, then emits the aborted follow-up turn and assistant
  message. Cancellation during a provider request closes that request's
  assistant message and turn directly.

Read stdout continuously and split records on LF. With no positional prompt,
Vanora reads the prompt from stdin before starting the session. JSON mode does
not accept RPC commands on stdin; use `--mode rpc` for prompt, steering,
follow-up, abort, session, and history commands.

## Default settings

Vanora reads `~/.vanora/settings.json` and
`<tool-dir>/.vanora/settings.json`. Project values override the corresponding
user values. Vanora reports invalid fields to stderr and applies the valid
fields. If a file contains malformed JSON, Vanora uses the other layer.

```json
{
  "defaultProvider": "work",
  "defaultModel": "team-model",
  "defaultThinkingLevel": "low",
  "modelThinkingLevels": {
    "openai/gpt-6.1-sol": "high",
    "anthropic/claude-sonnet": "medium"
  },
  "sessionDir": "~/team-sessions",
  "steeringMode": "all",
  "followUpMode": "one-at-a-time",
  "notifications": {
    "taskCompletion": "background"
  },
  "compaction": {
    "enabled": true,
    "reserveTokens": 16384,
    "keepRecentTokens": 20000,
    "modelOverrides": {
      "openai/gpt-6.1-sol": { "reserveTokens": 32768 },
      "anthropic/claude-sonnet": {
        "reserveTokens": 24000,
        "keepRecentTokens": 12000
      }
    }
  },
  "retry": {
    "enabled": false,
    "provider": {
      "maxRetries": 3,
      "maxRetryDelayMs": 60000,
      "timeoutMs": 120000
    }
  },
  "enabledModels": ["claude-sonnet", "openai/gpt-6.1-sol", "github-copilot/*", "sonnet:high"],
  "skills": ["~/team-skills", "./shared/skills"],
  "prompts": ["~/team-prompts", "./shared/prompts"]
}
```

Use a configured provider and model ID together to set the startup preference.
Vanora checks that pair against the authenticated models available at startup
and falls back to automatic selection when the pair is unavailable.
`--provider` or `VANORA_PROVIDER` limits model selection to that provider.
The built-in `vanora` provider loads its model catalog and reasoning levels from
its authenticated `/v1/config` endpoint.
After a catalog refresh, an open session picks up the current entry for its
selected Vanora model on the next prompt. An explicit `--api` takes precedence
over the catalog's protocol.
Vanora also bundles a snapshot of Pi's model catalog and refreshes supported
provider metadata from `pi.dev`. The [snapshot manifest](../crates/vanora-core/src/model_catalog/pi-catalog-manifest.json)
records its source URL, revision, and SHA-256.
`--model` selects a model explicitly. `--thinking` overrides the configured
thinking level, which otherwise applies to new sessions. `modelThinkingLevels`
sets a per-model default keyed by `provider/modelId`; a matching entry takes
precedence over `defaultThinkingLevel`. `defaultThinkingLevel` accepts `off`,
`minimal`, `low`, `medium`, `high`, `xhigh`, or `max` and defaults to `medium`.
In the TUI, press **Ctrl+S** in the `/thinking` picker to save the highlighted
level as the default. Press **Enter** to apply the highlighted level to the
current session.

Manual and automatic compaction use the context window resolved for the active
request model, including models discovered with a Vanora API credential.
Automatic compaction triggers when estimated usage exceeds that window minus
`reserveTokens`.

Set `compaction.triggerPercent` to an integer from 1 to 100 to start automatic
compaction when estimated context usage reaches that percentage of the active
model's window. This takes precedence over `reserveTokens` for the trigger.

```json
{
  "compaction": {
    "triggerPercent": 85
  }
}
```

Use `null` to select the reserve-based threshold in the effective settings layer.
In a local TUI session, select **Auto-compact threshold** in `/settings`.
Use Left and Right to adjust it and Enter to save. Home selects the reserve-based
default. The change applies on the next prompt. The TUI saves to the user
settings file or to the trusted project file when it defines the threshold.

For GPT models on the Vanora Responses provider, automatic compaction sends
the threshold as `context_management` in the model request when inline
compaction is available. Vanora can send `compaction_trigger` to the same
endpoint for manual compaction, overflow recovery, or a client-side threshold
check.
Vanora saves the returned encrypted compaction item in the session and replays
it with subsequent messages. Custom manual compaction instructions use a text
summary.

`compaction.modelOverrides` sets per-model reserve and keep-recent token limits
keyed by `provider/modelId`. Each entry may set `reserveTokens`,
`keepRecentTokens`, or both; an absent field falls back to the global
`compaction` value, then the built-in default. Project settings override user
entries per model and field. New sessions capture the resolved limits for their
selected model.

`--agent-dir` sets the directory for Vanora configuration, credentials, and
sessions. It takes precedence over `VANORA_AGENT_DIR`. The default is `~/.vanora`.

`sessionDir` selects the directory that directly contains session JSONL files,
for the CLI, TUI, and `serve` mode. `~/` is expanded; relative paths are
resolved from the process working directory. When it is absent, the user-wide
`~/.vanora/sessions/` store is used.
Project-level `sessionDir` applies once the workspace is trusted. If the
interactive TUI cannot find an explicit `--resume` ID in the user store on a
first visit, it offers workspace review before trying the project store.

Queue modes accept `all` or `one-at-a-time`. The `compaction.enabled` and
`retry.enabled` switches are booleans. New sessions capture these four values at
creation. Resuming or
forking a session restores its captured queue modes and the compaction and retry
settings at the selected branch. RPC can change queue modes for the current
session process. Changes to automatic compaction and retry are saved on the
active branch.

`notifications.taskCompletion` controls task completion notifications. `background`
is the default and reports only when the TUI terminal is unfocused. `always`
reports every settled task and `off` disables notifications. The CLI and RPC
frontends are treated as background processes. Linux uses `notify-send`,
`kdialog`, or `zenity`, macOS uses Notification Center through `osascript`, and
Windows uses the built-in toast API through PowerShell. Unsupported desktop
notification environments are ignored without changing the task result.

`retry.provider.maxRetries` and `retry.provider.maxRetryDelayMs` accept
non-negative integers; zero `maxRetryDelayMs` disables the cap.
`retry.provider.timeoutMs` accepts a positive integer. These keys configure
provider HTTP retries and request timeouts; they do not control agent-level
automatic retry, which uses `retry.enabled`. When a key is absent, the provider
adapter default remains in effect (including the 60,000 ms default cap for
server-requested delays).

`enabledModels` restricts the models that Ctrl+P cycles through. Patterns may be
`provider/model`, `provider/*`, a bare model or provider reference, or any of
those with a `:thinking` suffix that pins the reasoning level for that entry.
Patterns resolve in declaration order against the authenticated models; duplicate
matches keep the first entry, and patterns that match nothing are reported on
stderr. `--models <patterns>` (comma-separated, repeatable) overrides the setting
for one invocation. An absent or empty list cycles every authenticated model.
The TUI `/scoped-models` editor and `--models` flag update the same scope.

## Prompt templates

Save a Markdown file in `<tool-dir>/.vanora/prompts/` or
`~/.vanora/prompts/`. A file named `review.md` becomes the `/review`
command. An optional YAML `description` describes it in `get_commands`.
Otherwise, Vanora uses the first nonempty line of the body.

```markdown
---
description: Review staged changes
---
Review the staged changes. Focus on ${1:-correctness and error handling}.
```

Run `vanora '/review "API compatibility"'`, or send the same text in the
`message` field of a JSONL RPC `prompt`, `steer`, or `follow_up` command.
Vanora expands the template before adding the user message to the conversation.
Quoted strings form single arguments. Use `$1`, `$2`, and so on for
individual arguments, `$@` or `$ARGUMENTS` for all arguments,
`${1:-default}` for defaults, and `${@:2:3}` to take three arguments starting
at the second. Inserted text is kept verbatim. An unknown slash command is
submitted as ordinary text.

Vanora reads direct `.md` children of each prompt directory at startup. Use
`--prompt-template PATH` repeatedly to include individual files or directories.
The `prompts` settings array adds more files or directories to the same
discovery pass. Resolution follows Pi's order: user templates first, then
project templates, then explicit CLI and settings paths. The first template of
a given name wins. `--no-prompt-templates` skips both default directories.
Restart the CLI or RPC process to load file changes. Template files may be
up to 1 MiB, and expanded text may be up to 24 MiB.

## Skills

A skill bundles instructions and optional supporting files. For example, save
this as `<tool-dir>/.vanora/skills/review/SKILL.md`.

```markdown
---
name: review
description: Review Rust changes for correctness and edge cases.
---
Read references/checklist.md before reviewing the change.
```

The model receives the name, description, and file location. It can use
`read` to load the instructions when they fit the task. To invoke a skill
directly, run `vanora '/skill:review check the retry logic'` or send that text
as a JSONL RPC prompt. Vanora appends the arguments to the instructions and
stores the expanded message in the session transcript.
`disable-model-invocation: true` keeps a skill available by explicit command
and omits it from the model's skill list.

The CLI searches the matching skill directories under the user's home first,
then `.vanora/skills/` and `.agents/skills/` under the working directory. Use
`--skill PATH` repeatedly to add Markdown files or directories. The `skills`
settings array contributes additional files or directories. Resolution follows
Pi's order: user skills first, then project skills, then explicit CLI and
settings paths. The first skill of a given name wins. `--no-skills` skips the
default directories. Restart the process to reload the catalog and manually
invoked instructions.

The `read` tool can load a selected skill's bundled files by absolute path.
A standalone or explicitly selected Markdown file grants read access to that
file. Tool calls in skill instructions use the session's permission policy.
