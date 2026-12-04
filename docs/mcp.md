# MCP servers

## Configure servers in the TUI

In a local Vanora session, enter `/mcp` to open the server picker. Use
`Tab` to switch between User and Project, or open a scope directly with
`/mcp user` or `/mcp project`. Use `a` to add, `Enter` to edit,
`Space` to enable or disable, and `Delete` to open the removal confirmation.

Use `Tab` to move between fields and the left and right arrow keys to choose
a transport. HTTP takes a URL. Stdio takes a command and an optional JSON
array of argument strings. Use **More (JSON)** for fields such as `headers`,
`env`, `exposure`, and `toolExposure`. The Project scope also offers an
Override option for setting `enabled`, `exposure`, and `toolExposure` on
an inherited server. Press `Ctrl+S` to validate and save or `Esc` to cancel.

Press `Ctrl+X` to copy the focused text field and `Ctrl+V` to paste at its
cursor. The terminal's own paste shortcut also works, including
`Ctrl+Shift+V` or `Shift+Insert` in Konsole. You can paste formatted JSON
into **Args (JSON)** or **More (JSON)**.

To copy an error from the editor, click **focus message** or press
`Alt+C`, then press `Ctrl+X`. Vanora copies the full error even if the
panel only has room to show its first few lines. Press `Esc` to return to
the form.

The picker shows each entry's configured enablement. An override marked
**Inherited** gets its enablement from the underlying server. Open a new local
session with `/new` to load saved changes. Project entries go through
workspace trust and the session's project MCP permission rules. Use
`/workspace-trust status` to check the workspace's saved trust decision.

## Configuration files

Vanora loads user-level MCP servers from `~/.vanora/mcp.json`. A missing file
disables MCP. A project may add or override servers in
`<working-directory>/.vanora/mcp.json`. The session's effective permissions
govern the overlay. Workspace-write sessions require consent under
`on-request` unless a rule authorizes it, and refuse the overlay under
`never`. Read-only sessions, including active plan mode, refuse overlays
that start or enable a server.
Full-access sessions can apply the overlay subject to explicit permission
rules. When the overlay is denied, the session continues with user-level MCP
servers and their original settings. Start a new session to reconsider the
overlay. Each server can use stdio or Streamable HTTP:

```json
{
  "mcpServers": {
    "filesystem": {
      "type": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "."],
      "exposure": "direct"
    },
    "internal": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": {
        "Authorization": "Bearer ${INTERNAL_MCP_TOKEN}"
      },
      "timeout": 45
    },
    "logged-in": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "auth": {"provider": "anthropic"}
    }
  }
}
```

`type` may be omitted: a `command` selects stdio and a `url` selects HTTP.
HTTP URLs must use `http` or `https`. Header values expand `${NAME}` from the
Vanora process environment. Header values are not included in diagnostics.
HTTP redirects are rejected; configure the final endpoint URL so configured
credentials are never forwarded to another origin. `timeout` is a positive
number of seconds per request and defaults to 60.

HTTP servers can authenticate with static headers, including values expanded
from environment variables, or with `auth.provider`. `auth.provider` reads the
same provider credential store as model requests, so an API key or an OAuth
access token from the provider login is used as a bearer token (or as the
provider-specific headers). The provider entry must resolve at least one
credential. `auth.provider` is accepted only for HTTPS URLs, or HTTP URLs on
`localhost`, `127.0.0.1`, or `[::1]`. An `oauth` configuration object is still
rejected; interactive OAuth discovery and login are not implemented.

On first use, Vanora posts `initialize`, adopts the server's supported protocol
version and optional `Mcp-Session-Id`, then posts
`notifications/initialized`. The client advertises `roots` support. Subsequent
POST requests carry the negotiated `MCP-Protocol-Version` and session ID.
Vanora follows `tools/list` cursors and exposes tools as
`mcp__<server>__<tool>`. Calls use `tools/call`.

