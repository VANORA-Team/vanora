//! Built-in slash commands shared by prompt submission and completion.

use super::*;

type SettingSender = mpsc::UnboundedSender<SessionSettingRequest>;
type CommandHandler = fn(&mut CommandContext<'_>, &str, &str) -> bool;
type ArgumentCompleter = fn(&str, &ArgumentItems<'_>) -> Vec<PromptAutocompleteItem>;

#[derive(Clone, Copy)]
enum Handler {
    Immediate(fn() -> Action),
    ImmediateWithArgument(fn(&str) -> Action),
    App(fn(&mut App, &str) -> bool),
    Settings(fn(&mut App, &SettingSender, &str) -> bool),
    OptionalSettings(fn(&mut App, Option<&SettingSender>, &str) -> bool),
    Session(CommandHandler),
    Prompt(fn(&mut Tab) -> Option<&'static str>),
    /// Forward the full slash-prefixed text as a normal prompt once non-empty
    /// arguments are supplied (used by multi-user `/chat` and `/advise`).
    ForwardPrompt,
}

#[derive(Clone, Copy)]
pub(crate) enum ArgumentCompletion {
    Values(&'static [&'static str]),
    Dynamic(ArgumentCompleter),
}

pub(crate) struct ArgumentItems<'a> {
    pub(crate) remote: bool,
    pub(crate) models: &'a [PromptAutocompleteItem],
    pub(crate) hosts: &'a [PromptAutocompleteItem],
    pub(crate) thinking_levels: &'a [PromptAutocompleteItem],
}

#[derive(Clone, Copy)]
enum SuggestDuring {
    Editing,
    Both,
}

pub(crate) struct SlashCommand {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    pub(crate) usage: &'static str,
    argument_completion: Option<ArgumentCompletion>,
    nested_arguments: &'static [(&'static str, &'static [&'static str])],
    aliases: &'static [&'static str],
    handler: Handler,
    suggest_during: SuggestDuring,
    allow_view_only: bool,
    allow_message_only: bool,
    allow_pending: bool,
    requires_host_access: bool,
    local_only: bool,
}

impl SlashCommand {
    const fn new(
        name: &'static str,
        description: &'static str,
        usage: &'static str,
        handler: Handler,
    ) -> Self {
        Self {
            name,
            description,
            usage,
            handler,
            aliases: &[],
            argument_completion: None,
            nested_arguments: &[],
            suggest_during: SuggestDuring::Editing,
            allow_view_only: false,
            allow_message_only: false,
            allow_pending: true,
            requires_host_access: false,
            local_only: false,
        }
    }

    const fn aliases(mut self, aliases: &'static [&'static str]) -> Self {
        self.aliases = aliases;
        self
    }

    const fn arguments(mut self, completion: ArgumentCompletion) -> Self {
        self.argument_completion = Some(completion);
        self
    }

    const fn nested_arguments(
        mut self,
        arguments: &'static [(&'static str, &'static [&'static str])],
    ) -> Self {
        self.nested_arguments = arguments;
        self
    }

    const fn requires_host_access(mut self) -> Self {
        self.requires_host_access = true;
        self
    }

    const fn local_only(mut self) -> Self {
        self.local_only = true;
        self
    }

    pub(crate) fn completion_for(&self, preceding: &str) -> Option<ArgumentCompletion> {
        if preceding.is_empty() {
            self.argument_completion
        } else {
            self.nested_arguments
                .iter()
                .find(|(command, _)| command.eq_ignore_ascii_case(preceding))
                .map(|(_, values)| ArgumentCompletion::Values(values))
        }
    }

    const fn suggest_during(mut self, state: SuggestDuring) -> Self {
        self.suggest_during = state;
        self
    }

    const fn view_only(mut self) -> Self {
        self.allow_view_only = true;
        self.allow_message_only = true;
        self
    }

    const fn message_only(mut self) -> Self {
        self.allow_message_only = true;
        self
    }

    const fn requires_settled_session(mut self) -> Self {
        self.allow_pending = false;
        self
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.name).chain(self.aliases.iter().copied())
    }

    pub(crate) fn is_suggested(&self, access: CommandAccess) -> bool {
        self.access_blocker(access).is_none()
    }

    pub(crate) fn submits_argument_completion(&self) -> bool {
        matches!(self.handler, Handler::ImmediateWithArgument(_))
    }

    fn unavailable_reason(&self, access: CommandAccess) -> Option<&'static str> {
        self.access_blocker(access)
            .or_else(|| {
                (!self.allow_pending && access.pending)
                    .then_some("available after the current session operation finishes")
            })
            .or_else(|| {
                (matches!(self.suggest_during, SuggestDuring::Editing)
                    && access.state == RunState::Running)
                    .then_some("available while the session is idle")
            })
    }

    fn access_blocker(&self, access: CommandAccess) -> Option<&'static str> {
        if self.local_only && access.remote {
            Some("available in local sessions")
        } else if !self.allow_view_only && access.view_only {
            Some("unavailable for view-only guests")
        } else if !self.allow_message_only && access.message_only {
            Some("unavailable for message-only guests")
        } else if self.requires_host_access && access.session_grant {
            Some("restricted to Core host access")
        } else if !matches!(access.state, RunState::Editing | RunState::Running) {
            Some("available once the session editor is ready")
        } else {
            None
        }
    }
}

