# JSON event mode

`vanora --mode json` runs one prompt through the shared `AgentSession` runtime
and writes newline-delimited JSON records to stdout. Diagnostics remain on
stderr. This is a one-shot event stream; use `--mode rpc` for a long-lived,
bidirectional JSONL process.

```sh
cargo run -p vanora-cli -- \
  --mode json \
  --provider anthropic \
  --model '<model-id>' \
  'Inspect the project and summarize its structure' \
  > events.jsonl
```

The first record remains Vanora's session header:

```json
{"type":"session","version":1,"sessionId":"<id-or-null>","toolDir":"/path/to/project"}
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
on success, `aborted: true` when cancelled, or `errorMessage` when it fails;
successful overflow recovery sets `willRetry: true`. A result includes the
summary when locally generated, the first retained session entry ID when one
exists, token estimates, and provider usage when available. Manual compaction
events are emitted by RPC `compact` commands.

Streaming `message_update` records contain `usage` and
`assistantMessageEvent`, without a cumulative assistant snapshot. OpenAI
Responses and Codex Responses map their typed text, thinking, and tool-call
block events. Provider output indexes are mapped to the represented content
block indexes; tool-call start includes the Pi-required `id` and `toolName`,
and tool-call end includes a Pi `toolCall` object. Other providers map their
actual text deltas to `text_start`/`text_delta` updates, then use the completed
message to close the text block when a live text delta started it. Generic text
deltas use content index zero because those adapters do not expose their live
block index; the final message has the authoritative content order. No
thinking or tool-call block updates are inferred from a completed message.
Incremental usage is reported as zero because these adapters do not expose it
before completion; the final assistant message carries authoritative usage.

RPC retains its `RpcOutputRecord::Event` envelope and uses the same event
mapping for its event payloads. Its command, response, interaction, and session
records remain as documented in the RPC protocol.

In `--mode rpc`, answer `interaction_request` with `reply_interaction` to
receive the same `accepted`, `not_pending`, or `wrong_kind` result as the
[server protocol](server.md#websocket-protocol). Use `interactionId` for the
number from the request and `id` for command correlation. The legacy
`interaction_response` record remains available for replies that need no
command acknowledgement.

## Vanora compatibility records

The mapping is additive for existing Vanora consumers. Records that have no
Pi event equivalent keep their existing type and fields: `warning`,
`text_delta`, `assistant_stream`, `tool_call_start`, `tool_call_end`,
`agent_error`, `agent_cancelled`, and `agent_settled`. Tool calls therefore
produce the Pi execution events plus Vanora's original `tool_call_*` records.
Vanora's `turn` field remains on `turn_start` and `turn_end`; `turn_end` also
retains its Vanora usage, stop reason, response ID, and error fields. These
additional records and fields are Vanora extensions to the Pi-compatible
event stream; Pi clients can ignore them. `agent_end.messages` is assembled
from the actual `message_end` records observed in the pass; `willRetry` is
always false because this runtime does not retry automatically.

Goal and TODO mutations emit `goal_todo_state_changed` with complete `goal`
and `todos` state snapshots. JSON mode and RPC both deliver this event as soon
as a tool mutation is persisted, before the current turn ends.

Vanora's `assistant_stream` is emitted only by OpenAI Responses and Codex
Responses (SSE and Codex WebSocket). It retains the provider adapter's raw
`output_index` as `content_index`, which may have gaps for output items that
Vanora cannot represent. The Pi `assistantMessageEvent` mapping uses compact
indexes for the represented content blocks. Raw `tool_call_delta` arguments
remain serialized JSON text in the Vanora event; Pi events use
`toolcall_delta` with the same argument delta.

## Deliberate gaps

- The core emits bounded output deltas rather than Pi's direct `onUpdate`
  snapshots. For Bash/Process output, the JSON mapper reconstructs a current
  snapshot from observed `ToolCallOutput` deltas
  and emits `tool_execution_update`, while retaining the original
  `tool_call_output` delta event. Snapshots keep at most 50 KiB and 2,000 lines;
  dropped bytes/lines are indicated by `partialResult.details.truncated`. This
  cannot recover bytes the core omitted before emitting a delta and does not
  include a complete-output path while the command is running. When model Bash
  output is truncated, its final result details include the saved full-output
  path when available.
- Only OpenAI Responses and Codex Responses provide typed thinking and tool
  argument deltas. Other providers do not emit Pi `thinking_*` or `toolcall_*`
  message updates; completed tool calls still produce the real
  `tool_execution_start`/`tool_execution_end` events.
- Local failures before an assistant response, such as session setup or
  compaction errors, remain `agent_error` events. The mapper closes the started
  agent pass with `agent_end` using only messages already observed; it does not
  invent a failed assistant message or a `turn_end` without one.
- Cancellation during tool execution closes the assistant tool-call turn and
  its tool results, then emits the aborted follow-up turn and assistant
  message. Cancellation during a provider request closes that request's
  assistant message and turn directly.
- Provider-specific `assistant_stream` records are a Vanora extension and are
  not Pi's assistant message event format.

Read stdout continuously and split records on LF. With no positional prompt,
Vanora reads the prompt from stdin before starting the session. JSON mode does
not accept RPC commands on stdin; use `--mode rpc` for prompt, steering,
follow-up, abort, session, and history commands.
