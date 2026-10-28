# Quickstart

Vanora runs in your terminal and works with files on your machine. To use it, you need access to a model through a supported provider. This can be a subscription, an API key, or a local model.

For native Windows setup, read [Windows Setup](windows.md). For Android, read [Termux Setup](termux.md).

## 1. Install Vanora

Vanora requires Node.js 22.19 or newer. Install a published npm release with:

```bash
npm install -g --ignore-scripts vanora
```

Vanora does not require dependency lifecycle scripts. The npm package includes the CLI, SDK, and supporting modules.

For Nix, install this source checkout:

```bash
nix profile add .
```

Older Nix versions use `nix profile install` instead. No remote Vanora flake release is configured. To run directly from the checkout without installing, use `./vanora-test.sh` from the repository root after `npm install --ignore-scripts`.

Verify the installation:

```bash
vanora --version
```

## 2. Start Vanora

Change to the folder you want Vanora to work with, then start it:

```bash
cd /path/to/folder
vanora
```

The working folder helps Vanora discover relevant files, instructions, and configuration. Vanora also uses it to group saved sessions.

<p align="center"><img src="images/interactive-mode.png" alt="Vanora running in a terminal with a conversation, input editor, and status footer" width="750"></p>

The interface shows your conversation, an editor for prompts and commands, and a footer with the current folder, model, and session status. See [Use Vanora in the terminal](usage.md) to learn how to add files, run commands, direct ongoing work, and manage results.

## 3. Choose a model

A **model** generates Vanora's responses. A **provider** is the service or account Vanora uses to access that model.

In Vanora, run:

```text
/login
```

Choose a provider, then follow the prompts to use a subscription or store an API key. Run `/model` afterward if you want to select a different available model.

See [Choose a model and provider](models.md) for supported providers, environment-variable authentication, local models, and custom endpoints.

## 4. Give Vanora a task

Vanora shows each file read, search, command, and edit it performs. It does not ask before every tool call.

Enter a task that matches your work, for example:

```text
Summarize @meeting-notes.md and save the action items to action-items.md.
```

```text
Explain how this repository is structured and how to run its checks.
```

```text
Compare @previous.csv with @current.csv and summarize the important changes.
```

Type `@` in the editor to search for a file instead of entering its full path. When Vanora finishes, review its response and any changed files. Use version control or backups for important work. For untrusted or unattended work, use a container or another sandbox. See [Security](security.md).

## Continue later

Vanora saves sessions automatically. Exit Vanora, then resume the most recent session for the same working folder with:

```bash
vanora --continue
```

Use `/resume` to choose another saved session. See [Continue or branch a session](sessions.md) for session naming, branching, compaction, export, and sharing.

## Next steps

- [Use Vanora interactively](usage.md) to learn input, commands, shortcuts, and queued messages.
- [Add instructions](configuration.md#context-files) that Vanora should follow whenever it works in a folder.
- [Choose a model and provider](models.md).

### Choose how to customize Vanora

Start with the least powerful mechanism that meets your need:

| Need | Start with |
|---|---|
| Give Vanora persistent instructions for a folder | [`AGENTS.md`](configuration.md#context-files) |
| Reuse a prompt from the `/` menu | [Prompt template](prompt-templates.md) |
| Add task-specific instructions and supporting files | [Skill](skills.md) |
| Add executable tools, commands, or event handlers | [Extension](extensions.md) |
| Build a custom terminal component | [Terminal UI](tui.md) |
| Connect an unsupported model service | [Custom provider](custom-provider.md) |
| Install or distribute several resources | [Vanora package](packages.md) |

## Uninstall Vanora

If you installed Vanora with npm, run:

```bash
npm uninstall -g vanora
```

If you installed Vanora with Nix, run:

```bash
nix profile remove vanora
```

Neither method removes configuration, credentials, sessions, or installed Vanora packages from `~/.vanora/agent/`. Vanora does not read or migrate old Pi data from `~/.pi/agent/` or project `.pi/` directories.
