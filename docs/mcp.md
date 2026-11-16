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
an authentication failure; OAuth client flows are not implemented, so provide
static headers such as a bearer token when that is how the server authenticates.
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

The server-level `exposure` field controls how MCP tool schemas reach the model:

- `codemode` (default): tools are callable inside CodeMode scripts through
  `searchTools()`, `describeTool()`, and `tools.<name>()`; their schemas are
  omitted from ordinary model requests.
- `deferred`: tools stay out of requests until the model calls `tool_search`.
  Matching schemas are added for the next model call and remain available on
  that session branch.
- `direct`: tools are declared to the model on every request.
- `hidden`: tools are not made available to the model or CodeMode.

CodeMode and tool search use the same BM25 search over tool names,
descriptions, and JSON Schema property names/descriptions. Tool search is
automatically offered when at least one connected server uses `deferred`.
Loaded tool names are persisted in the `tool_search` result details so resume,
fork, and compaction retain the loadout on the active branch. A tool loaded
during a response cannot be called in that same tool-call batch; it is
available starting with the next model request. Exposure currently applies to
the whole server; per-tool overrides and exposure changes without editing
`mcp.json` are not implemented.

Current boundaries:

- Only user-level configuration is loaded; project MCP files and trust
  management are not implemented.
- OAuth discovery, login, token refresh, and protected-resource recovery are
  not implemented. An `oauth` config entry is explicitly rejected instead of
  being ignored.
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
