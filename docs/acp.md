# Use Vanora in Zed and other ACP clients

Vanora implements Agent Client Protocol (ACP v1) over stdio. Configure your
editor to launch `vanora --mode acp` as a subprocess; it reuses your Vanora
model configuration, credentials, and session history.

In Zed, open **Agent Settings** → **External Agents** → **Add Custom Agent**,
and add:

```json
{
  "agent_servers": {
    "Vanora": {
      "type": "custom",
      "command": "vanora",
      "args": ["--mode", "acp"]
    }
  }
}
```

Select **Vanora** in the Agent Panel. If `vanora` is not on `PATH`, set
`command` to the full executable path on the machine running the agent. See
[Zed's External Agents documentation](https://zed.dev/docs/ai/external-agents#custom-agents).

## Sign in and choose a model

Vanora reads credentials saved by `/login` and standard provider environment
variables. In Zed, **Sign in to Vanora** opens a terminal for interactive login
and reconnects afterward. Clients without terminal sign-in use credentials
previously saved via `/login`.

Select the model, thinking level, or Code/Plan mode from the editor's session
options. You can also pass `--provider`, `--model`, `--sandbox-mode`, and
`--approval-policy` in `args`. Code and Plan modes follow the CLI permission
settings.

## Sessions, files, and tools

- **Workspace paths:** The editor provides the primary working directory for
  relative paths and shell commands. Additional folders are accessible by
  absolute path through file tools. Shell commands follow the primary
  workspace's [sandbox and approval settings](sandbox.md).
- **Files and diffs:** Replies, tool output, and file locations stream live.
  When the client supports editor-buffer reads, Vanora reads unsaved text and
  prompts you to save or resolve conflicts if buffer and disk diverge before
  editing. Applied edits can display diffs in Zed.
- **Trust and MCP:** Workspaces follow saved trust decisions. Run
  `vanora workspace-trust trust /absolute/path/to/project` to load project
  instructions, plugins, or MCP configuration. Editors may forward stdio and
  Streamable HTTP MCP servers for trusted sessions, subject to Vanora's MCP
  approval policy.
- **History:** Saved threads use Vanora session IDs and can be listed and
  reopened for the workspace. Closing a thread detaches it; deleting a thread
  removes its stored history. Each saved session allows one active ACP writer.
- **Cancellation:** Stopping a turn from the Agent Panel cancels active work
  and withdraws pending approval requests.

## Troubleshooting

- **Missing from the Agent Panel:** Verify the `agent_servers` entry and that
  `command` points to an executable binary.
- **Sign-in required:** Use the editor login action or run `/login` inside
  `vanora` on the same machine and under the same OS user as the agent process.
- **Missing project tool or MCP server:** Check `vanora workspace-trust status
  /absolute/path/to/project` and any pending approval prompt in Zed.
- **Connection or protocol error:** Run `dev: open acp logs` in Zed. Vanora
  writes diagnostics to stderr and protocol frames to stdout.
