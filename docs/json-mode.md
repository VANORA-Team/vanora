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

The first record describes the Vanora session and working directory:

```json
{"type":"session","version":1,"sessionId":"<id-or-null>","toolDir":"/path/to/project"}
```

Subsequent records are serialized `vanora_core::AgentEvent` values, including
text deltas, tool lifecycle events, turn boundaries, cancellation, and agent
completion. The stream therefore follows Vanora's event field names and schema;
it does not claim wire compatibility with Pi's JSON event mode. Read stdout
continuously and split records on LF.

For OpenAI Responses and OpenAI Codex Responses, records can also include
`{"type":"assistant_stream","event":{...}}`. The nested event is a
provider-neutral lifecycle for one assistant response: `start`, text/thinking
`*_start`/`*_delta`/`*_end`, tool-call `*_start`/`*_delta`/`*_end`, then
`done` or `error`. Its `content_index` is the Responses API `output_index`
(the Codex endpoint uses the same field). It identifies one supported output
item: message items normalize to one text block, reasoning items to one
thinking block, and function/custom tool items to one tool call. Indices may
therefore have gaps when an output item is not represented by Vanora's current
assistant content model; they are not offsets into the final flattened
`Completion.content` vector. Tool argument deltas are the serialized JSON form
used by Vanora's tool-call parser, including grammar-tool input conversion.
The nested event fields are:

| Event | Fields |
| --- | --- |
| `start` | none |
| `text_start`, `thinking_start` | `content_index` |
| `text_delta`, `thinking_delta`, `tool_call_delta` | `content_index`, `delta` |
| `text_end`, `thinking_end` | `content_index`, final `content` |
| `tool_call_start` | `content_index`, `id`, `name`, initial serialized `arguments` prefix |
| `tool_call_end` | `content_index`, `id`, `name`, parsed `arguments`, optional `arguments_error` |
| `done` | nullable `stop_reason`, nullable `usage` |
| `error` | `reason`, `message` |

The legacy top-level `text_delta` records are still emitted with each text
increment for existing clients.

This first stream-event implementation covers the public OpenAI Responses SSE
adapter and OpenAI Codex Responses over SSE and WebSocket. It does not add these
events to other provider adapters. `assistant_stream.done` and
`assistant_stream.error` end a provider response; `turn_end` is emitted later
by the agent after tool execution and any follow-up response. A stream starts
on its first typed provider event. Failures before that point (for example an
HTTP error or an invalid first event) use the ordinary provider/turn error
path and do not create a stream with no matching terminal event. If cancellation
interrupts a started stream, Vanora emits `assistant_stream.error` with reason
`aborted` before the agent's cancellation and turn-end events.

`agent_end` marks one core agent pass. `agent_settled` follows when this prompt
invocation has no further automatic continuation; its `aborted` field
distinguishes cancellation from normal settlement. Cancellation may leave
queued input for a later prompt. This lifecycle boundary follows Pi's JSON/RPC
event contract, while message snapshots and provider-level streaming events
still use Vanora's event model.

With no positional prompt, Vanora reads the prompt from stdin before starting
the session. JSON mode does not accept RPC commands on stdin; use `--mode rpc`
for prompt, steering, follow-up, abort, session, and history commands.