/// Why a command cannot run in `app` now, worded the way a submission reports it.
#[cfg(test)]
pub(crate) fn command_blocked(name: &str, app: &App) -> Option<String> {
    let command = find_command(name)?;
    command
        .unavailable_reason(CommandAccess::from(app))
        .map(|reason| format!("/{} is {reason}", command.name))
}

pub(crate) fn find_command(name: &str) -> Option<&'static SlashCommand> {
    COMMANDS
        .iter()
        .find(|command| command.names().any(|candidate| candidate == name))
}

#[derive(Clone, Copy)]
pub(crate) struct CommandAccess {
    state: RunState,
    remote: bool,
    view_only: bool,
    message_only: bool,
    session_grant: bool,
    pending: bool,
}

impl CommandAccess {
    pub(crate) fn allows_prompt_resources(self) -> bool {
        self.state == RunState::Editing && !self.view_only && !self.message_only && !self.pending
    }
}

impl From<RunState> for CommandAccess {
    fn from(state: RunState) -> Self {
        Self {
            state,
            remote: false,
            view_only: false,
            message_only: false,
            session_grant: false,
            pending: false,
        }
    }
}

impl From<&App> for CommandAccess {
    fn from(app: &App) -> Self {
        Self {
            state: app.state,
            remote: app.remote_access.is_some(),
            view_only: app.is_view_only(),
            message_only: app.is_message_only(),
            session_grant: app
                .remote_access
                .as_ref()
                .is_some_and(|access| access.session_id().is_some()),
            pending: app.has_pending_session_operation(),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum SubmissionOutcome {
    Prompt,
    PreparedPrompt(&'static str),
    Blocked,
    Handled,
}

/// The slash name is the first non-whitespace word of the entire draft.
/// Keep byte offsets for completion in the original editor contents.
pub(crate) fn slash_input(prompt: &str) -> Option<(&str, usize)> {
    let body = prompt.trim_start().strip_prefix('/')?;
    let end = body.find(char::is_whitespace).unwrap_or(body.len());
    Some((&body[..end], prompt.len() - body.len() + end))
}

pub(crate) struct PromptSubmission {
    pub(crate) text: String,
    command: Option<&'static SlashCommand>,
    argument_start: usize,
}

impl PromptSubmission {
    pub(crate) fn new(text: String) -> Self {
        let (command, argument_start) =
            slash_input(&text).map_or((None, 0), |(name, end)| (find_command(name), end));
        Self {
            text,
            command,
            argument_start,
        }
    }

    /// The command name ends at the first whitespace. Each handler owns its argument grammar.
    fn arguments(&self) -> &str {
        &self.text[self.argument_start..]
    }

    pub(crate) fn immediate_action(&self, access: impl Into<CommandAccess>) -> Option<Action> {
        let command = self.command?;
        if command.unavailable_reason(access.into()).is_some() {
            return None;
        }
        let argument = self.arguments().trim();
        match command.handler {
            Handler::Immediate(action) if argument.is_empty() => Some(action()),
            Handler::ImmediateWithArgument(action) => Some(action(argument)),
            _ => None,
        }
    }

    pub(crate) fn allowed_in_view_only(&self) -> bool {
        self.command.is_some_and(|command| command.allow_view_only)
    }

    pub(crate) fn dispatch(&self, mut context: CommandContext<'_>) -> SubmissionOutcome {
        let Some(command) = self.command else {
            return SubmissionOutcome::Prompt;
        };
        let tab = &mut context.tabs[context.active_tab];
        if let Some(reason) = command.unavailable_reason(CommandAccess::from(&tab.app)) {
            tab.app.status = format!("/{} is {reason}", command.name);
            return SubmissionOutcome::Blocked;
        }
        let handled = match command.handler {
            Handler::Immediate(_) | Handler::ImmediateWithArgument(_) => false,
            Handler::App(handle) => handle(&mut tab.app, &self.text),
            Handler::Settings(handle) => handle(&mut tab.app, &tab.setting_tx, &self.text),
            Handler::OptionalSettings(handle) => {
                handle(&mut tab.app, Some(&tab.setting_tx), &self.text)
            }
            Handler::Session(handle) => handle(&mut context, &self.text, self.arguments()),
            Handler::Prompt(prepare) => {
                if self.arguments().trim().is_empty() {
                    return prepare(tab).map_or(
                        SubmissionOutcome::Blocked,
                        SubmissionOutcome::PreparedPrompt,
                    );
                }
                false
            }
            Handler::ForwardPrompt => {
                if !self.arguments().trim().is_empty() {
                    return SubmissionOutcome::Prompt;
                }
                false
            }
        };
        if handled {
            return SubmissionOutcome::Handled;
        }

        let app = &mut context.tabs[context.active_tab].app;
        app.status = if command.usage.is_empty() {
            format!("Use /{} without arguments", command.name)
        } else {
            format!("Use /{} {}", command.name, command.usage)
        };
        SubmissionOutcome::Blocked
    }
}

fn show_command_help(app: &mut App, prompt: &str) -> bool {
    let Some((_, end)) = slash_input(prompt) else {
        return false;
    };
    let topic = prompt[end..].trim().trim_start_matches('/');
    let access = CommandAccess::from(&*app);
    let mut lines = COMMANDS
        .iter()
        .filter(|command| command.is_suggested(access))
        .filter(|command| topic.is_empty() || command.names().any(|name| name == topic))
        .map(|command| {
            (
                command.name.to_owned(),
                command.usage.to_owned(),
                command.description.to_owned(),
            )
        })
        .chain(
            tui_plugins::available_commands(app)
                .filter(|command| topic.is_empty() || command.name == topic)
                .map(|command| {
                    (
                        command.name.clone(),
                        command
                            .argument_hint
                            .as_deref()
                            .map(sanitize_single_line)
                            .unwrap_or_default(),
                        sanitize_single_line(&command.description),
                    )
                }),
        )
        .collect::<Vec<_>>();
    lines.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    if lines.is_empty() {
        app.status = format!("No available command /{}", sanitize_single_line(topic));
    } else {
        app.finish_assistant_markdown();
        app.transcript.push('\n');
        for (name, usage, description) in lines {
            let usage = if usage.is_empty() {
                usage
            } else {
                format!(" {usage}")
            };
            app.transcript
                .push_str(&format!("/{name}{usage}  {description}\n"));
        }
        app.status = "Slash commands".to_owned();
    }
    clear_submitted_command(app, prompt);
    true
}

pub(crate) struct CommandContext<'a> {
    pub(crate) tabs: &'a mut [Tab],
    pub(crate) active_tab: usize,
    pub(crate) mode: &'a mut SessionMode,
    pub(crate) event_tx: &'a mpsc::UnboundedSender<(usize, UiEvent)>,
    pub(crate) next_tab_id: &'a mut usize,
    pub(crate) next_agent_setting_sync_id: &'a mut u64,
}

impl CommandContext<'_> {
    pub(crate) fn session_export_source(&self) -> Option<SessionExportSource> {
        let tab = &self.tabs[self.active_tab];
        match &*self.mode {
            SessionMode::Local(_) => tab.session_reader.clone().map(SessionExportSource::Local),
            SessionMode::Remote(mode) => Some(SessionExportSource::Remote {
                client: mode.client.clone(),
                id: tab.remote_session_id.as_deref()?.parse().ok()?,
            }),
        }
    }
}

use ArgumentCompletion::{Dynamic, Values};
use Handler::{App as AppHandler, Immediate, OptionalSettings, Session, Settings};
use SlashCommand as Command;
use SuggestDuring::Both;

pub(crate) static COMMANDS: &[SlashCommand] = &[
    Command::new(
        "host",
        "Open a workspace on a named Vanora Host",
        "[name [path]]",
        Handler::ImmediateWithArgument(|name| Action::OpenHost(name.to_owned())),
    )
    .arguments(Dynamic(|prefix, items| {
        rank_prompt_autocomplete_items(prefix, items.hosts.iter().cloned())
    }))
    .suggest_during(Both)
    .view_only(),
    Command::new(
        "host-task",
        "Choose where to delegate on a Vanora Host, monitor tasks, or compare capacity",
        "[list | hosts | new <task> | purpose <host> <description>]",
        Handler::ImmediateWithArgument(|arguments| {
            Action::HostTask(host_tasks::TaskAction::Command(arguments.to_owned()))
        }),
    )
    .requires_host_access()
    .suggest_during(Both),
    Command::new(
        "remote",
        "Host this computer or pair with a LAN host",
        "",
        Immediate(|| Action::OpenRemote),
    )
    .suggest_during(Both)
    .view_only(),
    // While the agent works these show the setting; a change waits for the run to end, since it
    // would change how the running task compacts or retries.
    Command::new(
        "auto-compact",
        "Show or change automatic compaction",
        "on|off",
        Session(agent_setting),
    )
    .arguments(Values(&["on", "off"]))
    .suggest_during(Both)
    .view_only()
    .requires_settled_session(),
    Command::new(
        "auto-retry",
        "Show or change automatic retry",
        "on|off",
        Session(agent_setting),
    )
    .arguments(Values(&["on", "off"]))
    .suggest_during(Both)
    .view_only()
    .requires_settled_session(),
    // A side question is answered beside a running turn, not after it, so it is offered while the
    // agent works and never waits for the session to settle.
    Command::new(
        "btw",
        "Ask a side question without adding it to the conversation, or list earlier ones",
        "[question]",
        Session(|ctx, prompt, arguments| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_btw_command(
                &mut tab.app,
                tab.id,
                &tab.setting_tx,
                ctx.event_tx,
                prompt,
                arguments,
            )
        }),
    )
    .suggest_during(Both)
    .local_only(),
    // Compaction rewrites the context the running turn is using, so it waits for the run.
    Command::new(
        "compact",
        "Manually compact the session context",
        "[instructions]",
        Session(compact),
    )
    .view_only()
    .requires_settled_session(),
    // A clone copies the whole active path, which during a run ends in a turn that has not
    // finished (tool calls without their results), so it waits for the run.
    Command::new(
        "clone",
        "Duplicate the current session in a new tab",
        "",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_clone_command(tab, prompt)
        }),
    ),
    // The last finished reply is read from the saved session, which a run keeps up to date.
    Command::new(
        "copy",
        "Copy the last assistant message",
        "",
        Session(|ctx, prompt, _| {
            copy_tab_last_assistant(&mut ctx.tabs[ctx.active_tab], prompt, ctx.event_tx)
        }),
    )
    .suggest_during(Both)
    .requires_settled_session(),
    Command::new(
        "debug",
        "Write TUI diagnostics to a local log",
        "",
        AppHandler(handle_tui_debug_command),
    )
    .suggest_during(Both),
    Command::new(
        "durable",
        "Inspect server Durable tasks (owner only, read-only)",
        "",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            let remote = match ctx.mode {
                SessionMode::Remote(remote) => Some((remote.client.clone(), remote.access.clone())),
                SessionMode::Local(_) => None,
            };
            handle_tui_durable_command(&mut tab.app, tab.id, remote, ctx.event_tx, prompt)
        }),
    )
    .suggest_during(Both)
    .view_only(),
    Command::new(
        "export",
        "Export the session as standalone HTML or JSONL",
        "[path]",
        Session(|ctx, prompt, _| {
            let source = ctx.session_export_source();
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_export_command(&mut tab.app, tab.id, source, ctx.event_tx, prompt)
        }),
    )
    // The export reads the saved session as it stands.
    .suggest_during(Both)
    .view_only(),
    Command::new(
        "share",
        "Share the current conversation",
        "",
        Session(session_share::share),
    )
    .suggest_during(Both)
    .requires_host_access(),
    Command::new(
        "bug",
        "Send a private bug report to Vanora",
        "[description]",
        Session(bug_report::report_bug),
    )
    .suggest_during(Both)
    .view_only(),
    // Ctrl+F opens the same search; the command names it for whoever looks for it in the list,
    // and takes the text to look for.
    Command::new(
        "find",
        "Search this conversation and step through the matches",
        "[text]",
        Session(|ctx, prompt, text| {
            let app = &mut ctx.tabs[ctx.active_tab].app;
            clear_submitted_command(app, prompt);
            input::open_transcript_search(app, text);
            app.status = "Find in this conversation".to_owned();
            true
        }),
    )
    .suggest_during(Both)
    .view_only(),
    Command::new(
        "chat",
        "Send a human-only side message without invoking the agent",
        "<message>",
        Handler::ForwardPrompt,
    )
    .suggest_during(Both)
    .message_only(),
    Command::new(
        "advise",
        "Ask the room coordinator for brief read-only technical advice",
        "<message>",
        Handler::ForwardPrompt,
    )
    .suggest_during(Both)
    .message_only(),
    Command::new(
        "follow-up",
        "Queue a follow-up message while the agent is running",
        "<message>",
        Session(|ctx, prompt, args| queue_input(ctx, prompt, args, QueueInputMode::FollowUp)),
    )
    .aliases(&["followup"])
    .suggest_during(Both)
    .message_only()
    .requires_settled_session(),
    // A fork copies the path up to an earlier message into a new tab, so the running turn is
    // neither copied nor touched.
    Command::new(
        "fork",
        "Fork from a previous user message",
        "",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_fork_command(tab, ctx.event_tx, prompt)
        }),
    )
    .suggest_during(Both),
    Command::new(
        "goal",
        "Set, inspect, or change the session goal",
        "<objective>|clear|edit|pause|resume",
        OptionalSettings(handle_tui_goal_command),
    )
    .arguments(Values(&["clear", "edit", "pause", "resume"]))
    .suggest_during(Both)
    .view_only(),
    Command::new(
        "help",
        "List slash commands or show command usage",
        "[command]",
        AppHandler(show_command_help),
    )
    .suggest_during(Both)
    .view_only(),
    Command::new(
        "hotkeys",
        "Show keyboard shortcuts",
        "",
        AppHandler(handle_tui_hotkeys_command),
    )
    .suggest_during(Both),
    // The chat app setup writes its own configuration, apart from the session.
    Command::new(
        "im",
        "Connect Telegram, Discord, Feishu, Lark, or WeCom step by step",
        "[platform]",
        AppHandler(im_setup::handle_command),
    )
    .arguments(Dynamic(|prefix, _| im_setup::argument_suggestions(prefix)))
    .suggest_during(Both),
    // An attachment goes with the next message, which may be a steer or a follow-up.
    Command::new(
        "image",
        "Attach an image or clear pending attachments",
        "<path>|clear",
        AppHandler(handle_tui_image_command),
    )
    .arguments(Values(&["clear"]))
    .suggest_during(Both)
    .requires_settled_session(),
    Command::new(
        "import",
        "Import an exported session file and resume it",
        "<path>",
        Session(|ctx, prompt, argument| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            match ctx.mode {
                SessionMode::Local(local) => {
                    handle_tui_import_command(&mut tab.app, &local.settings.store, prompt)
                }
                SessionMode::Remote(remote) => {
                    let path = argument.trim();
                    if path.is_empty() {
                        tab.app.status = "Use /import <session-export.jsonl>".to_owned();
                    } else {
                        tab.app.status = IMPORT_LOADING_STATUS.to_owned();
                        remote.request_tab(
                            RemoteTabTarget::Import(PathBuf::from(path)),
                            tab,
                            ctx.next_tab_id,
                            ctx.event_tx,
                        );
                    }
                    clear_submitted_command(&mut tab.app, prompt);
                    true
                }
            }
        }),
    )
    // The imported session opens in a tab of its own, as `/resume` does.
    .suggest_during(Both)
    .requires_host_access(),
    // `/init` sends a prompt of its own, which starts a run.
    Command::new(
        "init",
        "Create an AGENTS.md guide for the current workspace",
        "",
        Handler::Prompt(prepare_init_prompt),
    )
    .requires_settled_session(),
    // Signing in adds credentials; a signed-out tab switches to the new model once it is idle.
    Command::new(
        "login",
        "Sign in to a provider",
        "[provider]",
        AppHandler(login::handle_login_command),
    )
    .arguments(Dynamic(|prefix, items| {
        login::provider_argument_suggestions(prefix, items.remote)
    }))
    .suggest_during(Both)
    .requires_host_access(),
    // The running request may still need the stored credentials, for example to refresh a
    // subscription's token, so signing out waits for the run.
    Command::new(
        "logout",
        "Remove a provider's stored credentials",
        "[provider]",
        AppHandler(handle_tui_logout_command),
    )
    .requires_host_access(),
    Command::new(
        "mcp",
        "Manage user and project MCP servers",
        "[user|project]",
        Session(|ctx, prompt, arguments| {
            mcp_picker::open(&mut ctx.tabs[ctx.active_tab], prompt, arguments)
        }),
    )
    .arguments(Values(&["user", "project"]))
    .local_only()
    .requires_settled_session(),
    Command::new(
        "model",
        "Switch this tab's model",
        "<provider>/<model-id>",
        Settings(handle_tui_model_command),
    )
    .arguments(Dynamic(|prefix, items| {
        rank_prompt_autocomplete_items(prefix, items.models.iter().cloned())
    }))
    // While the agent works, the choice waits for the run to end: the run keeps its model.
    .suggest_during(Both)
    .view_only()
    .requires_settled_session(),
    Command::new(
        "new",
        "Start a new session tab",
        "",
        Immediate(|| Action::NewTab),
    )
    .suggest_during(Both),
    // The Core applies new permission settings before subsequent tool calls.
    Command::new(
        "permissions",
        "Choose the session permission preset",
        "",
        OptionalSettings(handle_tui_permissions_command),
    )
    .suggest_during(Both)
    .requires_host_access(),
    Command::new(
        "plan",
        "Inspect or change plan mode",
        "[on|off|status|set <plan>]",
        OptionalSettings(handle_tui_plan_command),
    )
    .arguments(Values(&["on", "off", "status", "set"])),
    Command::new("quit", "Quit Vanora", "", Immediate(|| Action::Quit))
        .aliases(&["exit"])
        .suggest_during(Both),
    // Reloading replaces the instructions and skills the running task works with.
    Command::new(
        "reload",
        "Reload prompts, skills, instructions, themes, and keybindings",
        "",
        Session(|ctx, prompt, _| {
            handle_tui_reload_command(&mut ctx.tabs[ctx.active_tab], ctx.mode, prompt)
        }),
    ),
    Command::new(
        "rename",
        "Open the session name editor or set the name directly",
        "[name]",
        Session(session_name),
    )
    .suggest_during(Both)
    .requires_settled_session(),
    Command::new(
        "resume",
        "Resume a saved session",
        "[session-id]",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            let source = match ctx.mode {
                SessionMode::Local(local) => ResumeListSource::Local(&local.settings.store),
                SessionMode::Remote(remote) => {
                    ResumeListSource::Remote(&remote.client, tab.remote_workspace.as_deref())
                }
            };
            handle_tui_resume_command(
                &mut tab.app,
                tab.id,
                source,
                tab.autocomplete_root.clone(),
                tab.session_id
                    .or_else(|| tab.remote_session_id.as_deref()?.parse().ok()),
                ctx.event_tx,
                prompt,
            )
        }),
    )
    .suggest_during(Both),
    Command::new(
        "role-models",
        "Choose the models used by subagent roles",
        "[role]",
        Session(role_models::handle_command),
    )
    .arguments(Values(&vanora_core::BUILTIN_AGENT_IDS))
    .local_only()
    .requires_settled_session(),
    Command::new(
        "sandbox",
        "Show or manage the OS sandbox for shell commands",
        "status|install [--from EXE]|upgrade [--from EXE]|reinstall [--from EXE]|uninstall|sync|suggest [add]|trust",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            let remote = match &*ctx.mode {
                SessionMode::Remote(remote) => tab
                    .remote_session_id
                    .as_deref()
                    .map(|session_id| (&remote.client, session_id)),
                SessionMode::Local(_) => None,
            };
            handle_tui_sandbox_command(&mut tab.app, tab.id, remote, ctx.event_tx, prompt)
        }),
    )
    .arguments(Values(&[
        "status",
        "install",
        "upgrade",
        "reinstall",
        "uninstall",
        "sync",
        "suggest",
        "trust",
    ]))
    .nested_arguments(&[
        ("install", &["--from"]),
        ("upgrade", &["--from"]),
        ("reinstall", &["--from"]),
        ("suggest", &["add"]),
    ])
    // Installing, upgrading or removing the sandbox swaps out what the running task's shell
    // commands run in, so the sandbox is managed between runs.
    .requires_host_access(),
    // The cycling scope is session state the session saves between runs; a change made during
    // one would hold the editor until the run ends.
    Command::new(
        "scoped-models",
        "Enable or disable models for Ctrl+P cycling",
        "",
        Settings(handle_tui_scoped_models_command),
    )
    .view_only(),
    // The search reads saved sessions, not this one, so it is offered while the agent works.
    Command::new(
        "search",
        "Search this project's saved conversations",
        "[query]",
        Session(|ctx, prompt, query| {
            history_search::handle_command(
                &mut ctx.tabs[ctx.active_tab],
                ctx.mode,
                ctx.event_tx,
                prompt,
                query,
            )
        }),
    )
    .suggest_during(Both)
    .requires_host_access(),
    Command::new(
        "session",
        "Show session details and usage",
        "",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_session_info_command(
                &mut tab.app,
                tab.id,
                tab.session_reader.clone(),
                &tab.setting_tx,
                ctx.event_tx,
                prompt,
            )
        }),
    )
    // The page reads the saved session, which a run keeps up to date as it works.
    .suggest_during(Both),
    // The display settings apply at once; the session's own settings wait for the run to end.
    Command::new(
        "settings",
        "Show or change session settings",
        "",
        AppHandler(handle_tui_settings_command),
    )
    .suggest_during(Both),
    Command::new(
        "sidebar",
        "Open or close the agents sidebar",
        "[close]",
        Session(|ctx, prompt, arguments| {
            handle_tui_sidebar_command(&mut ctx.tabs[ctx.active_tab], prompt, arguments)
        }),
    )
    .arguments(Values(&["close"]))
    .suggest_during(Both),
    Command::new(
        "steer",
        "Steer the current turn",
        "<message>",
        Session(|ctx, prompt, args| queue_input(ctx, prompt, args, QueueInputMode::Steer)),
    )
    .suggest_during(Both)
    .requires_settled_session(),
    Command::new(
        "team",
        "Join a team of sessions, or view and message it",
        "[join [name]|leave|message <session> <text>|stop <session>|close]",
        Session(|ctx, prompt, arguments| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_team_command(&mut tab.app, Some(&tab.setting_tx), prompt, arguments)
        }),
    )
    .arguments(Values(&["join", "leave", "message", "stop", "close"]))
    .suggest_during(Both)
    .requires_host_access(),
    Command::new(
        "theme",
        "Choose the TUI theme",
        "[name|current|reload]",
        AppHandler(handle_tui_theme_command),
    )
    .arguments(Values(&["current", "reload"]))
    .suggest_during(Both)
    .view_only(),
    // Like `/model`, a level chosen while the agent works waits for the run to end.
    Command::new(
        "thinking",
        "Show or set the thinking level",
        "<level>",
        Settings(handle_tui_thinking_command),
    )
    .aliases(&["think"])
    .arguments(Dynamic(|prefix, items| {
        rank_prompt_autocomplete_items(prefix, items.thinking_levels.iter().cloned())
    }))
    .suggest_during(Both)
    .view_only()
    .requires_settled_session(),
    Command::new(
        "todos",
        "Show the session TODO list",
        "",
        AppHandler(handle_tui_todos_command),
    )
    .suggest_during(Both)
    .view_only(),
    Command::new(
        "undo",
        "Undo the last request and its worktree changes",
        "",
        Immediate(|| {
            Action::Undo(crate::undo::UndoRequest::new(
                vanora_protocol::UndoDirection::Undo,
            ))
        }),
    )
    .suggest_during(Both),
    Command::new(
        "redo",
        "Restore all requests and worktree changes staged by undo",
        "",
        Immediate(|| {
            Action::Undo(crate::undo::UndoRequest::new(
                vanora_protocol::UndoDirection::Redo,
            ))
        }),
    ),
    Command::new(
        "tree",
        "Open the indented session tree",
        "",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_tree_command(
                &mut tab.app,
                tab.id,
                tab.session_reader.as_ref(),
                tab.session_id,
                matches!(ctx.mode, SessionMode::Remote(_)),
                &tab.setting_tx,
                ctx.event_tx,
                prompt,
            )
        }),
    )
    .suggest_during(Both)
    .view_only(),
    Command::new(
        "plugins",
        "Manage Vanora plugins",
        "",
        Session(crate::plugin_panel::open),
    )
    .requires_settled_session()
    .requires_host_access(),
    Command::new(
        "trust",
        "Save project trust decision for future sessions",
        "",
        Session(|ctx, prompt, argument| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            match ctx.mode {
                SessionMode::Local(_) => {
                    handle_tui_trust_command(&mut tab.app, &theme::settings_path(), prompt)
                }
                SessionMode::Remote(remote) => {
                    if argument.trim().is_empty() {
                        request_remote_project_plugin_trust(
                            tab,
                            &remote.client,
                            None,
                            ctx.event_tx,
                        );
                    } else {
                        tab.app.status = "Use /trust without arguments".to_owned();
                    }
                    clear_submitted_command(&mut tab.app, prompt);
                    true
                }
            }
        }),
    )
    // Trust decisions are saved for the sessions opened after them; this one keeps what it
    // loaded.
    .suggest_during(Both)
    .requires_host_access(),
    Command::new(
        "workspace-trust",
        "View or change the selected working directory's trust",
        "[status|trust|restrict]",
        Session(|ctx, prompt, argument| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            match ctx.mode {
                SessionMode::Local(_) => trust_prompt::workspace_trust_action(tab, argument),
                SessionMode::Remote(remote) => {
                    hosts::remote_workspace_trust_action(tab, remote, argument, ctx.event_tx);
                }
            }
            clear_submitted_command(&mut tab.app, prompt);
            true
        }),
    )
    .arguments(Values(&["status", "trust", "restrict"]))
    .suggest_during(Both)
    .requires_host_access(),
];

