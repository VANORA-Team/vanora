# Independent action review

Vanora can review a proposed tool action using a separate decision request. Suggestions address necessity and scope. Tool permissions and sandbox policy still govern execution.

## Configure review

Set `actionReview` in your user `~/.vanora/settings.json` (or the settings file under `VANORA_AGENT_DIR` if set):

```json
{
  "actionReview": {
    "mode": "observe",
    "model": "typesafe/jev-latest"
  }
}
```

`mode` defaults to `off`. `observe` records results without pausing a tool for a classifier response. `suggest` also pauses a repeat read when Vanora has verified the same request succeeded and the local file content is unchanged. The result explains how to reissue the action once to continue. Review settings apply to worker agents and durable conversations started by the configured host.

`model` is an optional `provider/model` reference from Vanora's classifier catalog. For TypeSafe, configure provider authentication or set `TYPESAFE_API_KEY`. With no model, Vanora reports local determinations and insufficient evidence. The configured model receives a limited projection of the proposed action and runtime evidence, such as the number of modified Rust files and a candidate package. Conversation messages, raw command lines, file contents, source edits, query text, and delegation prompts are kept out of the classifier input.

Set `automaticTools` to a list of exact tool names to customize triggering. An empty list enables explicit review only. The default covers shell commands, local file and search tools, web queries, MCP tools, agent delegation, and workflows. Project settings cannot configure the review backend. Use `requiredActions` to declare exact required proposals as objects with `tool` and `arguments`. Vanora records matching proposals as required locally. A command entered through direct RPC Bash is also recorded as user-required.

Override the mode for a CLI invocation with `--action-review off`, `--action-review observe`, or `--action-review suggest`. The same flag is available on `vanora serve`. Applications embedding Vanora can use `AgentSession::set_action_review_mode` to change the mode of a live session.

## Review a proposal and inspect results

When review is enabled, the agent can call `action_review` with `tool` and `arguments` to inspect a proposal without executing it. For example:

```json
{"tool":"bash","arguments":{"command":"cargo test --workspace --locked"}}
```

With no arguments, the tool returns recent independent reviews in completion order, newest first. The session retains up to 64 records in memory. Host applications can also read them via `AgentSession::recent_action_reviews`.

For a simple Cargo workspace test, Vanora can derive a candidate package command from the working tree and workspace manifests. This candidate describes the observed changes relative to the current checkout. Cross-package impact and instructions that require a full test run may require additional evidence. Classifier recommendations appear in the review history and never pause a command. Indeterminate or unavailable review results leave execution to the normal tool path.
