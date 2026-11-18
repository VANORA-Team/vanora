# CodeMode

Vanora provides a fixed `codemode` tool for running model-written JavaScript
against the built-in tool set. It follows the basic call shape used by Pi's
`packages/codemode` and `packages/coding-agent/src/extensions/codemode`: the
script runs in QuickJS, nested tool results stay inside the script, and only
the script's output and return value become the outer tool result.

```js
const source = await tools.read({ path: "Cargo.toml" });
text(source.slice(0, 300));
return { bytes: source.length };
```

`ALL_TOOLS` lists callable tools and their descriptions. Tool names that are
not JavaScript identifiers are available with underscores, and the original
name remains available with bracket syntax. `text(value)` adds visible output;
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
Nested tool calls are dispatched through the same `tools::execute` path as a
direct model call, including permission checks and workspace restrictions.
`models.classify()` and `models.generateImages()` are authorized before they
run: `ask` prompts and remembers an `AllowSession` decision, `read-only`
rejects them, and `allow` runs them. Catalog and discovery calls do not consume
provider APIs.

Each execution has a 256 MiB QuickJS heap limit and a 512 KiB stack limit. A
script may produce at most 100,000 text/image/console items or 16 Mi characters
of output; the final tool result is bounded by `max_output_tokens` (default
10,000), with longer text saved to a temp file. At most two runtimes run at
once, and a script waits up to 60 seconds for a free worker. The default
deadline is unset; the first-line `// @options: {"max_output_tokens": 10000,
"timeout_ms": 60000}` directive may set a deadline up to 2,147,483,647 ms. A
script waiting on a promise with no pending host call fails instead of waiting
indefinitely.

Cancellation requests an interrupt in QuickJS and drops any nested tool future
currently being awaited. Nested tools retain their own existing cancellation
behavior; a side effect already accepted by a tool follows that tool's normal
lifecycle. The runtime runs on a dedicated blocking worker so synchronous
JavaScript computation does not occupy the agent's async worker thread. If an
engine builtin does not poll QuickJS's interrupt hook, its worker may remain
occupied until that builtin returns; its runtime admission slot stays reserved
for that lifetime.

## Current scope

This is a focused port of Pi's CodeMode behavior, not its extension UI. It
supports JavaScript, nested built-in and MCP tools, `ALL_TOOLS`, `searchTools`,
`describeTool`, `describeNamespace`, text/console/return output, `image()`,
`exit()`, `models.classify`/`models.generateImages`, timeout and resource
limits, conversation-scoped `store()`/`load()`, and the `codemode.mode` /
`inlineBudget` settings. Stateless nested tools run concurrently; `subagent`
runs on its own worker thread. Scripts can call `goal` and `todo`; state changes
are persisted by the outer agent loop before each nested result is returned to
the script, using the same session entries as direct calls. This also preserves
completed state changes if the script later fails or is cancelled.
