# MCP stdio servers

Vanora can start configured MCP servers over stdio and expose their tools in
the model's normal tool list. Configure user-level servers in
`~/.vanora/mcp.json`:

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "."]
    },
    "internal": {
      "command": "./bin/internal-mcp",
      "args": ["--stdio"],
      "cwd": "/path/to/project",
      "env": {
        "API_TOKEN": "${INTERNAL_MCP_TOKEN}"
      }
    }
  }
}
```

`command` is one executable and is launched directly without a shell. `args`
are passed as separate arguments. Relative `cwd` values resolve against the
session working directory. MCP server stdout is reserved for the JSON-RPC
protocol; server stderr is discarded so it cannot write terminal control
sequences into the TUI.

At the first prompt, Vanora starts each enabled server, sends `initialize`,
sends `notifications/initialized`, and reads `tools/list` (including cursors).
Tools are exposed as `mcp__<server>__<tool>` with non-alphanumeric characters
normalized to underscores. Calls use `tools/call`; text and structured results
are returned through the normal tool result path.

Each MCP call passes through Vanora's permission gate. MCP tools are treated as
side-effecting because server tool annotations are not yet mapped to Vanora
permissions. The default `ask` mode requests approval; `read-only` blocks them.

This integration currently supports user-level stdio configuration only. It
does not support project MCP files, Streamable HTTP, OAuth, resource APIs,
server status or reconnect commands, or MCP access from subagents. A remote
TUI does not read its local MCP config; the Vanora server reads the config for
sessions it hosts. A server with invalid fields, or one that fails to start,
initialize, or list valid tools, is skipped and reported as a structured
warning event; other configured servers continue. The TUI sanitizes warning
text before adding it to the transcript, non-JSON CLI mode writes sanitized
warnings to stderr, and JSON/RPC clients receive the serialized event. MCP
subprocess stderr is discarded. A session does not retry a server after
startup. Child processes are killed when their session is dropped;
process-group cleanup for shell wrappers and graceful shutdown are not
implemented yet.