Streamable HTTP POST responses may use `application/json` or
`text/event-stream`. For SSE, Vanora parses events until it receives the
matching JSON-RPC response. HTTP response bodies are capped at 16 MiB and
individual SSE events at 16 MiB. Non-success HTTP status codes and JSON-RPC
errors become tool or startup errors.

A 401 or 403 sets the server's `needs-auth` state. The error keeps the server's
`WWW-Authenticate` challenge and an excerpt of the response, and its message
names the supported credential sources: static `headers` (for example
`headers.Authorization`), a provider credential through `auth.provider`, or a
header value expanded from an environment variable such as
`${INTERNAL_MCP_TOKEN}`. With `auth.provider`, Vanora re-resolves the provider
credential once and retries the POST; re-resolution refreshes an expired OAuth
access token in the provider store and writes the rotated credential back.
Static-header servers are not retried because Vanora has no refresh hook for
them. Interactive OAuth login is not implemented.

In-flight requests have a per-server timeout. Cancelling the Rust future drops
the active HTTP request; timeout, cancellation, and connection failure do not
poison later HTTP requests to the same server. A timed-out or cancelled stdio
request does poison its connection because its byte stream may be incomplete.

## Server-initiated messages and reconnects

After initialization, HTTP servers may expose a separate GET
`text/event-stream` connection. Vanora opens it and keeps it for server
notifications and server-initiated requests. The stream records SSE event IDs
and `retry` hints. If it drops, Vanora reconnects with `Last-Event-ID` and
exponential backoff, without invalidating the POST session or its
`Mcp-Session-Id`. A GET that returns 405 means the server does not support the
stream and is not retried. A GET that returns 401 or 403 uses the same
provider-token refresh and retry path as POST requests. DELETE is sent
best-effort when the client closes an HTTP session.

Both transports answer these server-initiated JSON-RPC requests:

- `ping` returns `{}`.
- `roots/list` returns `{"roots":[]}`. Vanora does not expose configured
  filesystem roots.
- Any other method returns JSON-RPC error `-32601` (method not found), so a
  server never waits forever for an unsupported request.

Server notifications are dispatched without being mistaken for responses:

- `notifications/message` is recorded in the server log and surfaced in MCP
  diagnostics.
- `notifications/tools/list_changed` refreshes `tools/list` and rebuilds the
  exposed tool routes.
- `notifications/resources/list_changed` and
  `notifications/prompts/list_changed` are recorded. Resource listings are
  fetched on demand when the resource tools run; MCP prompts are not exposed.

Stdio commands are launched directly without a shell. `args` are passed
separately, relative `cwd` values resolve against the session working
directory, and `env` values support `${NAME}` expansion. Stdio stdout is
reserved for MCP JSON-RPC; child stderr is discarded to protect the TUI.
Children are killed when the session ends.

MCP tool calls are not sandbox-gated. They do not run inside the shell
sandbox, so there is no confinement for them to leave and they run without an
approval prompt in every sandbox mode. The permission rules and plan mode still
govern them: a `deny` rule or an active plan refuses an MCP call, an `ask` rule
prompts for it, and an `allow` rule grants it. Deny and ask rules run before the
plan-mode check, and an `allow` rule cannot reopen a call that plan mode refuses.
MCP tool annotations are not yet mapped to Vanora permissions.

## Tool exposure

Normal CLI, TUI, and server sessions start with seven direct built-in tools:
`read`, `bash`, `edit`, `write`, `grep`, `find`, and `tool_search`.
Use `tool_search` to find tools by exact name or action. Results include
tools already available as well as deferred matches. Searching by exact name
returns just that tool. A deferred match becomes callable on the next model
request and follows the active conversation branch when resumed or forked.

The search tool description lists available advanced capabilities by name
with short examples of when to use them. It also lists connected MCP sources
that can be searched, so the model can choose a tool before seeing its full
schema. Language-server tools are discoverable when the session has a trusted
local workspace with language servers enabled.

Vanora automatically offers `write_stdin` when a `bash` session has output to
collect, `exit_plan_mode` in plan mode, and `goal` while a goal is active.
Tool discovery changes the model's tool list. Calls still go through the usual
permission checks.

