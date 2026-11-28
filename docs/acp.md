# Use Vanora in Zed and other ACP clients

Vanora speaks stable Agent Client Protocol (ACP v1) over stdio. Configure your
editor to launch `vanora --mode acp` as a subprocess. The subprocess uses your
Vanora model configuration, credentials, and session history.

In Zed, open **Agent Settings**, select **External Agents**, and choose
**Add Custom Agent**. Add this entry to your Zed settings:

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

Choose **Vanora** in the Agent Panel. If Zed cannot find it, set `command` to
the full path of the Vanora executable. Use the path on the machine that
launches the agent. See [Zed's External Agents documentation](https://zed.dev/docs/ai/external-agents#custom-agents).

## Sign in and choose a model

Vanora uses the provider credentials saved by `/login` and its normal provider
environment variables. When Zed offers **Sign in to Vanora**, it opens a
terminal for Vanora's interactive provider login and reconnects when sign-in
finishes. A client without terminal sign-in can use credentials already saved
by Vanora's `/login`.

Choose the model, thinking level, or Code/Plan mode in the editor's session
options. Launch arguments such as `--provider`, `--model`, `--sandbox-mode`,
and `--approval-policy` are available in the Agent configuration's `args`.
Code and Plan use the same permission settings as the Vanora CLI.

## Sessions, files, and tools

- The editor supplies the session's primary working directory. Relative paths
  and the shell use that directory. Additional project folders are available
  by absolute path through Vanora's file tools. The shell uses the primary
  workspace's [sandbox and approval settings](sandbox.md).
- Vanora streams replies, tool output, and file locations. For text files,
  clients that support editor-buffer reads can return unsaved text. If the
  editor buffer and disk differ, Vanora asks you to save or resolve the
  conflict before it edits the file. Applied text edits can show a diff in Zed.
- Workspaces use Vanora's saved trust decisions. Trust a project with
  `vanora workspace-trust trust /absolute/path/to/project` when you want it to
  load project instructions, plugins, or MCP configuration. Editors can
  forward stdio and Streamable HTTP MCP servers for a trusted session. The
  session applies Vanora's MCP approval policy to those servers.
- Saved history uses Vanora's session IDs. Zed can list and reopen saved threads
  for the workspace. Closing a thread releases its live resources. An explicit
  delete removes its stored history. A saved session has one active ACP writer.
- Stop a turn from the Agent Panel to cancel it and withdraw pending approval
  requests. Changes already written to disk remain visible in the project.

## Troubleshooting

- **Vanora is missing from the Agent Panel.** Check that Zed loaded the
  `agent_servers` entry and that it can run the configured binary.
- **Sign-in is required.** Use the login action or run `vanora` in a terminal
  and use `/login`. Run the login on the same machine and under the same user
  as the agent process.
- **A project tool or MCP server is missing.** Check `vanora workspace-trust
  status /absolute/path/to/project` and inspect any approval prompt in Zed.
- **A connection or protocol request failed.** Run `dev: open acp logs` in Zed.
  Vanora writes diagnostics to stderr and protocol frames to stdout.