/// `/rename` uses the local session's own name handle while its worker is busy with a run.
fn session_name(context: &mut CommandContext<'_>, prompt: &str, _: &str) -> bool {
    let tab = &mut context.tabs[context.active_tab];
    let control = tab.session_name_control.clone();
    let live = control.as_ref().map(|control| LiveSessionName {
        control,
        tab_id: tab.id,
        event_tx: context.event_tx,
    });
    handle_tui_session_name_command(&mut tab.app, &tab.setting_tx, live, prompt)
}

fn agent_setting(context: &mut CommandContext<'_>, prompt: &str, _: &str) -> bool {
    let tab = &mut context.tabs[context.active_tab];
    let sync_id = *context.next_agent_setting_sync_id;
    if !handle_tui_agent_setting_command(&mut tab.app, &tab.setting_tx, prompt, sync_id) {
        return false;
    }
    *context.next_agent_setting_sync_id = sync_id.wrapping_add(1).max(1);
    if tab.app.agent_setting_sync_id == Some(sync_id)
        && let Some(setting) = tab.app.agent_setting_pending
    {
        let source_tab_id = tab.id;
        tab.app.agent_setting_sync_owner = Some(source_tab_id);
        if let Some(session_id) = tab.remote_session_id.clone() {
            let host = tab.host.clone();
            for tab in context.tabs.iter_mut().filter(|tab| {
                tab.id != source_tab_id && tab.is_remote_session(host.as_deref(), &session_id)
            }) {
                tab.app.shared_agent_setting_pending = Some(SharedAgentSettingPending {
                    sync_id,
                    setting,
                    owner_tab_id: source_tab_id,
                    uncertain: false,
                });
                tab.app.status = format!(
                    "Waiting for {} update in Tab {source_tab_id}",
                    setting.label()
                );
            }
        }
    }
    true
}

fn compact(context: &mut CommandContext<'_>, prompt: &str, _: &str) -> bool {
    let tab = &mut context.tabs[context.active_tab];
    if !handle_tui_manual_compaction_command(&mut tab.app, &tab.setting_tx, prompt) {
        return false;
    }
    if tab.app.manual_compaction_pending {
        tab.cancel_tx.send_replace(CancelCommand::Idle);
        tab.app.state = RunState::Running;
        tab.app.status = "Compacting context… · Esc or Ctrl+C to interrupt".to_owned();
    }
    true
}

fn queue_input(
    context: &mut CommandContext<'_>,
    prompt: &str,
    arguments: &str,
    mode: QueueInputMode,
) -> bool {
    let tab = &mut context.tabs[context.active_tab];
    handle_tui_queue_input_command(
        &mut tab.app,
        &tab.queue_tx,
        prompt,
        arguments,
        matches!(context.mode, SessionMode::Remote(_)),
        mode,
    )
}