Set `"toolExposure": "full"` in user or project settings to show all available
built-in tools. Set it to `"compact"` to restore the default. Explicit tool
allowlists and CodeMode-only sessions continue to select their own tools.

The server-level `exposure` field sets the default for how MCP tool schemas
reach the model. `toolExposure` can override it for individual tools, keyed by
the tool name returned by that MCP server or a `*` wildcard pattern. An exact
name wins over patterns; among patterns, the first match in the object wins:

```json
{
  "mcpServers": {
    "github": {
      "command": "github-mcp-server",
      "exposure": "codemode",
      "toolExposure": {
        "search_code": "direct",
        "delete_*": "hidden"
      }
    }
  }
}
```

Each `toolExposure` value uses the same modes as `exposure`:

- `codemode` (default): tools are callable inside CodeMode scripts through
  `searchTools()`, `describeTool()`, and `tools.<name>()`; their schemas are
  omitted from ordinary model requests.
- `deferred`: tools stay out of requests until the model calls `tool_search`.
  Matching schemas are added for the next model call and remain available on
  that session branch.
- `direct`: tools are declared to the model on every request.
- `hidden`: tools are not made available to the model or CodeMode.

Each tool uses its exact `toolExposure` entry when present, then the first
matching wildcard pattern, otherwise it inherits the server's `exposure`; if
that field is omitted, the default is `codemode`.
Hidden tools are omitted from model definitions, CodeMode discovery, and call
routing. Tools with effective `direct` exposure are included in each model
request. MCP tool discovery through `tool_search` activates when a connected
tool uses `deferred` exposure. It can then load tools with `deferred` or
`codemode` exposure.

Compact sessions can find `codemode` through `tool_search`. Full exposure and
`codemode.mode: "only"` declare it immediately. Use MCP exposure settings to
control which MCP tools scripts can reach.

CodeMode and tool search use the same BM25 search over tool names,
descriptions, and JSON Schema property names/descriptions. Loaded tool names
are persisted in the `tool_search`
result details so resume, fork, and compaction retain the loadout on the active
branch. A tool loaded during a response cannot be called in that same
tool-call batch; it is available starting with the next model request.
Change exposure in `/mcp` or by editing `mcp.json`, then start a new session.

## Resources

When an enabled, non-hidden MCP server advertises resource support, Vanora
registers these read-only tools:

- `list_mcp_resources` returns resource metadata as JSON. With `server`, it
  returns one page and its optional `nextCursor`; without `server`, it follows
  all pages from every visible resource server.
- `list_mcp_resource_templates` lists URI templates with the same server and
  pagination behavior.
- `read_mcp_resource` reads by the exact MCP server name and URI. Text is
  returned as text, images as image attachments, and other binary contents are
  saved to a temporary file whose path is returned to the model.

The three tools use the widest server-level exposure among visible resource
servers: `direct` takes precedence over `codemode`, which takes precedence over
`deferred`. CodeMode scripts receive the raw structured result for resource
calls. Resource icons and MCP App resources (`ui://` or
`text/html;profile=mcp-app`) are omitted. A resource list/read request retries
once after HTTP 408, 429, or 5xx responses; MCP tool calls are not retried.

Current boundaries:

- Interactive OAuth discovery and login are not implemented. An `oauth`
  configuration entry is explicitly rejected instead of being ignored.
  Provider-token `auth.provider` entries are supported, including refreshing
  expired OAuth credentials through the provider credential store.
- Project MCP overlays are supported behind the permission gate described
  above.
- A 404 for a POST that carried `Mcp-Session-Id` clears the old session,
  negotiates a fresh session and protocol version without the old headers,
  sends `notifications/initialized`, then retries the original POST once. A
  404 without a session header is not retried; a failed recovery or retry is
  returned as an error. Session IDs must be non-empty visible ASCII.
- Connection diagnostics appear at session startup. The HTTP GET stream
  reconnects automatically as described above. A later stdio tool call
  reconnects when it finds the connection unusable.
