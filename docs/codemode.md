# CodeMode

Vanora provides a fixed `codemode` tool for running model-written JavaScript
against the built-in tool set. It follows the basic call shape used by Pi's
`packages/codemode` and `packages/coding-agent/src/extensions/codemode`: the
script runs in QuickJS, nested tool results stay inside the script, and only
the script's output and return value become the outer tool result.

In a compact session, load `codemode` with `tool_search` before calling it.
Use `"toolExposure": "full"` or `codemode.mode: "only"` to expose it immediately.
The related `codemode_wait` and `codemode_terminate` controls become available
through tool discovery as well.

```js
const source = await tools.read({ path: "Cargo.toml" });
text(source.slice(0, 300));
return { bytes: source.length };
```

In a live session, `codemode({ code })` collects output for up to 250 ms by
default. A queued or running script returns a stable `cell_id`. Core
sends a completion notification to the same session, then the model can
collect the result. Set `yield_time_ms` to adjust the initial window, up to
an effective maximum of 1000 ms. One-shot runs without a completion route
execute a bare call inline.

```js
// Start a cell and stop waiting after 250 ms.
const running = await tools.codemode({
  code: "return await tools.bash({ command: 'sleep 5' });",
  yield_time_ms: 250,
});
// After Core reports that the cell has finished:
const done = await tools.codemode_wait({ cell_id: running.cell_id });
// Or cancel it:
await tools.codemode_terminate({ cell_id: running.cell_id });
```

`codemode_wait` returns the available result immediately by default.
An explicit `yield_time_ms` can wait up to 1000 ms. Workflow runs follow
the same completion path and use `workflow result` to collect the output.
`codemode_terminate` cancels the
script and aborts its cell worker, returning `Script terminated` with the
partial output. Unknown, pruned, and terminated cell ids return a clear error.
Each live session can retain up to 64 CodeMode cells and 64 Workflow runs,
pruning finished records from the corresponding tool when it needs room.
Cell IDs belong to the session that started them.
Saved conversations restore [Workflow results](subagents.md#workflow-and-web-tools)
when reopened. CodeMode cells are held in the live session.

`ALL_TOOLS` lists tools callable from the script and their descriptions.
`searchTools()` and `describeTool()` use that same list. Use the model's
tool list or `tool_search` to find top-level tools such as `workflow`.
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
parallel dispatcher, `agent` uses its existing worker, and `goal`/`todo`
mutate the cell's cloned state until the result is consumed.
`models.classify()` and `models.generateImages()` are authorized before they
run: `ask` prompts and remembers an `AllowSession` decision, `read-only`
rejects them, and `allow` runs them. Catalog and discovery calls do not consume
provider APIs.

Each execution has a 256 MiB QuickJS heap limit and a 512 KiB stack limit. A
script may produce at most 100,000 text/image/console items or 16 Mi characters
of output; the final tool result is bounded by `max_output_tokens` (default
10,000), with longer text saved to a temp file. CodeMode and Workflow each
have their own process-wide pool, with 2 workers by default and a range of
1–16. Configure CodeMode with `codemode.workers` or `VANORA_CODEMODE_WORKERS`.
Configure Workflow with `workflow.workers` or `VANORA_WORKFLOW_WORKERS`.
A value in `settings.json` overrides its environment variable. A script
waits up to 60 seconds for a worker in its pool.
CodeMode and Workflow report `queued` while waiting for a slot and `running`
once admitted. If the wait ends before admission, the result says the script
did not start and includes `failureStage: "worker_admission"`.
The default deadline is unset; the first-line `// @options:
{"max_output_tokens": 10000, "timeout_ms": 60000}` directive may set a deadline
up to 2,147,483,647 ms. A script waiting on a promise with no pending host call
fails instead of waiting indefinitely.

Cancellation requests an interrupt in QuickJS and drops any nested tool future
currently being awaited. Nested tools retain their own existing cancellation
behavior; a side effect already accepted by a tool follows that tool's normal
lifecycle. Background cells run as tokio tasks; the QuickJS runtime uses the
thread-safe `rquickjs` parallel feature. If an engine builtin does not poll
QuickJS's interrupt hook, its worker may remain occupied until that builtin
returns; its runtime admission slot stays reserved for that lifetime.

A background cell owns only cloned, owned state. Goal/TODO changes, CodeMode
store writes, session permission grants, and buffered events are applied when
the cell result is consumed by `codemode`, `codemode_wait`, or
`codemode_terminate`; nested tool side effects other than that state still
happen while the cell runs. A terminated cell's unapplied goal/TODO/store
changes are discarded. A completed cell applies its Goal and TODO changes only
if the corresponding contracts still match its starting state. Runtime usage
accounting is preserved.

## Current scope

This port focuses on the runtime behavior of
[Pi CodeMode](https://github.com/earendil-works/pi/blob/v1.7.0/packages/codemode/README.md).
It supports JavaScript, nested built-in and MCP tools, `ALL_TOOLS`, `searchTools`,
`describeTool`, `describeNamespace`, text/console/return output, `image()`,
`exit()`, `models.classify`/`models.generateImages`, timeout and resource
limits, conversation-scoped `store()`/`load()`, the `codemode.mode` / `inlineBudget`
settings, and background cells with `yield_time_ms`, `codemode_wait`, and
`codemode_terminate`. Stateless nested tools run concurrently. `agent` runs
on its own worker thread. Scripts can call `goal` and `todo`; state changes are
persisted when the cell result is consumed, using the same session entries as
direct calls. Completed synchronous state changes are still applied even if the
script later fails.

## Workflow helpers

`agent(input)`, `parallel(tasks)`, `pipeline(items, mapper)`, and `phase(name)`
are available in every script. `agent` calls `tools.agent`. Call `agent()`
first and pass its promises to `parallel`. Passing task objects directly
raises a type error.

```js
const results = await parallel([
  agent({ agent: "explorer", task: "Inspect the config" }),
  agent({ agent: "explorer", task: "Check the tests" }),
]);
return results;
```

`pipeline` runs a mapper over items one at a time. `phase` prints a
`## phase: <name>` marker. Intermediate results stay in script variables.
CodeMode exposes the script's returned value and console output.

The separate `workflow` tool exposes `agent`, the read-only file tools
(`read`, `grep`, `find`, `ls`), and read-only web tools. Its script delegates
edits and commands to agents. An awaited single `agent()` step uses the target
directory selected by `cwd` and honors its role's default isolation: `explorer`
runs directly in place, while `worktree` roles (`worker`, `default`) isolate in
an independent Git worktree by default inside a Git repository and fall back to
`direct` for non-Git directories. Pass `isolation: "worktree"` to require a Git
worktree or `isolation: "direct"` for intentional in-place execution. See
[subagent permissions and directory selection](subagents.md#working-directory-and-isolation).

If a workflow yields, it returns a `run_id`. `status` shows the phase and
live subagent progress. `result` also returns completed steps while other
steps run. `cancel` stops unfinished steps and keeps completed results
available under the same ID.

The first-line `@options` directive applies to workflows as well. Its
`timeout_ms` covers the script and the time spent waiting for its subagents.
