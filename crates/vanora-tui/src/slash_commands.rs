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

/// What running a command does, and therefore what it must wait for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CommandEffect {
    /// Opens or changes a local panel, page, or editor.
    Ui,
    /// Changes local configuration, such as themes or stored credentials.
    Config,
    /// Writes state owned by the session worker.
    SessionWrite,
    /// Submits a prompt that starts or steers a run.
    Prompt,
}

impl CommandEffect {
    /// The handler names the effect; a command whose handler is broader than what it actually
    /// does overrides this with [`SlashCommand::effect`].
    const fn for_handler(handler: Handler) -> Self {
        match handler {
            Handler::App(_) => Self::Config,
            Handler::Immediate(_) | Handler::ImmediateWithArgument(_) => Self::Ui,
            Handler::Settings(_) | Handler::OptionalSettings(_) | Handler::Session(_) => {
                Self::SessionWrite
            }
            Handler::Prompt(_) | Handler::ForwardPrompt => Self::Prompt,
        }
    }
}

pub(crate) struct SlashCommand {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    pub(crate) usage: &'static str,
    argument_completion: Option<ArgumentCompletion>,
    aliases: &'static [&'static str],
    handler: Handler,
    effect: CommandEffect,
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
            effect: CommandEffect::for_handler(handler),
            aliases: &[],
            argument_completion: None,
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

    const fn requires_host_access(mut self) -> Self {
        self.requires_host_access = true;
        self
    }

    const fn local_only(mut self) -> Self {
        self.local_only = true;
        self
    }

    pub(crate) fn completion_for(&self, preceding: &str) -> Option<ArgumentCompletion> {
        self.argument_completion.filter(|_| preceding.is_empty())
    }

    /// Override the effect derived from the handler when a command does less than its handler
    /// suggests, such as a panel opener implemented as a session handler.
    const fn effect(mut self, effect: CommandEffect) -> Self {
        self.effect = effect;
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
        let session_ready = matches!(access.state, RunState::Editing | RunState::Running);
        self.access_blocker(access).or_else(|| match self.effect {
            // A session write waits for the worker to finish the operation already in flight,
            // while a run keeps going.
            CommandEffect::SessionWrite if !session_ready => {
                Some("available once the session editor is ready")
            }
            CommandEffect::SessionWrite if !self.allow_pending && access.pending => {
                Some("available after the current session operation finishes")
            }
            // A prompt starts or joins a run, so it needs the session idle.
            CommandEffect::Prompt if !session_ready => {
                Some("available once the session editor is ready")
            }
            CommandEffect::Prompt if access.state == RunState::Running => {
                Some("available while the session is idle")
            }
            _ => None,
        })
    }

    fn access_blocker(&self, access: CommandAccess) -> Option<&'static str> {
        if self.name == "persistent" && !access.supports_persistent {
            Some("unavailable for the current model")
        } else if self.local_only && access.remote {
            Some("available in local sessions")
        } else if !self.allow_view_only && access.view_only {
            Some("unavailable for view-only guests")
        } else if !self.allow_message_only && access.message_only {
            Some("unavailable for message-only guests")
        } else if self.requires_host_access && access.session_grant {
            Some("restricted to Core host access")
        } else {
            None
        }
    }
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
    supports_persistent: bool,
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
            supports_persistent: false,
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
            supports_persistent: app.supports_persistent(),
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
                peer: mode.peer.clone(),
                id: tab.remote_session_id.as_deref()?.parse().ok()?,
            }),
        }
    }
}

use ArgumentCompletion::{Dynamic, Values};
use Handler::{App as AppHandler, Immediate, OptionalSettings, Session, Settings};
use SlashCommand as Command;