- MCP servers are not inherited by subagents. A remote TUI does not load its
  local MCP config; the Vanora server loads config for sessions it hosts.
- A server with invalid configuration, failed initialization, or malformed
  tool definitions is skipped with a structured warning; other servers
  continue. Startup connection failures are retried for transient network,
  408, 429, and 5xx errors; a failure after startup is not retried during that
  session.

## Expose Vanora as an MCP server

Launch `vanora --mode mcp` to expose Vanora itself over stdio Model Context
Protocol (`2025-11-25`, with backward negotiation down to `2024-11-05`) so
external orchestrators and MCP hosts such as Claude Code, Codex, or Claude
Desktop can delegate multi-turn coding tasks to Vanora:

```json
{
  "mcpServers": {
    "vanora": {
      "command": "vanora",
      "args": ["--mode", "mcp", "--tool-dir", "/absolute/path/to/project"]
    }
  }
}
```

Runtime options such as `--provider`, `--model`, `--thinking`,
`--sandbox-mode`, `--approval-policy`, `--permission-preset`, `--no-session`,
and `--trust-project` apply to sessions opened by the server. Model credentials
are resolved when a session is opened rather than during `initialize`, so hosts
can complete MCP handshake and `tools/list` discovery before sign-in.

### Exposed tools

`vanora --mode mcp` advertises two session-level tools:

- `vanora` starts a new Vanora session and runs one agent turn.
  - `prompt` (required string): task instructions.
  - `cwd` (optional string): working directory for file and shell tools
    (relative to `--tool-dir` or absolute; must resolve within `--tool-dir`).
  - `sandbox` (optional `"read-only" | "workspace-write" | "danger-full-access"`):
    per-session confinement; may narrow the server's startup sandbox ceiling
    but never widen it.
  - `mode` (optional `"code" | "plan"`): defaults to `"code"`; `"plan"` runs in
    read-only planning mode.
  - `model` (optional string): model override (`provider/model` or model ID).
  - `developerInstructions` (optional string): extra instructions appended to
    the session system prompt.
- `vanora_reply` continues an existing session.
  - `sessionId` (required string): identifier returned by `vanora` or a prior
    `vanora_reply` call.
  - `prompt` (required string): follow-up instruction or feedback.

Both tools return `structuredContent` (`{ sessionId, content, stopReason, cwd }`)
and append `[vanora sessionId: <id>]` to the text block so hosts that strip
`structuredContent` still pass the session ID back to their model.

### Permissions, progress, and session lifecycle

- **Startup ceiling**: `--sandbox-mode` / `--permission-preset` / `--tool-dir`
  set the upper bound for the server process. Requests that ask for a broader
  sandbox or a `cwd` outside `--tool-dir` return `isError: true`.
- **Unattended approvals**: when neither `--approval-policy` nor
  `--permission-preset` is supplied on the command line, `--mode mcp` defaults
  `approval-policy` to `never` so confined workspace calls run unattended and
  calls requiring interactive approval fail immediately with a clear error.
- **Progress and cancellation**: calls carrying `_meta.progressToken` receive
  `notifications/progress` updates on tool boundaries and periodic heartbeats.
  Tool start/end summaries are emitted via `notifications/message` (filtered by
  `logging/setLevel`). `ping` completes immediately during active runs, and
  `notifications/cancelled` aborts the matching turn without sending a stale
  response.
- **Hot pool and disk rehydration**: active sessions stay warm in memory across
  `vanora_reply` turns (up to 4 concurrent turns across distinct sessions;
  concurrent calls to the same `sessionId` are rejected). Unless `--no-session`
  is set, sessions are persisted to `SessionStore` with an exclusive writer
  lock and automatically rehydrated on `vanora_reply` after a subprocess
  restart.
- **Recursion guard**: self-referential `vanora --mode mcp` entries in
  `mcp.json` are stripped and child stdio MCP servers receive
  `VANORA_MCP_SERVER_DEPTH=1` so nested sessions do not recursively spawn MCP
  server trees.
