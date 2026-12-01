# CodeMode

Vanora provides a fixed `codemode` tool for running model-written JavaScript
against the built-in tool set. It follows the inline call shape used by Pi's
`packages/codemode` and `packages/coding-agent/src/extensions/codemode`: the
script runs in QuickJS to completion, nested tool results stay inside the
script, and only the script's output and return value become the outer tool
result.

In a compact session, load `codemode` with `tool_search` before calling it.
Use `"toolExposure": "full"` or `codemode.mode: "only"` to expose it immediately.

```js
const source = await tools.read({ path: "Cargo.toml" });
text(source.slice(0, 300));
return { bytes: source.length };
```

`codemode` is purely inline tool composition: it takes `{ code }` and returns
the completed script output in the same call. It does not spawn background
cells or expose subagent orchestration helpers (`agent`, `parallel`, `pipeline`,
`phase`). For multi-stage subagent orchestration, use the independent
[`workflow`](subagents.md#workflow-and-web-tools) tool instead.

`ALL_TOOLS` lists tools callable from the script and their descriptions.
`searchTools()`, `describeTool()`, and `describeNamespace()` use that same
list. Use the model's tool list or `tool_search` to find top-level delegation
tools such as `agent` or `workflow`.
Tool names that are not JavaScript identifiers are available with underscores,
and the original name remains available with bracket syntax. `text(value)` adds visible output;
`console.log()` through `console.debug()` are collected after text/return output
in a `<console_output>` block. `return value` adds a final value, and `exit()`
ends a script successfully. Nested tool errors reject their promises, so
JavaScript `try`/`catch` and `Promise.allSettled()` can handle them.

`store(key, value)` and `load(key)` keep JSON-compatible values between
successful CodeMode calls in the same conversation. Keys must be strings;
`store(key, undefined)` deletes a key. `load()` returns a copy, so changing a
loaded object does not write it back. A serialized value is limited to 256 Ki
characters and the complete serialized store to 1 Mi characters. Writes from a
failed script are discarded. Persistent sessions save changes on the active
session branch and restore them when resumed or forked. Store writes are
authorized separately: `read-only` rejects them, and `ask` prompts unless the
session already allowed store updates.

## Sandbox and limits

The runtime is embedded with `rquickjs` and is created without QuickJS's module
loader, the `std`/`os` host libraries, or Node APIs. It exposes no filesystem,
network, module loading, timers, or general Rust host functions. `WebAssembly`
is removed before the script runs. The host exposes four bridges: console/text
output, nested tool dispatch, tool discovery, and the `models` namespace.
Nested tool calls use the same authorization, workspace, cancellation, and
output-limit paths as direct model calls; stateless tools run through the
parallel dispatcher, and `goal`/`todo` mutate the session's state when the
script completes.
`models.classify()` and `models.generateImages()` are authorized before they
run: `ask` prompts and remembers an `AllowSession` decision, `read-only`
rejects them, and `allow` runs them. Catalog and discovery calls do not consume
provider APIs.

Each execution has a 256 MiB QuickJS heap limit and a 512 KiB stack limit. A
script may produce at most 100,000 text/image/console items or 16 Mi characters
of output; the final tool result is bounded by `max_output_tokens` (default
10,000), with longer text saved to a temp file. CodeMode and Workflow each
have their own independent process-wide pool, with 2 workers by default and a
range of 1–16. Configure CodeMode with `codemode.workers` or
`VANORA_CODEMODE_WORKERS`. Configure Workflow with `workflow.workers` or
`VANORA_WORKFLOW_WORKERS`. A value in `settings.json` overrides its environment
variable. A script waits up to 60 seconds for a worker in its pool. If the wait
ends before admission, the result says the script did not start and includes
`failureStage: "worker_admission"`.
The default deadline is unset; the first-line
`// @options: {"max_output_tokens": 10000, "timeout_ms": 60000}` directive may
set a deadline up to 2,147,483,647 ms. Continuous synchronous JavaScript
execution without yielding to a host call is capped at 30 seconds so tight
loops cannot hang indefinitely. A script waiting on a promise with no pending
host call fails instead of waiting indefinitely.

Cancellation requests an interrupt in QuickJS and drops any nested tool future
currently being awaited. Nested tools retain their own existing cancellation
behavior; a side effect already accepted by a tool follows that tool's normal
lifecycle.

## Current scope

This port focuses on the runtime behavior of
[Pi CodeMode](https://github.com/earendil-works/pi/blob/v1.7.0/packages/codemode/README.md).
It supports JavaScript, nested built-in and MCP tools, `ALL_TOOLS`, `searchTools`,
`describeTool`, `describeNamespace`, text/console/return output, `image()`,
`exit()`, `models.classify`/`models.generateImages`, timeout and resource
limits, conversation-scoped `store()`/`load()`, and the `codemode.mode` /
`inlineBudget` settings. Stateless nested tools run concurrently. Scripts can
call `goal` and `todo`; state changes are persisted when the script finishes
using the same session entries as direct calls.
