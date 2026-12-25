# MCP servers

## Configure servers in the TUI

In a local session, run `/mcp` (`/mcp user` or `/mcp project` to jump directly
to a scope). Press `Tab` to switch scopes, `a` to add, `Enter` to edit, `Space`
to toggle, and `Delete` to remove.

Inside the form:

- `Tab` moves between fields; `←`/`→` picks the transport (`http` takes a URL;
  `stdio` takes a command and optional JSON args array).
- **More (JSON)** configures fields such as `headers`, `env`, `exposure`, and
  `toolExposure`. Project scope also supports overriding `enabled`, `exposure`,
  and `toolExposure` on an inherited server (**Inherited** reflects the user
  entry's state).
- `Ctrl+S` validates and saves; `Esc` cancels.
- `Ctrl+X` copies and `Ctrl+V` pastes in the focused field (terminal paste
  shortcuts such as `Ctrl+Shift+V` / `Shift+Insert` also work).
- `Alt+C` (or clicking **focus message**) then `Ctrl+X` copies a full
  validation error; `Esc` returns to the form.

Start a new local session (`/new`) to apply saved changes. Project entries
require workspace trust (`/workspace-trust status`) and pass project MCP
permission rules.

## Configuration files

User-level servers live in `~/.vanora/mcp.json` (absent disables MCP). Projects
may add or override entries in `<working-directory>/.vanora/mcp.json`, gated by
effective session permissions:

- `workspace-write`: prompts under `on-request` unless covered by a rule;
  refused under `never`.
- `read-only` (including plan mode): refuses overlays that start or enable a
  server.
- `danger-full-access`: applies overlays subject to explicit permission rules.

If an overlay is denied, the session continues with user-level servers until a
new session starts.

Core's tool list (`GET /v2/tools`, read by Desktop) applies the same rules with
Core's default permissions. It neither starts nor contacts a project server that
needs approval, and names it in `mcpServersNeedingApproval`.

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

If `type` is omitted, `command` selects stdio and `url` selects Streamable HTTP.
The HTTP transport accepts both `"http"` and `"streamable-http"` as its type.
Server names can contain ASCII letters, digits, underscores and hyphens.
Use distinct names after replacing hyphens with underscores.
`timeout` sets per-request timeout in seconds (default `60`). Invalid server
configs, failed initializations, or malformed tool schemas are skipped with a
warning so other servers continue loading. Transient startup failures (network,
408, 429, 5xx) are retried twice at startup; later server failures are not
retried automatically. MCP servers are not inherited by subagents, and remote
TUI tabs use the Core host's configuration.

### Editor validation

Use the [Vanora MCP schema](mcp.schema.json) for completion and validation in
editors that support JSON Schema draft 7. For a user file, save a copy of the
schema beside `~/.vanora/mcp.json` and add `"$schema": "./mcp.schema.json"` at
the top level of `mcp.json`. The schema flags unknown keys, conflicting
transports and unsupported protocol versions as you edit. For example, a
server can have either `command` or `url`.

For a project file, use the `#/definitions/project` fragment. For example,
this `.vanora/mcp.json` in a Vanora checkout disables an inherited server
and adds a stateless HTTP server.

```json
{
  "$schema": "../docs/mcp.schema.json#/definitions/project",
  "mcpServers": {
    "filesystem": { "enabled": false },
    "docs": {
      "url": "https://mcp.example.com/docs",
      "protocol": "2026-07-28"
    }
  }
}
```

Adjust the relative path if the schema lives elsewhere. A project override
can set only `enabled`, `exposure` and `toolExposure`. Keep `auth.provider` in
the user file. Vanora ignores `$schema` and still checks environment expansion,
credentials, name conflicts and workspace permissions when it loads servers.

### Protocol versions

Both transports accept `"protocol": "auto"` (the default) or
`"protocol": "2026-07-28"` on a server entry. Automatic negotiation starts
with `initialize` for compatibility with stateful servers. If the server
rejects that method or selects the stateless revision, Vanora sends
`server/discover`. A stdio server that exits or rejects discovery after that
initial rejection gets one fresh start. A timeout or authentication failure
during initialization does not trigger a protocol change.

Set `"protocol": "2026-07-28"` to go straight to discovery. Each request then
carries the protocol version, client identity and capabilities. A tool call
or resource read may ask for more input, including the empty root list.
Vanora allows at most 16 rounds and rejects unsupported input methods.

Stateless HTTP requests carry `Mcp-Method`, `Mcp-Name` where applicable, and
`Mcp-Param-*` headers for arguments annotated with `x-mcp-header`. A tool with
invalid annotations is excluded. A header mismatch error (`-32020`) causes
one refresh of the tool schemas and a retry with the new headers. Stateless
servers use no session ID, GET stream or DELETE request.

### Transports and authentication

**Stdio** launches commands directly without a shell. Relative `cwd` resolves
against the session working directory, and `env` expands `${NAME}` from the
Vanora environment. Child stdout carries JSON-RPC; stderr is discarded. A
timed-out or cancelled stdio call resets its connection, and a later call
reconnects if needed. Closing a stdio connection or losing its launcher ends
the server's process group on Unix and its job on Windows. Helpers that leave
the Unix process group are outside that cleanup boundary.

**Streamable HTTP** accepts `http` or `https` URLs, rejects redirects (so
credentials stay on the configured origin), and expands `${NAME}` in `headers`
(omitted from diagnostics). Responses may be `application/json` or
`text/event-stream`, capped at 16 MiB per body or SSE event. For stateful servers,
Vanora runs `initialize`, adopts the server's protocol version and optional
`Mcp-Session-Id`, sends `notifications/initialized`, follows `tools/list`
cursors, and registers tools as `mcp__<server>__<tool>`.

- **Session recovery:** a `404` on a `POST` carrying `Mcp-Session-Id` clears
  the session, re-initializes, and retries that `POST` once. Session IDs must
  be non-empty visible ASCII.
- **Auth:** configure static `headers` (with optional `${NAME}` expansion) or
  `auth.provider` to reuse API keys or OAuth tokens from Vanora's provider
  credential store (`auth.provider` requires `https`, or `http` on loopback).
  Interactive `oauth` blocks are unsupported and rejected.
- **401 / 403:** marks the server `needs-auth`, preserving `WWW-Authenticate`
  and a response excerpt. With `auth.provider`, Vanora refreshes and rotates
  expired OAuth tokens once and retries the request; static-header servers are
  not retried.
- **Cancellation:** dropping an HTTP request frees it without affecting later
  requests to the same server.

### Server-initiated messages and reconnects

After initialization, Vanora opens a `GET` `text/event-stream` for stateful HTTP servers
and reconnects on drop with `Last-Event-ID` and exponential backoff (preserving
the `POST` session). If the server answers that with `404`, for example after a
restart, Vanora initializes a new session, opens its stream and refreshes the
tools at the next prompt. `405` disables the stream without retry; `401`/`403` uses
the same `auth.provider` refresh path. A best-effort `DELETE` is sent on close.

For stateless servers that advertise `tools.listChanged`, Vanora requests
`subscriptions/listen` on the stdio connection or a separate HTTP POST event
stream. The client tracks tool changes after acknowledgment and refreshes
the available tools at the next prompt. If the subscription ends unexpectedly,
Vanora tries to reopen it and refreshes the list to catch missed changes.

Server-initiated requests on both transports:

- `ping` → `{}`
- `roots/list` → `{"roots":[]}`
- Other methods → JSON-RPC `-32601` (method not found)

Server notifications:

- `notifications/message`: logged and shown in MCP diagnostics.
- `notifications/tools/list_changed`: refreshes `tools/list` and tool routes.
- `notifications/resources/list_changed` and
  `notifications/prompts/list_changed`: recorded (resources are fetched on
  demand; MCP prompts are not exposed).

### Permissions

MCP tool calls run outside the shell sandbox and follow tool permission rules
and plan mode: `deny` and `ask` rules evaluate before plan mode, and `allow`
rules cannot override a plan-mode refusal.

## Tool exposure

Sessions default to `"toolExposure": "compact"`. Core tools such as `read`,
`bash`, `write_stdin`, `ps`, `edit`, `write`, `grep`, and `find` are available
directly; `goal` is promoted directly while a session goal is active and stays
deferred otherwise. Other capabilities are discovered on demand. `tool_search`
groups built-in deferred hints into five categories (`Planning & questions`,
`Code intelligence & scripted batching`, `Parallel & staged delegation`,
`Team & cross-session`, and `External, memory & UI`) and lists connected MCP
sources. LSP tools require a trusted local workspace with LSP enabled.

Search by exact name, by keywords, or by a list such as
`select:agent,send_message,task_get`. Keyword search ranks names, descriptions,
parameter schemas, capability summaries and aliases. When the results would
use too much context, search for an omitted tool by its exact name.

On the standard function-calling path, `tool_search` returns complete schemas
in the conversation without changing the initial tool list. From the next
model request, `tool_call` accepts a discovered name and its arguments. For
example, after finding `mcp__github__search_code`, the agent can pass
`{"name":"mcp__github__search_code","arguments":{"query":"ToolCatalog"}}`.
Providers with native Responses tool discovery can declare matches at the
search result instead and call them directly.

A search grants no permissions. The target still follows its usual approval
rules and the current session's tool restrictions. A resumed or forked session
can reuse schemas retained in its context. Search again if compaction removed
a schema or the tool's parameters or MCP source changed. Set
`"toolExposure": "full"` in user or project settings to expose built-in tools
immediately. Explicit allowlists and `codemode.mode: "only"` still apply.

Tool arguments are checked locally against the declared input schema before
execution, including composed schemas and local references. MCP input schemas
must be self-contained. Schema validation does not fetch files or remote URLs.

For MCP servers, `exposure` sets the server default (default `codemode`), and
`toolExposure` overrides individual tools by exact name first, then first
matching `*` wildcard in declaration order:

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

| Mode | Behavior |
| --- | --- |
| `codemode` (default) | Callable inside CodeMode (`searchTools()`, `describeTool()`, `tools.<name>()`); schemas omitted from direct model requests. Also discoverable via `tool_search` when any connected MCP tool uses `deferred`. |
| `deferred` | Discovered via `tool_search` and callable while its schema is in context. |
| `direct` | Declared in every model request. |
| `hidden` | Excluded from model requests, discovery, CodeMode, and call routing. |

Model providers can reject a whole request over an unsupported parameter
name. If any input property name, including a nested one, falls outside
`[A-Za-z0-9_.-]{1,64}`, Vanora keeps that tool available only in CodeMode.
For example, a script can still pass `{ "$vectorSearch": "needle" }` using
the original key. Hidden tools stay hidden.

Start a new session after editing exposure settings.

### Calling a server while it connects

The first prompt waits up to ten seconds for servers with direct tools.
When a server with deferred tools is still connecting, `tool_search` can
wait up to one minute for a fully qualified name such as
`mcp__github__search_code`. A `select:` list waits for the named servers
concurrently. Keyword searches use the tools already available.

CodeMode lists connecting namespaces that may expose `codemode` or `deferred`
tools. A named lookup such as `await api("github")` or a call such as
`await tools.github__list_issues({})` waits up to one minute for that server,
subject to the script deadline and cancellation. Concurrent lookups of the
same namespace share the wait. The script can use the newly available tools
immediately, with the same visibility and permission checks as later calls.

Searches across namespaces return available tools without waiting. In a
cross-namespace search, `api({query: "issue"})` also lists servers still
connecting. The array from `searchTools("issue")` exposes those names through
its optional `pendingNamespaces` property.

## Resources

When an enabled, non-hidden MCP server advertises resources, Vanora registers
three read-only tools:

- `list_mcp_resources`: returns resource metadata JSON (`server` returns one
  page + optional `nextCursor`; omitted paginates across all visible servers).
- `list_mcp_resource_templates`: lists URI templates with the same pagination.
- `read_mcp_resource`: reads by exact server name and URI (text as text, images
  as attachments, other binary saved to a temp file whose path is returned).

These tools adopt the widest server-level exposure among visible resource
servers (`direct` > `codemode` > `deferred`). CodeMode scripts receive raw
structured results. Resource icons and MCP App resources (`ui://`,
`text/html;profile=mcp-app`) are omitted. Resource reads/lists retry once on
HTTP `408`, `429`, or `5xx`. These statuses do not trigger retries of tool calls.

## Expose Vanora as an MCP server

Run `vanora --mode mcp` to expose Vanora over stdio MCP for external MCP hosts.
It supports the stateless revision `2026-07-28`, and `2025-11-25`, `2025-06-18`,
`2025-03-26` and `2024-11-05` for clients that open with `initialize`:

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

Flags such as `--provider`, `--model`, `--thinking`, `--sandbox-mode`,
`--approval-policy`, `--permissions`, `--no-session`, and
`--trust-project` apply to spawned sessions. Provider credentials resolve when
a session opens rather than during `initialize` or `server/discover`, so hosts
can connect and call `tools/list` before sign-in.

### Exposed tools

- **`vanora`**: start a session and run one turn.
  - `prompt` (required string): task instructions.
  - `cwd` (optional string): working directory inside `--tool-dir`.
  - `sandbox` (optional `"read-only" | "workspace-write" | "danger-full-access"`): may narrow, never widen, the startup ceiling.
  - `mode` (optional `"code" | "plan"`): default `"code"`.
  - `model` (optional string): `provider/model` or model ID override.
  - `developerInstructions` (optional string): appended to the system prompt.
- **`vanora_reply`**: continue an existing session.
  - `sessionId` (required string): ID returned by a prior call.
  - `prompt` (required string): follow-up instruction.

Both tools return `structuredContent` (`{ sessionId, content, stopReason, cwd }`)
and append `[vanora sessionId: <id>]` to the text output.

### Permissions, progress, and session lifecycle

- **Startup ceiling:** `--sandbox-mode`, `--permissions`, and
  `--tool-dir` set the upper bound; requests exceeding them return
  `isError: true`.
- **Unattended approvals:** without `--approval-policy` or
  `--permissions`, `--mode mcp` defaults to `approval-policy=never` so
  calls needing interactive approval fail immediately.
- **Progress and cancellation:** `_meta.progressToken` enables
  `notifications/progress` updates and heartbeats. Tool summaries stream via
  `notifications/message` (filtered by `logging/setLevel`). A `2026-07-28`
  request gets them only if its `_meta` sets `io.modelcontextprotocol/logLevel`.
  `ping`, which that revision dropped, stays responsive during active runs, and
  `notifications/cancelled` aborts the matching turn.
- **Session pool and persistence:** up to 4 distinct sessions can run
  concurrently in memory (concurrent calls to the same `sessionId` are
  rejected). Unless `--no-session` is set, sessions persist to `SessionStore`
  with an exclusive writer lock and rehydrate on `vanora_reply` after restart.
  A rehydrated session keeps the `sandbox` and `developerInstructions` it was
  started with, within the startup ceiling of the running server.
- **Recursion guard:** self-referential `vanora --mode mcp` entries in
  `mcp.json` are stripped, and child stdio MCP servers receive
  `VANORA_MCP_SERVER_DEPTH=1`.
