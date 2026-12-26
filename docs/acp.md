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

- **[Workspace paths](https://agentclientprotocol.com/protocol/v1/session-setup):**
  The editor provides the primary working directory for relative paths and
  shell commands. Additional folders are accessible by absolute path through
  file tools. Shell commands follow the primary
  workspace's [sandbox and approval settings](sandbox.md).
- **[Additional sandbox permissions](sandbox.md#additional-sandbox-permissions):**
  Editors that can show the full request must set
  `com.vanora/additionalSandboxPermissions` to `true` in
  [`clientCapabilities._meta`](https://agentclientprotocol.com/protocol/v1/extensibility)
  during initialization. Otherwise Vanora hides extra access from the model
  and denies requests for it. Ordinary approvals still work.
  When `bash` requests extra access, `session/request_permission` includes the
  command, reason, host, workspace, and requested directories or network targets
  in `toolCall.rawInput` and `toolCall.content`. The option IDs are `scoped-once`
  and `deny`. For `request_permissions` the editor receives one request per
  resource with option IDs `allow_turn`, `allow_resources_session` and `deny`.
- **[Files and diffs](https://agentclientprotocol.com/protocol/v1/file-system):**
  Replies, tool output, and file locations stream live.
  When the client supports editor-buffer reads, Vanora reads unsaved text and
  prompts you to save or resolve conflicts if buffer and disk diverge before
  editing. Applied edits can display diffs in Zed.
- **[Trust and MCP](json-mode.md#workspace-trust):**
  Workspaces follow saved trust decisions. Run
  `vanora workspace-trust trust /absolute/path/to/project` to load project
  instructions, plugins, or MCP configuration. Editors may forward stdio and
  Streamable HTTP MCP servers for trusted sessions, subject to Vanora's [MCP
  approval policy](mcp.md#permissions).
- **[History](json-mode.md#saved-sessions):**
  Saved threads use Vanora session IDs and can be listed and reopened for
  the workspace. Closing a thread detaches it. Deleting a thread removes its
  stored history. Each saved session allows one active ACP writer.
- **Background work:**
  Vanora continues by itself when a background command or subagent finishes, or
  when you answer a question after its turn. The thread shows that work and its
  approval requests as they happen. A prompt you send meanwhile runs next, and
  the thread can be reloaded once the work ends.
- **[Cancellation](https://agentclientprotocol.com/protocol/v1/prompt-turn):**
  Stopping a turn from the Agent Panel cancels active work, including work that
  Vanora continued by itself, and withdraws pending approval requests.

## Troubleshooting

- **Missing from the Agent Panel:** Verify the `agent_servers` entry and that
  `command` points to an executable binary.
- **Sign-in required:** Use the editor login action or run `/login` inside
  `vanora` on the same machine and under the same OS user as the agent process.
- **Missing project tool or MCP server:** Check `vanora workspace-trust status
  /absolute/path/to/project` and any pending approval prompt in Zed.
- **Connection or protocol error:** Run `dev: open acp logs` in Zed. Vanora
  writes diagnostics to stderr and protocol frames to stdout.
