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
name remains available with bracket syntax. `text(value)` and `console.log()`
through `console.debug()` add visible output; `return value` adds a final value,
and `exit()` ends a script successfully. Nested tool errors reject their
promises, so JavaScript `try`/`catch` and `Promise.allSettled()` can handle them.

## Sandbox and limits

The runtime is embedded with `rquickjs` and is created without QuickJS's module
loader, the `std`/`os` host libraries, or Node APIs. It exposes no filesystem,
network, module loading, timers, or general Rust host functions. `WebAssembly`
is removed before the script runs. The only bridge to the host is the list of
tool wrappers; each nested call is dispatched through the same `tools::execute`
path as a direct model call, including permission checks and the configured
workspace restrictions.

Each execution has a 64 MiB QuickJS heap limit, a 256 KiB stack limit, a
128 KiB source limit, at most 64 nested tool calls, and at most 64 KiB of final
tool output. At most two runtimes run at once. The default deadline is 60
seconds and the first-line `// @options: {"timeout_ms": 30000}` directive may
set a shorter deadline, up to 120 seconds. A script waiting on a promise with
no pending tool call fails instead of waiting indefinitely.

Cancellation requests an interrupt in QuickJS and drops any nested tool future
currently being awaited. Nested tools retain their own existing cancellation
behavior; a side effect already accepted by a tool follows that tool's normal
lifecycle. The runtime runs on a dedicated blocking worker so synchronous
JavaScript computation does not occupy the agent's async worker thread. If an
engine builtin does not poll QuickJS's interrupt hook, its worker may remain
occupied until that builtin returns; its runtime admission slot stays reserved
for that lifetime.

## Current scope

This is the first executable vertical slice, not a full port of Pi's CodeMode
package or extension UI. It supports JavaScript, nested built-in tools,
`ALL_TOOLS`, text/console output, return values, `exit()`, timeout, and resource
limits. It does not yet implement persistent `store()`/`load()`, image output,
discovery/model globals, TypeScript declarations, or extension hooks. Scripts
can call `goal` and `todo`; state changes are persisted by the outer agent loop
before each nested result is returned to the script, using the same session
entries as direct calls. This also preserves completed state changes if the
script later fails or is cancelled.
