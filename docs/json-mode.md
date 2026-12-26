# JSON event mode

`vanora --mode json` runs one prompt through `AgentSession` and writes
newline-delimited JSON (LF-separated) to stdout, with diagnostics on stderr.
With no positional prompt, it reads the prompt from stdin. For a long-lived
bidirectional JSONL session, use `--mode rpc`.

In text mode (`--mode text`), non-interactive runs (piped stdin or redirected
stdout) print only the final assistant text even without `-p`/`--print`; an
interactive terminal opens the TUI unless `--print` is set. `--mode json` and
`--mode rpc` take precedence over `--print`. Text modes exit `1` on failure,
cancellation, or truncation (keeping partial text and noting truncation on
stderr). An empty one-shot invocation exits `0`.

```sh
cargo run -p vanora -- \
  --mode json \
  --provider anthropic \
  --model '<model-id>' \
  'Inspect the project and summarize its structure' \
  > events.jsonl
```

The first record is the session header (`id` is `null` when persistence is
disabled; resumed sessions retain their original timestamp, `cwd`, and
`parentSession`):

```json
{"type":"session","version":3,"id":"<session-id>","timestamp":"2026-11-18T00:00:00.000Z","cwd":"/path/to/project"}
```

## Workspace trust

When the TUI starts in an unreviewed directory, neither mode is selected.
Use ↑/↓ to select a mode and Enter to confirm. Esc, Ctrl+C, or Enter with
no selection exits Vanora without saving a decision. The next launch asks again.
Restricted mode loads only user configuration while allowing conversation and
workspace reads. Trusting a directory enables its project settings, context
files, prompts, skills, subagent definitions, LSP configuration, and project
permission rules. Project plugins and MCP servers keep their separate approval
gates.

Run `vanora workspace-trust` in a terminal or use `/workspace-trust` or
**Host menu → Workspace trust** in a local tab. The manager pins the current
directory above the saved workspaces. Type to filter paths and press Enter to
review the selected directory. **Add workspace…** accepts an absolute path or
a path starting with `~/`. Choose **Restricted** or **Trusted** and press Enter
to save. Reopen an existing session to apply the change.

**Forget decision** removes the saved decision even if the directory has
moved or disappeared. Files and sessions are preserved. The next interactive
launch asks again. Esc backs out of an edit or closes the list.

Headless commands and Core hosts follow the saved decision for the resolved
directory and default to restricted mode. The following commands write JSON
lines. With redirected input or output, omitting the action also returns the
current directory's status.

```sh
vanora workspace-trust status /path/to/project
vanora workspace-trust trust /path/to/project
vanora workspace-trust restrict /path/to/project
vanora workspace-trust list
```

