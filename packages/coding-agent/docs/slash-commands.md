# Slash commands

Type `/` in Vanora's terminal editor to search the commands available in the current session. This page lists the built-in commands in the current Vanora release.

Extensions, prompt templates, and skills can add commands. The command menu in Vanora is therefore the exact reference for the resources loaded in your session.

## Models and settings

| Command | Description |
|---|---|
| `/settings` | Open settings |
| `/model [provider/model]` | Select a model |
| `/thinking [level]` | Set the thinking level |
| `/roles [role] [model\|thinking] [value\|inherit\|reset]` | Set per-role model and thinking level |
| `/orchestrator [on\|off]` | Enable or disable orchestration for new conversations |
| `/scoped-models` | Configure the models used by interactive cycling |
| `/login [provider]` | Add provider authentication |
| `/logout` | Remove provider authentication |
| `/llama` | Manage models on the configured llama.cpp router |

### Per-role models

`/roles` edits the model and thinking level assigned to newly dispatched child agents. The four roles are `scout`, `planner`, `worker`, and `reviewer`. Values are written to the global settings file and apply only to newly dispatched children. A value in a project `.vanora/settings.json` takes precedence over the global one.

| Command | Effect |
|---|---|
| `/roles` | Show a table of the four roles, their model, and their thinking level |
| `/roles scout` | Choose the model, then choose the thinking level, for the role |
| `/roles scout model openai/gpt-5` | Set the role's model |
| `/roles scout thinking high` | Set the role's thinking level |
| `/roles scout model inherit` | Remove the role's model so it inherits the root session model |
| `/roles scout reset` | Remove the role's model and thinking level |

Use `/roles scout thinking inherit` to remove only the role's thinking level so it inherits the root session thinking level. See [Per-role models](settings.md#per-role-models) for resolution and dispatch behavior.

### Orchestration

`/orchestrator` with no argument toggles `enableOrchestration`; `/orchestrator on` and `/orchestrator off` set it explicitly, and any other argument prints the usage. The command writes the global settings file and reports that the running conversation is unchanged: the value applies to new, resumed, forked, cloned and imported conversations and to the next process start. The `Orchestration` row (`enable-orchestration`) in `/settings` edits the same value, and a project `.vanora/settings.json` cannot override it. `/reload` does not apply the change either. See [Turning orchestration off](orchestration.md#turning-orchestration-off).

## Sessions and context

| Command | Description |
|---|---|
| `/new` | Start a new session |
| `/resume` | Switch to another saved session |
| `/name [name]` | Set the session display name, or show the current name when omitted |
| `/session` | Show current session information and statistics |
| `/tree` | Navigate the session tree |
| `/fork` | Create a new session from an earlier user message |
| `/clone` | Duplicate the current session at its current position |
| `/compact [instructions]` | Compact the current context, optionally with custom instructions |
| `/import <path>` | Import and resume a JSONL session |
| `/goal [set] <objective>` | Pursue a persistent goal; also supports `status`, `pause`, `resume`, `clear`, and `statusbar on|off` |

## Export and share

| Command | Description |
|---|---|
| `/copy` | Copy the last assistant message |
| `/export [path]` | Export the session as HTML or JSONL |
| `/share` | Upload the session and return a viewer link |
| `/bug [description]` | Prepare a private bug report for the Vanora developers |

Review a session before exporting or sharing it. Sessions can contain prompts, tool arguments, command output, file contents, and credentials exposed during the conversation.

## Runtime and project

| Command | Description |
|---|---|
| `/trust` | Save a project trust decision for future Vanora processes |
| `/mcp` | Manage MCP servers: sign in, reconnect, enable or disable, and change exposure |
| `/reload` | Reload keybindings, extensions, skills, templates, themes, and context files |
| `/hotkeys` | Show active keyboard shortcuts |
| `/changelog` | Show changelog entries |
| `/quit` | Quit Vanora |

## Commands added by resources

- Extensions can register commands with their own arguments and completion behavior.
- Each prompt template is available under its template name.
- Skills are available as `/skill:name` when skill commands are enabled.

Use `/reload` after adding or changing a discovered command resource. See [Extensions](extensions.md), [Prompt Templates](prompt-templates.md), and [Skills](skills.md) for their loading and naming rules.
