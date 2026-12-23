# CodeMode

The `codemode` tool executes model-written JavaScript against built-in and MCP
tools inside QuickJS. It accepts `{ code }` and waits for completion. Nested
tool results stay inside the script; only emitted output and the return value
become the outer tool result.

In a compact session, discover `codemode` with `tool_search` first. The
[tool search result](mcp.md#tool-exposure) includes the script instructions
and available tools. Use `tool_call` with `name` set to `codemode` and
`arguments` set to `{ code }` when using standard function calling. To expose
`codemode` immediately, use `"toolExposure": "full"` or `codemode.mode: "only"`.

```js
const source = await tools.read({ path: "Cargo.toml" });
text(source.slice(0, 300));
return { bytes: source.length };
```

For multi-stage subagent orchestration (`agent`, `parallel`, `pipeline`,
`phase`), use [`workflow`](subagents.md#workflow-and-web-tools).

### Script globals

- `tools` exposes callable built-in and MCP tools. Non-identifier names are
  exposed with underscores and via bracket notation. Pass one argument object
  or omit it when the tool accepts an empty object. Extra positional arguments
  and inputs that fail schema validation reject the promise before
  authorization. Scripts can handle rejected calls with `try`/`catch` or
  `Promise.allSettled()`. Tool functions also accept the standard array
  mapping callback arguments, as in `inputs.map(tools.read)`.
- `await api("read", "github", { query: "release", namespace: "github" })`
  returns TypeScript declarations for tools, namespaces and searches in one
  string. Large namespaces return a name index. A tool can be called with
  different capitalization or punctuation when the spelling is unambiguous.
  The same permissions and tool visibility apply to every spelling.
- `ALL_TOOLS`, `searchTools()`, `describeTool()`, `describeNamespace()`:
  inspect callable tools and descriptions. Each `ALL_TOOLS` entry includes
  its `inputSchema` and `outputSchema`. The `codemode` section lists
  callable tools and MCP namespaces. The tool description stays stable when
  the catalog changes. `codemode.inlineBudget` caps the estimated tokens for
  optional declarations and defaults to zero. In `only` mode, declarations
  hidden from the top-level tool list are included even at zero budget.
  Use top-level `tool_search` for delegation tools such as `agent` or `workflow`.
- `text(value)` / `image(dataUrlOrImageBlock)`: emit text or an image (saved to
  a temporary copy whose path is reported).
- `console.log()` through `console.debug()`: collected after text/return output
  in a `<console_output>` block.
- `return value` / `exit()`: return a final value or end the script cleanly.
- `store(key, value)` / `load(key)`: persist JSON-compatible values across
  successful CodeMode calls in the same conversation (`store(key, undefined)`
  deletes a key; `load()` returns a deep copy). Limits are 256 Ki characters
  per serialized value and 1 Mi characters total. Writes from failed scripts
  are discarded. Persistent sessions save store state on the active branch for
  resume and fork. Store writes require separate authorization. Read-only and
  Plan modes refuse updates. A session approval covers later updates unless
  an explicit `ask` rule requires a new decision.

### Image generation

Use `models.getAvailableOfType("image", provider)` to find models for an
account. OpenRouter models select either the chat or dedicated image endpoint
from the catalog. Radius models use the account's gateway. Pass image blocks
as input only when the model lists `"image"` in `input`.

Vanora API uses text prompts and returns PNG images. Sign in with `/login vanora`
or set `VANORA_DEV_API_KEY`. To generate an image in CodeMode, select an available
model and request a size in pixels. The returned dimensions may differ.

```js
const [model] = await models.getAvailableOfType("image", "vanora");
if (!model) throw Error("No Vanora image model available");
const result = await models.generateImages(model, {
  input: [{ type: "text", text: "Draw a red canoe on a quiet lake" }],
}, { size: "1536x1024", quality: "high" });
if (result.stopReason !== "stop") throw Error(result.errorMessage);
for (const block of result.output) image(block);
```

For a permanent workspace file, ask the agent to use
[`image_generate`](subagents.md#image_generate). OpenRouter also accepts an
aspect ratio in CodeMode.

```js
const [model] = await models.getAvailableOfType("image", "openrouter");
if (!model) throw Error("No OpenRouter image model available");
const result = await models.generateImages(model, {
  input: [{ type: "text", text: "Draw a red canoe on a quiet lake" }],
}, { aspectRatio: "16:9" });
if (result.stopReason !== "stop") throw Error(result.errorMessage);
for (const block of result.output) {
  if (block.type === "image") image(block);
  else text(block.text);
}
```

## Sandbox and limits

Scripts run in embedded QuickJS (`rquickjs`) exposing only four host bridges:
console/text output, nested tool dispatch, tool discovery, and `models`.
Filesystem access, networking, timers, module loading, Node APIs, QuickJS
`std`/`os`, and `WebAssembly` are unavailable.

Nested tool calls follow the same authorization, workspace, cancellation, and
output-limit rules as direct calls, and pass the same
[plugin hooks](plugins.md#entry-points); stateless tools run concurrently. `goal`
and `todo` mutations persist on script completion using normal session entries.
Each `tools.bash(...)` call that requests [additional sandbox permissions](sandbox.md#additional-sandbox-permissions)
requires separate approval. Default calls use any resources the owner granted
to the current turn or session through `request_permissions`.
`models.classify()` and `models.generateImages()` require authorization before
running (`ask` prompts and remembers an `AllowSession` decision, `read-only`
rejects, `allow` executes).

- **Memory:** 256 MiB heap, 512 KiB stack.
- **Output:** up to 100,000 text/image/console items or 16 Mi characters. The
  outer tool result is capped by `max_output_tokens` (default `10000`), saving
  overflow text to a temporary file.
- **Worker pools:** CodeMode and Workflow each have a process-wide pool
  (default `2`, range `1–16`), configured via `codemode.workers` /
  `VANORA_CODEMODE_WORKERS` and `workflow.workers` / `VANORA_WORKFLOW_WORKERS`
  (`settings.json` overrides env vars). All sessions of a Core share the pools,
  so only the user settings can change them. Core applies the limits when it
  starts and when one of the apps saves the user settings. Restart Core after
  removing a limit. Admission waits up to 60 seconds; on timeout, the call
  fails without starting and reports `failureStage: "worker_admission"`.
- **Timeouts:** no default deadline. A first-line directive
  `// @options: {"max_output_tokens": 10000, "timeout_ms": 60000}` sets a
  deadline up to `2,147,483,647` ms. Continuous synchronous JS without yielding
  to a host call is capped at 30 seconds, and awaiting a promise with no
  pending host call fails immediately.
- **Cancellation:** interrupts QuickJS and drops the awaited nested tool
  future, using each nested tool's own cancellation behavior.