The shortcuts `/workspace-trust status`, `/workspace-trust trust`, and
`/workspace-trust restrict` apply to the current tab's directory. A tab on
[another computer](server.md#workspaces-tabs-and-trust) only shows the
decision, which has to be made on that computer.

## Saved sessions

```sh
vanora --list-sessions --tool-dir /path/to/project
vanora search --tool-dir /path/to/project
vanora search 'build timeout' --tool-dir /path/to/project
vanora --continue --print --tool-dir /path/to/project 'Summarize where we left off'
vanora --continue --mode rpc --tool-dir /path/to/project
vanora --export SESSION_ID history.html --tool-dir /path/to/project
```

Listing, searching, and exporting read `~/.vanora/sessions/` (or `sessionDir`)
offline without provider credentials.

- **`--list-sessions`**: emits one JSON object per valid session ordered by
  newest user/assistant message (falling back to file mtime): `id`, `name`,
  `createdAtMs`, `entryCount`, `activeLeaf`, `cwd`, `lastMessageAtMs`, and
  `firstMessagePreview` (nullable when unset).
- **`--session` / `--export`**: accept a full ID, unique case-insensitive ID
  prefix, or path to a `<lowercase-hyphenated-id>.jsonl` file. A file outside
  your session directories opens with the permissions of a new session, also
  through `switch_session` in RPC mode. Permissions, plan mode and additional
  directories recorded in it stay out of force, and the next prompt says so.
  `--export` writes the full session tree as standalone HTML (default
  `<tool-dir>/vanora-session-<session-id>.html`; relative paths resolve under
  `--tool-dir`; existing files are replaced atomically) and prints
  `Exported to: <path>`.
- **`--continue` (`-c`)**: resumes the most recently modified session in the
  session store, or starts a fresh one if none exists.
- **Working directory persistence**: new sessions store their resolved working
  directory and restore it on resume unless overridden with `--tool-dir`.
  Sessions without a recorded `cwd` use the current directory with a warning.
- **`vanora search QUERY`**: case-insensitive literal phrase search across
  active branches whose recorded `cwd` matches `--tool-dir` (up to 30 results,
  newest entry first). Each JSONL record contains `sessionId`, `entryId`,
  `sessionName`, `createdAtMs`, `role` (`user`, `assistant`, `compaction`, or
  `title`), and `snippet`. A `title` match targets the newest searchable entry
  in that named session.
- **Interactive history search**: run `vanora search` without a query, or in
  the TUI use `/search [QUERY]`, **Search history**, or `Ctrl+Shift+H`
  (`vanora.historySearch`). In the TUI the search opens in a tab of its own,
  leaving the current session tab untouched; `Esc` closes the search tab. An
  empty query lists saved sessions the way `/resume` does: every session on
  this machine's Core, or the workspace's sessions on another host, with the
  folder, entry count and age. Queries debounce at 250 ms and reuse parsed
  session caches for unchanged files. Pressing `Enter` (or clicking a hit)
  opens that session focused on the match with conversation search active, or
  resumes a listed session without conversation search; pressing `Esc` from the
  root view of a newly opened session tab returns to the search tab.
- **In-conversation search**: `/find [TEXT]`, `Ctrl+F` (`Ctrl+Shift+F` outside
  Windows; `tui.altScreen.search`). `Enter`/`Shift+Enter` or `↓`/`↑` step
  through matches; `Esc` closes.
- **`session_search` tool**: read-only tool available to local CLI/TUI agents
  with persistence enabled (`query`, required `scope`, optional `limit` `1–10`,
  default `5`). `scope: "current_session"` searches only the current
  conversation; `scope: "global"` searches other saved conversations across
  all working directories. The TUI card shows the query and previews up to
  three matches, or reports that none matched. Expand the card to see all
  returned snippets and their session and entry IDs. Remote TUIs offer
  interactive history search to owners and paired devices only.

## Checkpoints

Use `checkpoint` on an idle session. List the points, then preview a restore
with a returned `id` as `targetId`. The scope is `conversation`, `files`, or
`both` (default). To apply the preview, repeat the request with its
`confirmation` token.

```json
{"type":"checkpoint","id":"c1","options":{"action":"list"}}
{"type":"checkpoint","id":"c2","options":{"action":"restore","targetId":"<point-id>","scope":"both"}}
{"type":"checkpoint","id":"c3","options":{"action":"restore","targetId":"<point-id>","scope":"both","confirmation":"<token>"}}
```

`data.status` is `list`, `confirm`, `applied`, `conflict`, or `unavailable`.
Only `applied` changes the session and emits `session_history_changed`.
A point with `files: false` offers conversation recovery only. Choosing a
request restores the state before that request. Each restore adds a return
point for the previous state.

In trusted, writable local Git workspaces, saved sessions use a private Git
object store under the session directory. For a session file opened from
elsewhere, the store is under your own session directory. This requires Git
with SHA-256 support. Vanora compares eligible tracked and non-ignored
untracked files before and after tool batches that may write, including Bash.
Overlapping tool batches in sessions sharing a worktree and session store can
only be restored as conversation. File restore requires an idle worktree.
External edits during a batch can be included. Review the diff before
confirming. Background work after a batch, other worktrees, submodules and
other nested repositories, ignored untracked files, protected paths and
external effects such as pushes are outside this coverage. The project index,
branches and commits stay unchanged.

If Git ignored a file before or after a batch, a restore neither deletes nor
recreates it, even if the batch changed the ignore rules. The preview names
such files. Checkpoints from older versions do not record what was ignored, so
restoring them also leaves the files in place that they show as new.

A branch change, conflicting staged changes or unexpected edits to affected
files stop the restore. Unsupported changes such as symlinks, oversized files
or missing snapshots can leave only conversation recovery available. The
private store limits retained snapshots by age, count and size. Deleting a
session deletes its checkpoint records.

If Vanora stops during a restore, it puts the files back when you next open a
session or run tools in the worktree. A file that changed since then stays as
it is, and Vanora names it.

## Event format

`--mode json` and `--mode rpc` share the same lifecycle event stream:

- `agent_start`, `turn_start`, `agent_end`
- `message_start`, `message_update`, `message_end` (user, assistant, and tool-result messages)
- `tool_execution_start`, `tool_execution_update`, `tool_execution_end`
- `compaction_start`, `compaction_end` (threshold, overflow, and manual compaction)
- `auto_retry_start`, `auto_retry_end` (transient provider retries)
- `turn_end` (final assistant `message` and `toolResults`)

Key event details:

- Assistant `message_start` fires when the provider request starts (`content: []`,
  zero usage, `stopReason: "pending"`); `message_end` holds the completed
  message.
- `message_update` carries cumulative provider `usage` (which may stay zero
  until near completion) and `assistantMessageEvent`. Adapters with typed
  events emit `text_*`, `thinking_*`, and `toolcall_*` (`id`, `toolName`, and
  final `toolCall`); text-only adapters emit `text_start`/`text_delta` at index
  `0` and close the block from the completed message.
- `tool_execution_update` snapshots for `bash` and process output are bounded
  to 50 KiB and 2,000 lines (`partialResult.details.truncated` marks dropped
  output). Final truncated `bash` results include the saved full-output file
  path when available. `durationMs` is omitted when a call fails validation,
  permission checks, or tool lookup before execution.
- `compaction_end` carries `result` (optional `summary`, `firstKeptEntryId`,
  token estimates, and provider `usage`), `aborted: true`, or `errorMessage`.
  Overflow recovery sets `willRetry: true`.
- `agent_end.messages` aggregates `message_end` records for that pass;
  `willRetry: true` precedes `auto_retry_start`.
- Pre-response failures (session setup, compaction) emit `agent_error` and
  close the pass with `agent_end` containing only observed messages.
- Cancellation during tool execution closes the assistant turn and tool results
  before emitting the aborted follow-up turn; cancellation during a provider
  request closes that turn directly.

### Additional runtime records

- `agent_error`: runtime error.
- `agent_settled`: end of prompt execution with `aborted` flag (use alongside
  the final assistant `stopReason` and process exit status).
- `session_info_changed`: session display name changed.
- `goal_todo_state_changed`: full `goal` and `todos` snapshots on tool/runtime
  updates or RPC `set_goal`.
- `context_usage`: `tokens` and `context_window` emitted per turn (and at most
  every 3 s while streaming) when the model's context window is known. Use
  `get_session_stats` for the settled total.

### RPC lifecycle notes

In `--mode rpc`:

- `prompt` returns immediately on acceptance; wait for `agent_settled` for
  completion. `abort` cancels the active prompt (including during image
  attachment preparation) and responds once settled. Queued steering/follow-up
  items remain until drained or cleared with `clear_queue`.
- During generation, `steer` and `prompt` with `streamingBehavior: "steer"`
  request an interruption or skip the current retry delay. The same run
  continues with the new input. A partial reply marked `stopReason: "steered"`
  stays visible in history and is excluded from future model requests,
  including after resume. On OpenAI Responses and Codex WebSockets, Vanora
  keeps completed output items when the response settles. It discards
  unfinished calls and records `aborted before dispatch` for
  calls that finished generating but never ran.
- During tool execution, `steer` waits for the current batch's results,
  including calls that need approval. When `bash` is waiting for output,
  it can return the available output and `sessionId` early and leave the
  process running. `write_stdin` finishes sending any input before it
  yields an output wait. Explicit termination and context compaction finish
  normally. The next request includes the tool results followed by queued
  steering input, even when a background completion arrives at the same time.
- `follow_up` and `prompt` with `streamingBehavior: "followUp"` wait for
  the current work and steering to finish. A `queued` disposition confirms
  receipt. The user message events indicate when the run consumes the input.
  Without an active prompt, `steer` and `follow_up` start one.
- Queued attachments are validated on enqueue and normalized for the active
  model at delivery (unusable images are omitted with a text note). While
  preparing attachments, `get_state` reports `isBusy: true` and
  `isStreaming: false`; manual compaction reports `isCompacting: true` and
  `isStreaming: false`.
- Reply to `interaction_request` with `reply_interaction` (`interactionId`,
  command `id`), receiving `accepted`, `not_pending`, or `wrong_kind` (see
  [server protocol](server.md#websocket-protocol) and
  [Asking the user](ask.md#protocol)). `interaction_response` remains accepted
  for unacknowledged replies.
- For `bash` calls requesting [additional sandbox permissions](sandbox.md#additional-sandbox-permissions),
  reply with `allow_scoped_once` or `deny`. An `allow_once` reply returns
  `wrong_kind` and leaves the request pending. For `request_permissions`,
  reply to each resource with `allow_turn`, `allow_resources_session` or
  `deny`. `get_state` reports the
  session's [`sandboxCapabilities`](sandbox.md#sandbox-status).
- Long-running interactive `bash` calls return a session ID for `write_stdin`
  (collect output, send input, or stop the process group). Exit status arrives
  as a `role: "custom"`, `customType: "runtime_notification"` message.
  Session history can also contain notifications with `display: false`, such
  as a permission change. They are meant for the agent, so clients should not
  show them.

## Default settings

Vanora loads `~/.vanora/settings.json` and `<tool-dir>/.vanora/settings.json`
(project overrides user). Invalid fields are reported to stderr while valid
fields still apply; malformed JSON skips that layer. Use `--agent-dir`
(precedence over `VANORA_AGENT_DIR`, default `~/.vanora`) to change the root
directory for configuration, credentials, and sessions.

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
  "transport": "auto",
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

- **Models and catalog:** `defaultProvider` + `defaultModel` set the startup
  preference (checked against authenticated models, falling back to automatic
  selection). `--provider` / `VANORA_PROVIDER` restricts to one provider;
  `--model` and `--api` override explicitly. The `vanora` provider loads its
  catalog from `/v1/config`. Bundled provider metadata is tracked in
  [`pi-catalog-manifest.json`](../crates/vanora-core/src/runtime/model_catalog/pi-catalog-manifest.json)
  and refreshed from `pi.dev`.
- **llama.cpp** discovers chat and classifier models from a server running in
  [router mode](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md).
  Use `/login llama.cpp` or set `LLAMA_BASE_URL` to the router URL, such as
  `http://127.0.0.1:9931`. Set `LLAMA_API_KEY` if the server requires it.
  Run `vanora --provider llama.cpp --mode json "hello"` to use a discovered
  model. Vanora checks the templates of loaded and sleeping models to offer
  supported thinking levels. Unloaded models appear when the router enables
  automatic loading and retain their last known thinking settings. Use
  `vanora update --models` to refresh the catalog.
- **Google Interactions** uses `GEMINI_API_KEY` with
  `--provider google --api google-interactions --model gemini-4-hydrogen`.
  Vanora sends the full conversation with `store: false` and keeps the
  history locally. The default Google API remains `google-generative-ai` (GenerateContent).
  [Google Interactions](https://aistudio.google.com/docs/interactions-overview)
  requests use your Gemini API key's quota.
- **Fast mode** is available on supported Vanora API, Codex and OpenAI Responses
  models. For Vanora API and Codex, availability depends on your account’s
  model catalog. Select **Fast** in the TUI model picker or
  pass `fast: true` to `set_model` for a model with `supportsFast: true`.
  Fast requests the `priority` tier and may increase usage or API costs.
- **Thinking level:** `defaultThinkingLevel` accepts `off`, `minimal`, `low`,
  `medium` (default), `high`, `xhigh`, or `max`. `modelThinkingLevels` sets
  per-model defaults keyed by `provider/modelId`. `--thinking` overrides for
  the invocation. In the TUI `/thinking` picker, `Enter` applies to the session
  and `Ctrl+S` saves as default. OpenAI Responses and Codex models that
  accept mid-conversation effort changes use the first level as the request
  baseline and send only subsequent changes as `configuration_update` items.
- **Persistent reasoning** lets a supported model manage its time across tool
  calls and verification attempts. Select `--thinking persistent` or use
  `/thinking persistent` in the TUI. Vanora API and OpenAI Responses use a
  [hosted clock and a 24-hour window](https://developers.openai.com/api/docs/guides/persistent-reasoning).
  Codex uses the time budget in your account's model catalog. A task can finish
  early. Longer runs can consume more tokens and increase costs. This choice
  is saved with the session and skipped when cycling through fixed levels.
- **Compaction:** triggers when estimated usage exceeds
  `contextWindow - reserveTokens`, or at `compaction.triggerPercent` (`1–100`,
  or `null` to restore reserve-based calculation; configurable in `/settings` →
  **Auto-compact threshold**). `compaction.modelOverrides` overrides
  `reserveTokens` and/or `keepRecentTokens` per `provider/modelId` (merged per
  field across user and project layers). In a small context window the defaults
  for both are limited to a quarter of the window each. The same limit applies
  to your own values when they add up to the whole window or more.
- **Native compaction** saves encrypted checkpoints. Codex always supports it.
  On Vanora API, the selected Responses model must list `openai-response-compact`
  under `supported_endpoint_types` in `/v1/config`. When you switch models,
  manual and automatic compaction follow the new model's capabilities.
  Codex and eligible models that accept mid-conversation system messages use a
  separate `compaction_trigger` request. Other eligible models also support
  inline compaction through `context_management`. Manual compaction and
  overflow recovery use a separate request. Vanora uses a text summary for
  custom instructions or when native compaction is unavailable or fails.
- **Switching models after native compaction.** If the new model cannot reuse
  the latest encrypted checkpoint, Vanora asks the original model to turn its
  checkpoint into a text summary. If that fails, the selected model summarizes
  the saved history, which can take several requests. This runs before the next
  prompt or manual compaction, even when automatic compaction is off. The
  session saves the text summary for future turns and model switches.
- **`sessionDir`:** directory storing session JSONL files (`~/` expanded;
  relative paths resolve from process cwd; default `~/.vanora/sessions/`).
  Project-level `sessionDir` applies after workspace trust. When RPC opens a
  session by path, edits stay in that file. New sessions, forks and clones
  use the configured store for the current workspace.
- **Queues and switches:** `steeringMode` / `followUpMode` (`all` or
  `one-at-a-time`), `compaction.enabled`, and `retry.enabled` are captured per
  session at creation and restored on resume/fork (changes to auto-compaction
  and auto-retry save on the active branch).
- **Provider transport** applies to OpenAI Responses (`openai-responses`)
  and Codex (`openai-codex-responses`). The default `auto` tries WebSocket
  for Codex and for OpenAI API keys at `https://api.openai.com/v1`.
  A custom Responses gateway can advertise `supportsWebSocketResponses`
  in the model's `compat` object. Automatic continuation on that gateway also
  requires `supportsWebSocketContinuation`. OpenAI clients with `HTTPS_PROXY`
  or `ALL_PROXY` configured default to HTTP. Set `transport` to
  `websocket-cached` or `websocket` to request a direct WebSocket connection.
  With `auto` or `websocket-cached`, a matching history lets Vanora send
  only new input after the previous response ends. `websocket` sends the
  full input even on a reused connection. `sse` forces HTTP. OpenAI Responses
  also uses HTTP for ChatGPT sign-in, injected HTTP transports and side requests.
- **Prompt caching** uses the active session ID by default on compatible routes.
  A model's `compat.promptCacheKeyMode` can be `auto`, `enabled`, or `disabled`.
  For Vanora Responses, `supportsLongCacheRetention` enables the `24h` request
  when long retention is selected. An API-key route through sub2api must also
  enable `supports_long_cache_retention` on the upstream account for Responses.
  `supportsTaskSiblingPromptCache` shares a
  routing key across children of the same role in one parent session.
  `supportsForkPromptCache` allows branches with inherited history to reuse
  the parent's key. Each branch and child keeps its own conversation ID.
- **Responses tool discovery** can use `supportsToolSearch` for deferred
  declarations or `supportsNativeToolSearch` for client-executed native searches.
  `supportsAdditionalTools` together with `supportsMidConvoSystemMessages`
  sends declarations in the conversation. Set `supportsToolRemoval` or
  `supportsToolRedefinition` to `false` on routes that only accept additions.
  Enable these flags only after checking every upstream route for the model.
- **Cache diagnostics** are optional. Set `VANORA_CACHE_TRACE=1` to compare
  successive OpenAI-compatible, Anthropic and Mistral requests in the same
  process. Stderr reports which part changed, how many input items matched
  (up to 4096), WebSocket continuation and provider-reported token counts.
  The session label is local to the process. The trace omits prompt text,
  credentials and cache keys. A matching prefix alone cannot confirm a hit.
- **Responses Lite** is selected automatically for WebSocket requests to
  the official ChatGPT Codex endpoint when the model is marked for Lite in
  the [Codex 0.177.3 model catalog](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/models-manager/models.json).
  On the public OpenAI API and on official Codex models without Lite,
  Vanora waits for the current WebSocket response to finish before sending
  new steering input. See [WebSocket steering](server.md#websocket-steering).
- **Automatic retries** are enabled by default. If the model stream disconnects
  mid-reply, Vanora sends the request again without the partial answer. Clients
  can discard the interrupted reply when `agent_end.willRetry` is true. The default
  limit is three retries after delays of 2, 4, and 8 seconds. Use
  `retry.maxRetries`, `retry.baseDelayMs`, and `retry.maxAgentDelayMs` to adjust
  the limit, initial delay, and delay cap. Use `/auto-retry off` to disable
  automatic retries in the current session.
- **`notifications.taskCompletion`:** `background` (default — unfocused TUI,
  CLI, and RPC), `always`, or `off`. Uses `notify-send`/`kdialog`/`zenity` on
  Linux, `osascript` on macOS, and Windows toast APIs via PowerShell.
  On [Termux](termux.md), Vanora runs `termux-notification` and tries
  `termux-toast` if the notification command cannot start. With Remote and
  the official Relay on, Core also reports finished runs to your other
  signed-in devices unless the setting is `off`. See
  [task notifications](remote-devices.md#task-notifications).
- **`notifications.inputRequest`:** `background` (default), `always`, or
  `off`. With Remote and the official Relay on, Core tells your other
  signed-in devices when a session waits for an answer, an approval, or a
  plan decision. `off` stops these reports. See
  [task notifications](remote-devices.md#task-notifications).
- **`retry.provider`:** HTTP-level retries and timeouts (`maxRetries >= 0`,
  `maxRetryDelayMs >= 0` where `0` disables the 60,000 ms cap,
  `timeoutMs > 0`), independent of agent-level `retry.enabled`. `timeoutMs`
  limits the wait until the provider starts to answer. An answer that stops
  arriving ends after `httpIdleTimeoutMs` (default 300,000, `0` disables it).
- **`enabledModels`:** restricts `Ctrl+P` cycling (`provider/model`,
  `provider/*`, bare model/provider, optional `:thinking` suffix). Resolved in
  order against authenticated models (first duplicate wins; unmatched patterns
  warn on stderr). `--models <patterns>` (comma-separated, repeatable) and
  `/scoped-models` update the same scope.
- In `~/.vanora/models.json`, a model definition or `modelOverrides` entry can
  include an integer `rank` and a short `label`. For example, give a draft model
  `"rank": 3, "label": "draft"` so that a partial scope pattern prefers the
  main model. Lower ranks take priority and the default is zero. An exact ID
  still selects that model. Both `/model` and `/scoped-models` display
  labels and include them in search. Filtering a manually ordered scope keeps
  its saved order.

## Prompt templates

Place Markdown files in `~/.vanora/prompts/` or `<tool-dir>/.vanora/prompts/`
(`review.md` → `/review`). An optional YAML `description` populates
`get_commands` (otherwise the first nonempty body line is used):

```markdown
---
description: Review staged changes
---
Review the staged changes. Focus on ${1:-correctness and error handling}.
```

Invoke via CLI (`vanora '/review "API compatibility"'`) or inside RPC
`prompt`/`steer`/`follow_up` `message` text. Quoted strings form single
arguments; supported placeholders are `$1`, `$2`, …, `$@` / `$ARGUMENTS`,
`${1:-default}`, and `${@:2:3}` (inserted verbatim). Unknown slash commands pass
through as plain text.

Direct `.md` children are loaded at startup; add files or directories with
`--prompt-template PATH` (repeatable) or the `prompts` settings array. Skip
default directories with `--no-prompt-templates`. Precedence is user → project
→ explicit CLI/settings paths (first name wins). Limits: 1 MiB per template,
24 MiB expanded.

## Skills

A skill bundles instructions and optional supporting files, e.g.
`<tool-dir>/.vanora/skills/review/SKILL.md`:

```markdown
---
name: review
description: Review Rust changes for correctness and edge cases.
---
Read references/checklist.md before reviewing the change.
```

The model receives each skill's name, description, and path so it can `read` it
on demand (set `disable-model-invocation: true` to allow explicit invocation
only). Invoke directly with `/skill:review <args>`.

Discovery checks user skill directories first, then `.vanora/skills/` and
`.agents/skills/` in the working directory, then `--skill PATH` (repeatable)
and the `skills` settings array (first name wins; `--no-skills` skips default
directories). `read` may access a selected skill's bundled files by absolute
path. Tool calls follow the session's permission policy.
