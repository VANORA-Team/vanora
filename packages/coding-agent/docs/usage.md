# Use Vanora in the terminal

Run `vanora` from the folder you want to work in. Vanora uses that folder to discover files, instructions, and configuration, and to group saved sessions. If you have not installed Vanora or chosen a model yet, follow the [Quickstart](quickstart.md).

Vanora may ask whether you trust the working folder before loading its project resources. See [Project trust](security.md#understand-project-trust).

<p align="center"><img src="images/interactive-mode.png" alt="Vanora interactive mode showing a conversation, editor, and status information" width="750"></p>

The transcript shows your prompts, Vanora's responses, tool calls, results, and errors. You write prompts and commands in the editor. The footer shows the current folder, session, model, context usage, and accumulated usage and cost.

## Enter a prompt

Type a request and press `Enter` to send it. Use `Shift+Enter` to add a line, or press `Ctrl+G` to work on a longer prompt in your configured external editor.

To include files or images:

- Type `@` to search for a file and add it to your prompt.
- Press `Tab` to complete a path.
- Paste an image or drag it into a compatible terminal.

## Answer a question

When Vanora needs a decision, preference, or clarification, it can ask with a list of options instead of guessing or asking you to write a reply. Use `Up` and `Down` to move, `Enter` to select, and `Escape` to dismiss the question. When a question allows several choices, press `Space` to toggle each one before pressing `Enter`. Questions with several parts have a tab bar; switch parts with `Tab` or `Left`/`Right`, then submit the completed set. To write your own reply, select the built-in **Custom answer** option and press `Enter`. Type your answer, then press `Enter` to confirm; `Escape` returns to the options without saving the edit. Empty replies are not accepted. For multi-select questions, custom text can be combined with selected options.

## Follow Vanora's work

Vanora shows each tool call and result while it works. Press `Ctrl+O` to expand or collapse tool output. Press `Ctrl+T` to show or hide thinking blocks.

Orchestration round trips are the exception: `todo` rows stay out of the transcript, orchestration tool calls (`orchestrator_*`, `subagents`, `child_observe`, `findings`, `planner_plan`, `worktree`) collapse to compact one-line rows, task reports stay out of the transcript, and peer agent messages collapse to one line. The sidebar shows task and subtask status instead. These rules do not carry over to plain subagents: a plain child's completion report uses a visible message type instead of the hidden orchestration report, so it renders like any other message. With orchestration off, the sidebar lists each plain child as a row with its status and todos, and Enter opens its read-only transcript; select a row and press `x` to cancel the child or `shift+d` to delete it. Other tool calls, your prompts, and assistant output render as usual. See [Orchestration](orchestration.md).

The startup header lists the instructions and resources Vanora loaded. The editor border indicates the current thinking level. The footer updates as the model uses context and reports usage.

Vanora does not ask before every tool call. Review commands and changed files, and use a sandbox for untrusted or unattended work. See [Security](security.md).

## Change direction

You can send more input while Vanora is working:

| What you want | Action |
|---|---|
| Adjust the current task | Type a message and press `Enter` |
| Add work after the current task | Type a message and press `Alt+Enter` |
| Return queued messages to the editor | Press `Alt+Up` |
| Stop the current task | Press `Escape` |

A message sent with `Enter` waits until the current response and its tool calls finish, then guides the next response. A follow-up sent with `Alt+Enter` waits until Vanora finishes the current task. Aborting returns queued messages to the editor.

Windows Terminal reserves some Alt shortcuts. See [Terminal Setup](terminal-setup.md) for the Windows alternatives.

## Change the model or settings

Type `/` to search the available commands. The commands you will use most often are:

- `/model` selects a model. Press `Ctrl+L` to open the same selector.
- `/thinking` selects how much reasoning the current model uses. Press `Shift+Tab` to cycle through supported levels.
- `/login` and `/logout` manage provider access.
- `/settings` changes common preferences.

Prompt templates, skills, and extensions can add more commands to the same menu. See [Choose a Model](models.md), [Configuration](configuration.md), or the complete [Slash Commands reference](slash-commands.md).

## Continue or start over

Vanora saves sessions automatically unless session persistence is disabled.

- `/new` starts a new session.
- `/resume` opens another saved session.
- `/name` gives the current session a recognizable name.
- `/session` shows its file, ID, message count, token usage, and cost.

Use `/tree`, `/fork`, or `/clone` when you want to explore another approach without losing existing work. Use `/compact` to reduce the conversation history sent to the model. See [Sessions and Context](sessions.md) for these workflows.

After leaving Vanora, run `vanora --continue` from the same folder to resume its most recent session.

## Run a terminal command

Prefix a command with `!` to run it and include its output in the conversation:

```text
!git status
```

Use `!!` when you want to run a command without sending its output to the model.

## Copy, export, or share results

Press `Ctrl+X` or run `/copy` to copy the last assistant response. Use `/export` to save the session as HTML or JSONL.

Use `/share` to upload the session and get a viewer link. By default, Radius authentication makes the artifact visible to your Radius organization; otherwise, Vanora creates a private GitHub gist through the GitHub CLI. The [`sessionShareDestination`](settings.md#sessions-and-context) setting can force either destination. Review the session first because it can contain prompts, tool output, file contents, and credentials exposed during the conversation.

## Adjust the terminal

Fullscreen mode, the default, keeps the editor and status area fixed while the transcript scrolls within the terminal window. Regular mode uses the terminal's normal scrollback. Choose a mode through `/settings` or `--tui-mode`.

Terminal support for mouse input, keyboard shortcuts, and inline images varies. See [Terminal Setup](terminal-setup.md) for platform-specific configuration and [Keybindings](keybindings.md) for every configurable shortcut. Run `/hotkeys` to inspect the shortcuts active in your current session.

## Collect diagnostic information

When troubleshooting terminal rendering or conversation state, run `/debug`. Vanora writes the rendered terminal lines and current session messages to `vanora-debug.log` in your [agent directory](configuration.md#agent-directory).

Review this file before sharing it. It can contain prompts, model responses, tool output, file contents, and terminal data.
