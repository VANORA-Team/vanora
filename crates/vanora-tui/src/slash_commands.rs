//! Built-in slash commands shared by prompt submission and completion.

use super::*;

type SettingSender = mpsc::UnboundedSender<SessionSettingRequest>;
type CommandHandler = fn(&mut CommandContext<'_>, &str, &str) -> bool;
type ArgumentCompleter = fn(&str, &ArgumentItems<'_>) -> Vec<PromptAutocompleteItem>;

#[derive(Clone, Copy)]
enum Handler {
    Immediate(fn() -> Action),
    App(fn(&mut App, &str) -> bool),
    Settings(fn(&mut App, &SettingSender, &str) -> bool),
    OptionalSettings(fn(&mut App, Option<&SettingSender>, &str) -> bool),
    Session(CommandHandler),
}

#[derive(Clone, Copy)]
pub(crate) enum ArgumentCompletion {
    Values(&'static [&'static str]),
    Dynamic(ArgumentCompleter),
}

pub(crate) struct ArgumentItems<'a> {
    pub(crate) models: &'a [PromptAutocompleteItem],
    pub(crate) thinking_levels: &'a [PromptAutocompleteItem],
}

#[derive(Clone, Copy)]
enum SuggestDuring {
    Editing,
    Running,
    Both,
}

pub(crate) struct SlashCommand {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    pub(crate) usage: &'static str,
    pub(crate) argument_completion: Option<ArgumentCompletion>,
    aliases: &'static [&'static str],
    handler: Handler,
    suggest_during: SuggestDuring,
    allow_view_only: bool,
    allow_pending: bool,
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
            suggest_during: SuggestDuring::Editing,
            allow_view_only: false,
            allow_pending: true,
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

    const fn suggest_during(mut self, state: SuggestDuring) -> Self {
        self.suggest_during = state;
        self
    }

    const fn view_only(mut self) -> Self {
        self.allow_view_only = true;
        self
    }

    const fn requires_settled_session(mut self) -> Self {
        self.allow_pending = false;
        self
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.name).chain(self.aliases.iter().copied())
    }

    pub(crate) fn is_suggested(&self, state: RunState) -> bool {
        matches!(
            (self.suggest_during, state),
            (SuggestDuring::Editing, RunState::Editing)
                | (SuggestDuring::Running, RunState::Running)
                | (SuggestDuring::Both, RunState::Editing | RunState::Running)
        )
    }
}

pub(crate) fn find_command(name: &str) -> Option<&'static SlashCommand> {
    COMMANDS
        .iter()
        .find(|command| command.names().any(|candidate| candidate == name))
}

pub(crate) struct PromptSubmission {
    pub(crate) text: String,
    command: Option<&'static SlashCommand>,
    argument_start: usize,
}

impl PromptSubmission {
    pub(crate) fn new(text: String) -> Self {
        let (command, argument_start) = text.strip_prefix('/').map_or((None, 0), |body| {
            let end = body.find(char::is_whitespace).unwrap_or(body.len());
            (find_command(&body[..end]), end + 1)
        });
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

    pub(crate) fn immediate_action(&self) -> Option<Action> {
        let Handler::Immediate(action) = self.command?.handler else {
            return None;
        };
        self.arguments().trim().is_empty().then(action)
    }

    pub(crate) fn allowed_in_view_only(&self) -> bool {
        self.command.is_some_and(|command| command.allow_view_only)
    }

    pub(crate) fn dispatch(&self, mut context: CommandContext<'_>) -> bool {
        let Some(command) = self.command else {
            return false;
        };
        let tab = &mut context.tabs[context.active_tab];
        if (tab.app.is_view_only() && !command.allow_view_only)
            || (tab.app.has_pending_session_operation() && !command.allow_pending)
        {
            return false;
        }
        match command.handler {
            Handler::Immediate(_) => false,
            Handler::App(handle) => handle(&mut tab.app, &self.text),
            Handler::Settings(handle) => handle(&mut tab.app, &tab.setting_tx, &self.text),
            Handler::OptionalSettings(handle) => {
                handle(&mut tab.app, Some(&tab.setting_tx), &self.text)
            }
            Handler::Session(handle) => handle(&mut context, &self.text, self.arguments()),
        }
    }
}

pub(crate) struct CommandContext<'a> {
    pub(crate) tabs: &'a mut [Tab],
    pub(crate) active_tab: usize,
    pub(crate) mode: &'a mut SessionMode,
    pub(crate) event_tx: &'a mpsc::UnboundedSender<(usize, UiEvent)>,
    pub(crate) next_agent_setting_sync_id: &'a mut u64,
}