pub(crate) static COMMANDS: &[SlashCommand] = &[
    Command::new(
        "host",
        "Choose a device and open a workspace",
        "[name [path]]",
        Handler::ImmediateWithArgument(|name| Action::OpenHost(name.to_owned())),
    )
    .arguments(Dynamic(|prefix, items| {
        rank_prompt_autocomplete_items(prefix, items.hosts.iter().cloned())
    }))
    .view_only(),
    Command::new(
        "host-task",
        "Choose where to delegate on a Vanora Host, monitor tasks, or compare capacity",
        "[list | hosts | new <task> | purpose <host> <description>]",
        Handler::ImmediateWithArgument(|arguments| {
            Action::HostTask(host_tasks::TaskAction::Command(arguments.to_owned()))
        }),
    )
    .requires_host_access(),
    Command::new(
        "remote",
        "Manage Remote, Relay, pairing and my devices",
        "",
        Immediate(|| Action::OpenRemote),
    )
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
    .view_only()
    .requires_settled_session(),
    Command::new(
        "auto-retry",
        "Show or change automatic retry",
        "on|off",
        Session(agent_setting),
    )
    .arguments(Values(&["on", "off"]))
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
    .effect(CommandEffect::Ui),
    Command::new(
        "debug",
        "Write TUI diagnostics to a local log",
        "",
        AppHandler(handle_tui_debug_command),
    ),
    Command::new(
        "durable",
        "Inspect server Durable tasks (owner only, read-only)",
        "",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            let remote = match ctx.mode {
                SessionMode::Remote(remote) => Some((remote.peer.clone(), remote.access.clone())),
                SessionMode::Local(_) => None,
            };
            handle_tui_durable_command(&mut tab.app, tab.id, remote, ctx.event_tx, prompt)
        }),
    )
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
    .view_only(),
    Command::new(
        "share",
        "Share the current conversation",
        "",
        Session(session_share::share),
    )
    .requires_host_access(),
    Command::new(
        "bug",
        "Send a private bug report to Vanora",
        "[description]",
        Session(bug_report::report_bug),
    )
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
    .effect(CommandEffect::Ui)
    .view_only(),
    Command::new(
        "chat",
        "Send a human-only side message without invoking the agent",
        "<message>",
        Handler::ForwardPrompt,
    )
    .message_only(),
    Command::new(
        "advise",
        "Ask the room coordinator for brief read-only technical advice",
        "<message>",
        Handler::ForwardPrompt,
    )
    .message_only(),
    Command::new(
        "follow-up",
        "Queue a message for after the current task",
        "<message>",
        Session(|ctx, prompt, args| queue_input(ctx, prompt, args, QueueInputMode::FollowUp)),
    )
    .aliases(&["followup"])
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
    ),
    Command::new(
        "goal",
        "Set, inspect, or change the session goal",
        "<objective>|clear|edit|pause|resume",
        OptionalSettings(handle_tui_goal_command),
    )
    .arguments(Values(&["clear", "edit", "pause", "resume"]))
    .view_only(),
    Command::new(
        "help",
        "List slash commands or show command usage",
        "[command]",
        AppHandler(show_command_help),
    )
    .view_only(),
    Command::new(
        "hotkeys",
        "Show keyboard shortcuts",
        "",
        AppHandler(handle_tui_hotkeys_command),
    ),
    // The chat app setup writes its own configuration, apart from the session.
    Command::new(
        "im",
        "Manage Telegram, Discord, Feishu, Lark, or WeCom connections",
        "[platform] [--guide <plugin-id>]",
        AppHandler(im_setup::handle_command),
    )
    .arguments(Dynamic(|prefix, _| im_setup::argument_suggestions(prefix))),
    // An attachment goes with the next message, which may be a steer or a follow-up.
    Command::new(
        "image",
        "Attach an image or clear pending attachments",
        "<path>|clear",
        AppHandler(handle_tui_image_command),
    )
    .arguments(Values(&["clear"]))
    .effect(CommandEffect::Ui),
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
    .requires_host_access(),
    // Signing out changes only the host's stored credentials; the running session keeps the auth
    // it already resolved, so the command can run while the agent works.
    Command::new(
        "logout",
        "Remove a provider's stored credentials",
        "[provider]",
        AppHandler(handle_tui_logout_command),
    )
    .effect(CommandEffect::Config)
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
    .effect(CommandEffect::Ui)
    .local_only(),
    Command::new(
        "model",
        "Switch this tab's model",
        "<provider>/<model-id>",
        Settings(handle_tui_model_command),
    )
    .arguments(Dynamic(|prefix, items| {
        filtered_model_picker_indices(items.models, prefix, ModelScope::All, &[], None, None)
            .into_iter()
            .map(|index| {
                let mut item = items.models[index].clone();
                if let Some(label) = &item.model_label {
                    item.label
                        .push_str(&format!(" · {}", sanitize_single_line(label)));
                }
                item
            })
            .collect()
    }))
    // While the agent works, the choice waits for the run to end: the run keeps its model.
    .view_only()
    .requires_settled_session(),
    Command::new(
        "new",
        "Start a new session tab",
        "",
        Immediate(|| Action::NewTab),
    ),
    // The Core applies new permission settings before subsequent tool calls.
    Command::new(
        "permissions",
        "Choose the session permission preset",
        "",
        OptionalSettings(handle_tui_permissions_command),
    )
    .requires_host_access(),
    Command::new(
        "plan",
        "Inspect or change plan mode",
        "[on|off|status|set <plan>]",
        OptionalSettings(handle_tui_plan_command),
    )
    .arguments(Values(&["on", "off", "status", "set"]))
    .effect(CommandEffect::SessionWrite)
    .requires_settled_session(),
    Command::new("quit", "Quit Vanora", "", Immediate(|| Action::Quit)).aliases(&["exit"]),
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
                    ResumeListSource::Remote(&remote.peer, tab.remote_workspace.as_deref())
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
    .effect(CommandEffect::Ui),
    Command::new(
        "role-models",
        "Choose the models used by subagent roles",
        "[role]",
        Session(role_models::handle_command),
    )
    .arguments(Dynamic(|prefix, _| {
        role_models::argument_suggestions(prefix)
    }))
    .effect(CommandEffect::Ui)
    .local_only(),
    Command::new(
        "sandbox",
        "Show the host’s OS sandbox status",
        "status",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            let remote = match &*ctx.mode {
                SessionMode::Remote(remote) => tab
                    .remote_session_id
                    .as_deref()
                    .map(|session_id| (&remote.peer, session_id)),
                SessionMode::Local(_) => None,
            };
            handle_tui_sandbox_command(
                &mut tab.app,
                tab.id,
                remote,
                tab.session_reader.as_ref(),
                ctx.event_tx,
                prompt,
            )
        }),
    )
    .arguments(Values(&["status"]))
    .effect(CommandEffect::Ui)
    .requires_host_access(),
    // The cycling scope is session state the session saves between runs; a change made during
    // one would hold the editor until the run ends.
    Command::new(
        "scoped-models",
        "Enable or disable models for Ctrl+P cycling",
        "",
        Settings(handle_tui_scoped_models_command),
    )
    .effect(CommandEffect::Ui)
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
    .effect(CommandEffect::Ui)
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
    .effect(CommandEffect::Ui),
    // The display settings apply at once; the session's own settings wait for the run to end.
    Command::new(
        "settings",
        "Show or change session settings",
        "",
        AppHandler(handle_tui_settings_command),
    ),
    Command::new(
        "sidebar",
        "Open or close the agents sidebar",
        "[close]",
        Session(|ctx, prompt, arguments| {
            handle_tui_sidebar_command(&mut ctx.tabs[ctx.active_tab], prompt, arguments)
        }),
    )
    .arguments(Values(&["close"])),
    Command::new(
        "steer",
        "Redirect the current task and interrupt a streaming reply",
        "<message>",
        Session(|ctx, prompt, args| queue_input(ctx, prompt, args, QueueInputMode::Steer)),
    )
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
    .requires_host_access(),
    Command::new(
        "theme",
        "Choose the TUI theme",
        "[name|current|reload]",
        AppHandler(handle_tui_theme_command),
    )
    .arguments(Values(&["current", "reload"]))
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
    .view_only()
    .requires_settled_session(),
    Command::new(
        "persistent",
        "Toggle persistent thinking, restoring the previous level when turned off",
        "[on|off]",
        Settings(handle_tui_persistent_command),
    )
    .arguments(Values(&["on", "off"]))
    .requires_settled_session(),
    Command::new(
        "todos",
        "Show the session TODO list",
        "",
        AppHandler(handle_tui_todos_command),
    )
    .view_only(),
    // A restore rewinds the conversation and its tracked files, so it waits for the run to end
    // and only offers what the finished turns recorded.
    Command::new(
        "checkpoint",
        "Restore a checkpoint's conversation, files, or both",
        "",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            match tab
                .setting_tx
                .send(SessionSettingRequest::Checkpoint(CheckpointRequest::List))
            {
                Ok(()) => {
                    clear_submitted_command(&mut tab.app, prompt);
                    // The picker opens empty so its panel holds the keys while the list loads.
                    tab.app.checkpoint_picker =
                        Some(crate::checkpoint::CheckpointPicker::new(Vec::new()));
                    tab.app.checkpoint_dialog = None;
                    tab.app.status = "Loading checkpoints…".to_owned();
                }
                Err(_) => {
                    tab.app.status =
                        "Session unavailable · checkpoints were not requested".to_owned();
                }
            }
            true
        }),
    )
    .requires_settled_session(),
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
    .effect(CommandEffect::Ui)
    .view_only(),
    Command::new(
        "plugins",
        "Manage Vanora plugins",
        "",
        Session(crate::plugin_panel::open),
    )
    .effect(CommandEffect::Ui)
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
                        request_remote_project_plugin_trust(tab, &remote.peer, None, ctx.event_tx);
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
    .requires_host_access(),
    Command::new(
        "workspace-trust",
        "Manage local workspaces or review the current remote workspace",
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
