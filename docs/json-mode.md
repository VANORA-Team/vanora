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

`agent_end` marks one core agent pass. `agent_settled` follows when this prompt
invocation has no further automatic continuation; its `aborted` field
distinguishes cancellation from normal settlement. Cancellation may leave
queued input for a later prompt. This lifecycle boundary follows Pi's JSON/RPC
event contract, while message snapshots and provider-level streaming events
still use Vanora's event model.

With no positional prompt, Vanora reads the prompt from stdin before starting
the session. JSON mode does not accept RPC commands on stdin; use `--mode rpc`
for prompt, steering, follow-up, abort, session, and history commands.