use ArgumentCompletion::{Dynamic, Values};
use Handler::{App as AppHandler, Immediate, OptionalSettings, Session, Settings};
use SlashCommand as Command;
use SuggestDuring::{Both, Running};

pub(crate) static COMMANDS: &[SlashCommand] = &[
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
    Command::new(
        "compact",
        "Manually compact the session context",
        "[instructions]",
        Session(compact),
    )
    .view_only()
    .requires_settled_session(),
    Command::new(
        "clone",
        "Duplicate the current session in a new tab",
        "",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_clone_command(&mut tab.app, tab.session_id, prompt)
        }),
    ),
    Command::new(
        "copy",
        "Copy the last assistant message",
        "",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_copy_command(
                &mut tab.app,
                tab.session_reader.as_ref(),
                prompt,
                tab.id,
                ctx.event_tx,
            )
        }),
    )
    .requires_settled_session(),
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
                SessionMode::Remote(remote) => Some((remote.client.clone(), remote.access.clone())),
                SessionMode::Local(_) => None,
            };
            handle_tui_durable_command(&mut tab.app, tab.id, remote, ctx.event_tx, prompt)
        }),
    )
    .view_only(),
    Command::new(
        "export",
        "Export the session as standalone HTML",
        "[path]",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_export_command(
                &mut tab.app,
                tab.id,
                tab.session_reader.as_ref(),
                ctx.event_tx,
                prompt,
            )
        }),
    ),
    Command::new(
        "follow-up",
        "Queue a follow-up message while the agent is running",
        "<message>",
        Session(|ctx, prompt, args| queue_input(ctx, prompt, args, QueueInputMode::FollowUp)),
    )
    .aliases(&["followup"])
    .suggest_during(Running)
    .requires_settled_session(),
    Command::new(
        "fork",
        "Fork from a previous user message",
        "",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            let store = match ctx.mode {
                SessionMode::Local(local) => Some(&local.settings.store),
                SessionMode::Remote(_) => None,
            };
            handle_tui_fork_command(
                &mut tab.app,
                tab.id,
                store,
                tab.session_id,
                ctx.event_tx,
                prompt,
            )
        }),
    ),
    Command::new(
        "goal",
        "Set, inspect, or change the session goal",
        "<objective>|clear|edit|pause|resume",
        OptionalSettings(handle_tui_goal_command),
    )
    .view_only(),
    Command::new(
        "hotkeys",
        "Show keyboard shortcuts",
        "",
        AppHandler(handle_tui_hotkeys_command),
    ),
    Command::new(
        "im",
        "Connect Telegram, Discord, Feishu, Lark, or WeCom step by step",
        "[platform]",
        AppHandler(im_setup::handle_command),
    )
    .arguments(Dynamic(|prefix, _| im_setup::argument_suggestions(prefix))),
    Command::new(
        "image",
        "Attach an image or clear pending attachments",
        "<path>|clear",
        AppHandler(handle_tui_image_command),
    )
    .requires_settled_session(),
    Command::new(
        "import",
        "Import an exported session file and resume it",
        "<path>",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            let store = match ctx.mode {
                SessionMode::Local(local) => Some(&local.settings.store),
                SessionMode::Remote(_) => None,
            };
            handle_tui_import_command(&mut tab.app, store, prompt)
        }),
    ),
    Command::new(
        "login",
        "Sign in to a provider",
        "[provider]",
        AppHandler(login::handle_login_command),
    )
    .arguments(Dynamic(|prefix, _| {
        login::provider_argument_suggestions(prefix)
    })),
    Command::new(
        "logout",
        "Remove a provider's stored credentials",
        "[provider]",
        AppHandler(handle_tui_logout_command),
    ),
    Command::new(
        "model",
        "Switch this tab's model",
        "<provider>/<model-id>",
        Settings(handle_tui_model_command),
    )
    .arguments(Dynamic(|prefix, items| {
        rank_prompt_autocomplete_items(prefix, items.models.iter().cloned())
    }))
    .view_only()
    .requires_settled_session(),
    Command::new(
        "name",
        "Show or change the session name",
        "[name]",
        Settings(handle_tui_session_name_command),
    )
    .view_only()
    .requires_settled_session(),
    Command::new(
        "new",
        "Start a new session tab",
        "",
        Immediate(|| Action::NewTab),
    ),
    Command::new(
        "permissions",
        "Choose the session permission preset",
        "",
        OptionalSettings(handle_tui_permissions_command),
    ),
    Command::new(
        "plan",
        "Inspect or change plan mode",
        "[on|off|status|set <plan>]",
        OptionalSettings(handle_tui_plan_command),
    ),
    Command::new("quit", "Quit Vanora", "", Immediate(|| Action::Quit)),
    Command::new(
        "reload",
        "Reload settings, themes, prompts, skills, and keybindings",
        "",
        Session(|ctx, prompt, _| {
            handle_tui_reload_command(&mut ctx.tabs[ctx.active_tab], ctx.mode, prompt)
        }),
    ),
    Command::new(
        "resume",
        "Resume a saved session",
        "[session-id]",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            let source = match ctx.mode {
                SessionMode::Local(local) => ResumeListSource::Local(&local.settings.store),
                SessionMode::Remote(remote) => ResumeListSource::Remote(&remote.client),
            };
            handle_tui_resume_command(
                &mut tab.app,
                tab.id,
                source,
                tab.autocomplete_root.clone(),
                tab.session_id,
                ctx.event_tx,
                prompt,
            )
        }),
    ),
    Command::new(
        "sandbox",
        "Show or manage the OS sandbox for shell commands",
        "status|install|upgrade|reinstall|uninstall|sync|suggest [add]|trust",
        Session(|ctx, prompt, _| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_sandbox_command(
                &mut tab.app,
                tab.id,
                matches!(ctx.mode, SessionMode::Remote(_)),
                ctx.event_tx,
                prompt,
            )
        }),
    ),
    Command::new(
        "scoped-models",
        "Enable or disable models for Ctrl+P cycling",
        "",
        AppHandler(handle_tui_scoped_models_command),
    )
    .view_only(),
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
    ),
    Command::new(
        "settings",
        "Show or change session settings",
        "",
        AppHandler(handle_tui_settings_command),
    ),
    Command::new(
        "sidebar",
        "Open or close the subagent sidebar",
        "[close]",
        Session(|ctx, prompt, arguments| {
            handle_tui_sidebar_command(&mut ctx.tabs[ctx.active_tab].app, prompt, arguments)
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
    .suggest_during(Running)
    .requires_settled_session(),
    Command::new(
        "tasks",
        "Show subagent runs",
        "[close]",
        Session(|ctx, prompt, arguments| {
            handle_tui_tasks_command(&mut ctx.tabs[ctx.active_tab].app, prompt, arguments)
        }),
    )
    .arguments(Values(&["close"]))
    .suggest_during(Both),
    Command::new(
        "team",
        "View or manage team sessions",
        "[message <session> <text>|stop <session>|close]",
        Session(|ctx, prompt, arguments| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_team_command(&mut tab.app, Some(&tab.setting_tx), prompt, arguments)
        }),
    )
    .arguments(Values(&["message", "stop", "close"]))
    .suggest_during(Both),
    Command::new(
        "theme",
        "Choose the TUI theme",
        "",
        AppHandler(handle_tui_theme_command),
    )
    .view_only(),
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
        "todos",
        "Show the session TODO list",
        "",
        AppHandler(handle_tui_todos_command),
    )
    .view_only(),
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
    ),
    Command::new(
        "trust",
        "Save project trust decision for future sessions",
        "",
        Session(|ctx, prompt, _| {
            handle_tui_trust_command(
                &mut ctx.tabs[ctx.active_tab].app,
                &theme::settings_path(),
                prompt,
            )
        }),
    ),
    Command::new(
        "workflows",
        "Show workflow cells",
        "[close]",
        Session(|ctx, prompt, arguments| {
            let tab = &mut ctx.tabs[ctx.active_tab];
            handle_tui_workflows_command(&mut tab.app, Some(&tab.setting_tx), prompt, arguments)
        }),
    )
    .arguments(Values(&["close"]))
    .suggest_during(Both),
];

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
            for tab in context.tabs.iter_mut().filter(|tab| {
                tab.id != source_tab_id
                    && tab.remote_session_id.as_deref() == Some(session_id.as_str())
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
