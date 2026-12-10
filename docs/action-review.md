# Independent action review

Vanora can evaluate proposed tool calls with a separate review request for
necessity and scope. Tool permissions and sandbox policy continue to govern
execution.

## Configure review

Set `actionReview` in `~/.vanora/settings.json` (or under `VANORA_AGENT_DIR`).
This setting is user-level only.

```json
{
  "actionReview": {
    "mode": "observe",
    "model": "typesafe/jev-latest"
  }
}
```

- `mode`: `off` (default), `observe`, or `suggest`. `observe` records results
  without pausing tool execution. `suggest` additionally pauses duplicate reads
  when an identical request already succeeded and the local file is unchanged,
  reporting the reason and allowing a repeat through the normal permission checks. Settings propagate
  to worker agents and durable runs started by the host.
- `model`: optional `provider/model` entry from Vanora's classifier catalog.
  For TypeSafe, configure provider authentication or set `TYPESAFE_API_KEY`.
  Without a model, only local checks run. The classifier receives structured
  action metadata and runtime evidence (such as modified Rust file count and a
  candidate package), excluding conversation text, raw command lines, file
  contents, edits, queries, and delegation prompts.
- `automaticTools`: optional list of exact tool names to trigger automatically
  (an empty list limits review to explicit calls). Defaults to shell, local
  file/search, web query, MCP, agent delegation, and workflow tools.
- `requiredActions`: exact `{ "tool": ..., "arguments": ... }` entries marked
  required locally. Direct RPC `bash` commands are also marked user-required.

Override `mode` per process with `--action-review <off|observe|suggest>` on
`vanora` or `vanora serve`, or at runtime with
`AgentSession::set_action_review_mode`.

## Review a proposal and inspect results

When enabled, the agent can call `action_review` with `tool` and `arguments` to
evaluate a proposal without running it:

```json
{"tool":"bash","arguments":{"command":"cargo test --workspace --locked"}}
```

With no arguments, `action_review` returns recent reviews newest first. Up to
64 records are kept in memory and exposed to embedders via
`AgentSession::recent_action_reviews`.

For Cargo workspace test runs, Vanora can derive a narrower candidate package
command from the working tree and workspace manifests. Classifier
recommendations are logged in review history without pausing execution;
indeterminate or unavailable results proceed through the normal tool path.
