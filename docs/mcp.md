# MCP servers

Vanora loads user-level MCP servers from `~/.vanora/mcp.json`. A missing file
disables MCP. Each server can use stdio or Streamable HTTP:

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
    }
  }
}
```

`type` may be omitted: a `command` selects stdio and a `url` selects HTTP.
HTTP URLs must use `http` or `https`. Header values expand `${NAME}` from the
Vanora process environment. Header values are not included in diagnostics.
HTTP redirects are rejected; configure the final endpoint URL so configured
credentials are never forwarded to another origin. `timeout` is a positive
number of seconds per request and defaults to 30.

On first use, Vanora posts `initialize`, adopts the server's supported protocol
version and optional `Mcp-Session-Id`, then posts
`notifications/initialized`. Subsequent POST requests carry the negotiated
`MCP-Protocol-Version` and session ID. Vanora follows `tools/list` cursors and
exposes tools as `mcp__<server>__<tool>`. Calls use `tools/call`.

Streamable HTTP POST responses may use `application/json` or
`text/event-stream`. For SSE, Vanora parses events until it receives the
matching JSON-RPC response. JSON responses are capped at 4 MiB; SSE responses
are capped at 16 MiB and individual events at 4 MiB. Non-success HTTP status
codes and JSON-RPC errors become tool or startup errors. A 401 is reported as
an authentication failure; OAuth client flows and Pi's provider-token
`auth.provider` entries are not implemented, so provide static headers such as
a bearer token when that is how the server authenticates.
In-flight requests have a per-server timeout. Cancelling the Rust future drops
the active HTTP request; timeout, cancellation, and connection failure do not
poison later HTTP requests to the same server. A timed-out or cancelled stdio
request does poison its connection because its byte stream may be incomplete.

Stdio commands are launched directly without a shell. `args` are passed
separately, relative `cwd` values resolve against the session working
directory, and `env` values support `${NAME}` expansion. Stdio stdout is
reserved for MCP JSON-RPC; child stderr is discarded to protect the TUI.
Children are killed when the session ends.

MCP tools use the normal Vanora permission gate. They are treated as
side-effecting because MCP tool annotations are not yet mapped to Vanora
permissions. The default `ask` mode requests approval; `read-only` blocks them.

## Tool exposure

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
routing. Tools with effective `deferred` exposure enable `tool_search`; tools
with effective `direct` exposure are included in each model request. Tools
with effective `codemode` or `deferred` exposure are searchable by the
corresponding discovery path.

Vanora always declares its built-in `codemode` tool. A top-level
`autoEnableCodemode: false` is parsed and reported during MCP startup, but it
cannot disable that tool; use tool exposure to limit which MCP tools scripts
can reach.

CodeMode and tool search use the same BM25 search over tool names,
descriptions, and JSON Schema property names/descriptions. Tool search is
automatically offered when at least one connected tool has effective
`deferred` exposure. Loaded tool names are persisted in the `tool_search`
result details so resume, fork, and compaction retain the loadout on the active
branch. A tool loaded during a response cannot be called in that same
tool-call batch; it is available starting with the next model request.
Exposure changes are made by editing `mcp.json` and restarting the session.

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

- Only user-level configuration is loaded; project MCP files and trust
  management are not implemented.
- OAuth discovery, login, token refresh, and protected-resource recovery are
  not implemented. An `oauth` config entry and Pi's provider-token
  `auth.provider` entry are explicitly rejected instead of being ignored.
- The client does not open the separate GET event stream, answer
  server-initiated JSON-RPC requests, or send DELETE to end an HTTP session.
  It supports JSON and SSE responses to its own POST requests.
- A 404 for a POST that carried `Mcp-Session-Id` clears the old session,
  negotiates a fresh session and protocol version without the old headers,
  sends `notifications/initialized`, then retries the original POST once. A
  404 without a session header is not retried; a failed recovery or retry is
  returned as an error. Session IDs must be non-empty visible ASCII.
- There is no reconnect or server-status command.
- MCP servers are not inherited by subagents. A remote TUI does not load its
  local MCP config; the Vanora server loads config for sessions it hosts.
- A server with invalid configuration, failed initialization, or malformed
  tool definitions is skipped with a structured warning; other servers
  continue. A startup failure is not retried during that session.
