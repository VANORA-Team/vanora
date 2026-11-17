# JSON event mode

`vanora --mode json` runs one prompt through the shared `AgentSession` runtime
and writes newline-delimited JSON records to stdout. Diagnostics remain on
stderr. This is a one-shot event stream; use `--mode rpc` for a long-lived,
bidirectional JSONL process.

In text mode, `vanora -p` prints the final assistant's text after the prompt
settles. The default text mode streams output. Both text modes exit with
status `1` on failure, cancellation, or truncation. A truncated response keeps
its available text and reports truncation on stderr.

```sh
cargo run -p vanora-cli -- \
  --mode json \
  --provider anthropic \
  --model '<model-id>' \
  'Inspect the project and summarize its structure' \
  > events.jsonl
```

The first record is the session header. `id` is `null` when session
persistence is disabled.

```json
{"type":"session","version":3,"id":"<session-id>","timestamp":"2026-11-18T00:00:00.000Z","cwd":"/path/to/project"}
```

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
Incremental usage is reported as zero.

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

## Additional Vanora records

`agent_error` reports runtime errors. `agent_settled` marks the end of the
prompt invocation and includes its `aborted` flag. In JSON mode, use those
records and the final assistant's `stopReason` to determine the model outcome.
The exit status reports whether the runtime returned an error.
`session_info_changed` reports changes to the session's display name.

Goal and TODO mutations emit `goal_todo_state_changed` with complete `goal`
and `todos` state snapshots. JSON mode and RPC both deliver this event as soon
as a tool mutation is persisted, before the current turn ends.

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
Explicit paths take precedence over project templates, which take precedence
over user templates. `--no-prompt-templates` skips both default directories.
Restart the CLI or RPC process to load file changes. Template files may be
up to 1 MiB, and expanded text may be up to 24 MiB.
